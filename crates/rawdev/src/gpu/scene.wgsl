// The denoiser's steps around the patches and the network, `denoise/{mod,even,tint}.rs`: to the
// scale where noise is even and back, held to what the sensor says, evened between photosites
// of one colour, and the colour of noise wider than a patch taken out.
//
// The loader puts first: COLOURS (the filter at each place of 6x6), PLACES (kinds of place in
// the pattern) and PLACE (the kind at each place), KIND (each kind's colour), CENTRE (of each
// colour's photosites in 6x6), KINDS (how many kinds a colour has), NEAR (the steps to a
// photosite's eight neighbours of its colour) and AROUND (how far its surroundings reach for
// the mean of each colour).
//
// What `lift`, `hold` and `deepen` make takes the place of what they look at, all around
// each photosite, so they write it beside first: row n.y of the picture is row 0 of their `made`.

const N = 4096.0;
const TOP = 1.5;
const CELL = 12u;
const SIDE = 6u;

struct Numbers {
    w: u32,
    h: u32,
    // The first row done here, in photosites or in cells.
    y: u32,
    // Cells of 12 across and down, or whatever `average` goes through.
    cw: u32,
    ch: u32,
    // Whole cells of 6 across and down.
    sw: u32,
    sh: u32,
    // The estimate is an average of noisy values, which lies a little low where the curve bends.
    averaged: u32,
    // Above this a mean squared miss is the estimate's fault.
    most: f32,
    // How much of the way to the estimate is gone at most.
    mix: f32,
    // How much noise neighbours have in common.
    kin: f32,
    prnu: f32,
    spread: f32,
    reach: u32,
    down: u32,
    // The widest areas, which come first.
    widest: u32,
    // How far into the network's pattern the frame begins.
    shift: vec2u,
    // How many cells `asked` has across.
    asked: u32,
    // How many rows of `clean` there are: row y is its row y % ring.
    ring: u32,
    // By colour: the noise at black and its growth, the curve's slope at both ends and its top.
    read: vec4f,
    gain: vec4f,
    begin: vec4f,
    last: vec4f,
    top: vec4f,
}
@group(0) @binding(0) var<uniform> n: Numbers;
@group(0) @binding(1) var<storage, read> data: array<f32>;
@group(0) @binding(2) var<storage, read> tables: array<f32>;
@group(0) @binding(3) var<storage, read> stable: array<f32>;
@group(0) @binding(4) var<storage, read> clean: array<f32>;
// The picture at hand, read and written.
@group(0) @binding(5) var<storage, read_write> made: array<f32>;
// How much of the network's goes into the mixture, in steps of 1/65535: two photosites of a row in
// one number, and a row's last one alone where it has no other.
@group(0) @binding(6) var<storage, read_write> parts: array<u32>;
// Eight numbers a cell.
@group(0) @binding(7) var<storage, read> cells: array<vec4f>;
@group(0) @binding(8) var<storage, read_write> sums: array<vec4f>;
@group(0) @binding(9) var<storage, read> levels: array<vec4f>;
@group(0) @binding(10) var<storage, read_write> level: array<vec4f>;
@group(0) @binding(11) var<storage, read> misses: array<f32>;
@group(0) @binding(12) var<storage, read_write> miss: array<f32>;
@group(0) @binding(13) var<storage, read> fixes: array<f32>;
@group(0) @binding(14) var<storage, read_write> fix: array<f32>;
// By cell of 12: how strongly noise is seen, then how far a network is let in.
@group(0) @binding(15) var<storage, read> seen: array<f32>;
@group(0) @binding(16) var<storage, read_write> asks: array<u32>;
@group(0) @binding(17) var<storage, read> share: array<u32>;
@group(0) @binding(18) var<storage, read> there: array<f32>;

fn colour(p: vec2u) -> u32 {
    return COLOURS[p.y % 6u * 6u + p.x % 6u];
}

fn variance(c: u32, v: f32) -> f32 {
    let x = max(v, 0.0);
    return (n.read[c] + n.gain[c] * x + n.prnu * x * x) * n.spread;
}

fn ramp(v: f32, low: f32, high: f32) -> f32 {
    return clamp((v - low) / (high - low), 0.0, 1.0);
}

// 1 where the signal is less than `all` times its noise, 0 where it is more than `none` times.
fn clearness(clear: f32, all: f32, none: f32) -> f32 {
    if !(clear > all) {
        return 1.0;
    }
    return max(log(none / clear) / log(none / all), 0.0);
}

// The curves. `which` of a colour's tables: up, down, sag, mean.
fn between(c: u32, which: u32, t: f32) -> f32 {
    let i = min(u32(clamp(t, 0.0, N)), 4095u);
    let at = (c * 4u + which) * 4097u + i;
    return tables[at] + (tables[at + 1u] - tables[at]) * (t - f32(i));
}

fn bent(c: u32, x: f32) -> f32 {
    if x <= 0.0 {
        return x * n.begin[c];
    }
    if x >= TOP {
        return n.top[c] + (min(x, 1e4) - TOP) * n.last[c];
    }
    return between(c, 0u, sqrt(x / TOP) * N);
}

fn straight(c: u32, u: f32) -> f32 {
    if u <= 0.0 {
        return u / n.begin[c];
    }
    if u >= n.top[c] {
        return TOP + (u - n.top[c]) / n.last[c];
    }
    return between(c, 1u, u / n.top[c] * N);
}

fn from_mean(c: u32, u: f32) -> f32 {
    if u > 0.0 && u < n.top[c] {
        return between(c, 3u, u / n.top[c] * N);
    }
    var x = straight(c, u);
    for (var i = 0u; i < 6u; i++) {
        x = straight(c, u + between(c, 2u, sqrt(clamp(x / TOP, 0.0, 1.0)) * N));
    }
    return x;
}

@compute @workgroup_size(8, 8)
fn steady(@builtin(global_invocation_id) id: vec3u) {
    let p = vec2u(id.x, id.y + n.y);
    if p.x < n.w && p.y < n.h {
        let at = p.y * n.w + p.x;
        made[at] = bent(colour(p), data[at]);
    }
}

// The second least and second greatest of the neighbours of the same colour.
fn around(p: vec2u) -> vec2f {
    let INF = 3e38;
    var low = vec2f(INF);
    var high = vec2f(-INF);
    for (var i = 0u; i < 8u; i++) {
        let q = vec2i(p) + NEAR[i];
        if q.x < 0 || q.y < 0 || q.x >= i32(n.w) || q.y >= i32(n.h) {
            continue;
        }
        let v = stable[u32(q.y) * n.w + u32(q.x)];
        if v < low.x {
            low = vec2f(v, low.x);
        } else if v < low.y {
            low.y = v;
        }
        if v > high.x {
            high = vec2f(v, high.x);
        } else if v > high.y {
            high.y = v;
        }
    }
    return vec2f(low.y, high.y);
}

@compute @workgroup_size(8, 8)
fn lift(@builtin(global_invocation_id) id: vec3u) {
    let p = vec2u(id.x, id.y + n.y);
    if p.x >= n.w || p.y >= n.h {
        return;
    }
    let at = p.y * n.w + p.x;
    var v = stable[at];
    if v < 1.0 {
        let least = around(p).x;
        if least < 1e38 {
            v = max(v, least - 3.0);
        }
    }
    made[(p.y - n.y) * n.w + p.x] = v;
}

// A square of 16 photosites with all that its means look at: 3 around it, or 6.
var<workgroup> held: array<f32, 28 * 28>;
var<workgroup> along: array<f32, 28 * 16>;

// The mean of what `held` has within `r` of each photosite of the group. Outside the frame
// there is nothing, and nothing is counted.
fn mean_around(p: vec2u, own: vec2u, lane: u32, r: u32) -> f32 {
    workgroupBarrier();
    let side = 16u + 2u * r;
    for (var i = lane; i < side * 16u; i += 256u) {
        var sum = 0.0;
        for (var k = 0u; k <= 2u * r; k++) {
            sum += held[i / 16u * side + i % 16u + k];
        }
        along[i] = sum;
    }
    workgroupBarrier();
    var sum = 0.0;
    for (var k = 0u; k <= 2u * r; k++) {
        sum += along[(own.y + k) * 16u + own.x];
    }
    let first = vec2u(max(vec2i(p) - i32(r), vec2i()));
    let count = min(p + r + 1u, vec2u(n.w, n.h)) - first;
    return sum / f32(count.x * count.y);
}

// Bend a correction so that it never passes five deviations; up to three it is left alone.
fn limit(d: f32) -> f32 {
    return sign(d) * (3.0 + 2.0 * (1.0 - exp(-(abs(d) - 3.0) / 2.0)));
}

@compute @workgroup_size(16, 16)
fn hold(@builtin(workgroup_id) group: vec3u, @builtin(local_invocation_id) own: vec3u, @builtin(local_invocation_index) lane: u32) {
    let first = vec2u(group.x * 16u, group.y * 16u + n.y);
    for (var i = lane; i < 22u * 22u; i += 256u) {
        let q = first + vec2u(i % 22u, i / 22u) - 3u;
        var v = 0.0;
        // Left of the frame and above it the numbers are huge.
        if q.x < n.w && q.y < n.h {
            let at = q.y * n.w + q.x;
            let e = stable[at] - clean[q.y % n.ring * n.w + q.x];
            v = min(e * e, 16.0);
        }
        held[i] = v;
    }
    let p = first + own.xy;
    let off = mean_around(p, own.xy, lane, 3u);
    if p.x >= n.w || p.y >= n.h {
        return;
    }
    let at = p.y * n.w + p.x;
    let c = colour(p);
    let found = clean[p.y % n.ring * n.w + p.x];
    var to: f32;
    if n.averaged == 1u {
        to = from_mean(c, found);
    } else {
        to = straight(c, found);
    }
    var back = 0.0;
    if off > n.most {
        back = 1.0 - n.most / off;
    }
    var way = (1.0 - back) * n.mix;
    let moved = (found - stable[at]) * (1.0 - back);
    if abs(moved) > 3.0 {
        let range = around(p);
        if found < range.x - 2.0 || found > range.y + 2.0 {
            way *= limit(moved) / moved;
        }
    }
    let v = data[at];
    made[(p.y - n.y) * n.w + p.x] = v + (to - v) * way;
}

// By colour what the picture misses the sensor by, capped, and how many photosites that is.
@compute @workgroup_size(8, 8)
fn count(@builtin(global_invocation_id) id: vec3u) {
    let cell = vec2u(id.x, id.y + n.y);
    if cell.x >= n.cw || cell.y >= n.ch {
        return;
    }
    var sum = array<vec4f, 2>();
    for (var i = 0u; i < CELL * CELL; i++) {
        let p = cell * CELL + vec2u(i % CELL, i / CELL);
        if p.x < n.w && p.y < n.h {
            let at = p.y * n.w + p.x;
            let c = colour(p);
            let most = 4.0 * sqrt(variance(c, made[at]));
            sum[0][c] += clamp(data[at] - made[at], -most, most);
            sum[1][c] += 1.0;
        }
    }
    let to = (cell.y * n.cw + cell.x) * 2u;
    sums[to] = sum[0];
    sums[to + 1u] = sum[1];
}

// The mean of eight numbers a cell over the cells within `reach`, along a row or down.
@compute @workgroup_size(8, 8)
fn average(@builtin(global_invocation_id) id: vec3u) {
    let cell = vec2u(id.x, id.y + n.y);
    if cell.x >= n.cw || cell.y >= n.ch {
        return;
    }
    let at = cell.y * n.cw + cell.x;
    let i = select(cell.x, cell.y, n.down == 1u);
    let size = select(n.cw, n.ch, n.down == 1u);
    let step = select(1u, n.cw, n.down == 1u);
    let first = i - min(i, n.reach);
    let end = min(i + n.reach + 1u, size);
    var a = vec4f();
    var b = vec4f();
    for (var k = first; k < end; k++) {
        let from_at = (at + k * step - i * step) * 2u;
        a += cells[from_at];
        b += cells[from_at + 1u];
    }
    sums[at * 2u] = a / f32(end - first);
    sums[at * 2u + 1u] = b / f32(end - first);
}

// Shift the picture to the brightness the sensor has over wide areas.
@compute @workgroup_size(8, 8)
fn settle(@builtin(global_invocation_id) id: vec3u) {
    let p = vec2u(id.x, id.y + n.y);
    if p.x >= n.w || p.y >= n.h {
        return;
    }
    let size = vec2u(n.cw, n.ch);
    let t = clamp((vec2f(p) + 0.5) / f32(CELL) - 0.5, vec2f(), vec2f(size - 1u));
    let a = min(vec2u(t), max(size, vec2u(2u)) - 2u);
    let b = min(a + 1u, size - 1u);
    let f = t - vec2f(a);
    let c = colour(p);
    let top = mix(off(a, c), off(vec2u(b.x, a.y), c), f.x);
    let low = mix(off(vec2u(a.x, b.y), c), off(b, c), f.x);
    made[p.y * n.w + p.x] += mix(top, low, f.y);
}

fn off(cell: vec2u, c: u32) -> f32 {
    let at = (cell.y * n.cw + cell.x) * 2u;
    let k = cells[at + 1u][c];
    if k > 0.0 {
        return cells[at][c] / k;
    }
    return 0.0;
}

// ── One local brightness for all photosites of a colour ──

// Of each cell of 6 every colour's mean, a photosite counting by one over its variance.
@compute @workgroup_size(8, 8)
fn weigh(@builtin(global_invocation_id) id: vec3u) {
    let cell = vec2u(id.x, id.y + n.y);
    if cell.x >= n.sw || cell.y >= n.sh {
        return;
    }
    var sum = vec4f();
    var count = vec4f();
    for (var i = 0u; i < SIDE * SIDE; i++) {
        let p = cell * SIDE + vec2u(i % SIDE, i / SIDE);
        let c = colour(p);
        let v = made[p.y * n.w + p.x];
        let k = 1.0 / max(variance(c, v), 1e-20);
        sum[c] += k * v;
        count[c] += k;
    }
    level[cell.y * n.sw + cell.x] = sum / max(count, vec4f(1e-20));
}

// By kind of place: how far the picture lies from its colour's local mean, how far the sensor
// from the picture, and what both count for.
@compute @workgroup_size(8, 8)
fn compare(@builtin(global_invocation_id) id: vec3u) {
    let cell = vec2u(id.x, id.y + n.y);
    if cell.x >= n.sw || cell.y >= n.sh {
        return;
    }
    let size = vec2f(vec2u(n.sw, n.sh));
    var sum: array<vec3f, PLACES>;
    for (var k = 0u; k < PLACES; k++) {
        sum[k] = vec3f();
    }
    for (var i = 0u; i < SIDE * SIDE; i++) {
        let p = cell * SIDE + vec2u(i % SIDE, i / SIDE);
        let c = colour(p);
        // Beyond the outer centres the slope goes on.
        let t = (vec2f(p) - CENTRE[c]) / f32(SIDE);
        let a = clamp(floor(t), vec2f(), size - 2.0);
        let f = t - a;
        let at_cell = u32(a.y) * n.sw + u32(a.x);
        let top = mix(levels[at_cell][c], levels[at_cell + 1u][c], f.x);
        let low = mix(levels[at_cell + n.sw][c], levels[at_cell + n.sw + 1u][c], f.x);
        let near = top + (low - top) * f.y;
        let at = p.y * n.w + p.x;
        let v = made[at];
        let own = max(variance(c, v), 1e-20);
        let one = sqrt(own);
        sum[PLACE[i]] += vec3f(clamp(v - near, -2.0 * one, 2.0 * one) / own, clamp(data[at] - v, -4.0 * one, 4.0 * one) / own, 1.0 / own);
    }
    let to = (cell.y * n.sw + cell.x) * PLACES * 3u;
    for (var k = 0u; k < PLACES; k++) {
        miss[to + k * 3u] = sum[k].x;
        miss[to + k * 3u + 1u] = sum[k].y;
        miss[to + k * 3u + 2u] = sum[k].z;
    }
}

// How far each kind of place lies off the others of its colour, and how far the sensor says so.
fn apart(t: ptr<function, array<vec3f, PLACES>>) -> array<vec2f, PLACES> {
    var out: array<vec2f, PLACES>;
    var mean = array<vec2f, 3>();
    for (var k = 0u; k < PLACES; k++) {
        let v = (*t)[k];
        out[k] = vec2f(v.x, v.x + v.y) / max(v.z, 1e-20);
        mean[KIND[k]] += out[k] / KINDS[KIND[k]];
    }
    for (var k = 0u; k < PLACES; k++) {
        out[k] -= mean[KIND[k]];
    }
    return out;
}

@compute @workgroup_size(8, 8)
fn judge(@builtin(global_invocation_id) id: vec3u) {
    let cell = vec2u(id.x, id.y + n.y);
    if cell.x >= n.sw || cell.y >= n.sh {
        return;
    }
    let i = cell.y * n.sw + cell.x;
    let shows = ramp(seen[cell.y / 2u * n.cw + cell.x / 2u], 1.0, 1.5);
    if shows == 0.0 {
        for (var k = 0u; k < PLACES; k++) {
            fix[i * PLACES + k] = 0.0;
        }
        return;
    }
    // 3x3 cells; one-sided at the border would let a slope in, so there only the cell.
    let size = vec2u(n.sw, n.sh);
    let inside = vec2u((cell > vec2u()) & (cell + 1u < size));
    var own: array<vec3f, PLACES>;
    var wide: array<vec3f, PLACES>;
    for (var k = 0u; k < PLACES; k++) {
        wide[k] = vec3f();
    }
    for (var y = cell.y - inside.y; y <= cell.y + inside.y; y++) {
        for (var x = cell.x - inside.x; x <= cell.x + inside.x; x++) {
            let at = (y * n.sw + x) * PLACES * 3u;
            for (var k = 0u; k < PLACES; k++) {
                let v = vec3f(misses[at + k * 3u], misses[at + k * 3u + 1u], misses[at + k * 3u + 2u]);
                wide[k] += v;
                if x == cell.x && y == cell.y {
                    own[k] = v;
                }
            }
        }
    }
    let here = apart(&own);
    let near = apart(&wide);
    for (var k = 0u; k < PLACES; k++) {
        let c = KIND[k];
        let noise = n.kin / max(wide[k].z, 1e-20) * (1.0 - 1.0 / KINDS[c]);
        let unproven = near[k].x * min(9.0 * noise / max(near[k].y * near[k].y, 1e-20), 1.0);
        // How many photosites of each kind a cell has.
        let each = f32(SIDE * SIDE / PLACES);
        let clear = levels[i][c] * sqrt(max(own[k].z, 1e-20) / each);
        fix[i * PLACES + k] = shows * (unproven + clearness(clear, 1.0, 6.0) * (here[k].x - unproven));
    }
}

// The cell of 6 above and left of a photosite's place between the centres, and how far on.
struct Spot {
    at: u32,
    f: vec2f,
}
fn spot(p: vec2u) -> Spot {
    let size = vec2u(n.sw, n.sh);
    let t = clamp((vec2f(p) - 2.5) / f32(SIDE), vec2f(), vec2f(size - 1u));
    let a = min(vec2u(t), size - 2u);
    return Spot(a.y * n.sw + a.x, t - vec2f(a));
}

@compute @workgroup_size(8, 8)
fn mend(@builtin(global_invocation_id) id: vec3u) {
    let p = vec2u(id.x, id.y + n.y);
    if p.x >= n.w || p.y >= n.h {
        return;
    }
    let s = spot(p);
    let k = PLACE[p.y % SIDE * SIDE + p.x % SIDE];
    let top = mix(fixes[s.at * PLACES + k], fixes[(s.at + 1u) * PLACES + k], s.f.x);
    let low = mix(fixes[(s.at + n.sw) * PLACES + k], fixes[(s.at + n.sw + 1u) * PLACES + k], s.f.x);
    made[p.y * n.w + p.x] -= mix(top, low, s.f.y);
}

// ── Colour noise wider than any patch ──

// Each cell's mean and variance by colour as `average` takes them: the weight, the means by it,
// the variances by its square. `level`: the mean, and the signal over the noise of a photosite.
@compute @workgroup_size(8, 8)
fn tones(@builtin(global_invocation_id) id: vec3u) {
    let cell = vec2u(id.x, id.y + n.y);
    if cell.x >= n.sw || cell.y >= n.sh {
        return;
    }
    var mean = vec3f();
    var noise = vec3f();
    var count = vec3f();
    for (var i = 0u; i < SIDE * SIDE; i++) {
        let p = cell * SIDE + vec2u(i % SIDE, i / SIDE);
        let c = colour(p);
        let v = made[p.y * n.w + p.x];
        mean[c] += v;
        noise[c] += variance(c, v);
        count[c] += 1.0;
    }
    let one = max(sqrt((noise.x + noise.y + noise.z) / f32(SIDE * SIDE)), 1e-12);
    mean /= count;
    noise /= count * count;
    let at = cell.y * n.sw + cell.x;
    level[at] = vec4f(mean, (mean.x + mean.y + mean.z) / 3.0 / one);
    let total = noise.x + noise.y + noise.z;
    let k = 1.0 / max(total, 1e-12);
    sums[at * 2u] = vec4f(k, k * mean);
    // The last is not averaged for anybody but itself: the noise of the cell's mean.
    sums[at * 2u + 1u] = vec4f(k * k * noise, sqrt(total));
}

// From ever smaller areas: the colour the wider ones tell, and of what this one says beside it
// as much as is more than noise. `sums` holds a colour and its light for each cell.
@compute @workgroup_size(8, 8)
fn keep(@builtin(global_invocation_id) id: vec3u) {
    let cell = vec2u(id.x, id.y + n.y);
    if cell.x >= n.sw || cell.y >= n.sh {
        return;
    }
    let at = cell.y * n.sw + cell.x;
    let a = cells[at * 2u];
    let v = a.yzw / a.x;
    let brightness = (v.x + v.y + v.z) / 3.0;
    if n.widest == 1u {
        level[at] = vec4f(v, brightness);
        return;
    }
    let wide = level[at];
    let r = 2.0 * f32(n.reach) + 1.0;
    let spread = pow((2.0 * r * r + 1.0) / (3.0 * r * r * r), 2.0);
    let noise = max(cells[at * 2u + 1u].xyz / (a.x * a.x) * spread, vec3f(1e-20));
    let part = max(wide.xyz, vec3f()) + sqrt(noise.x + noise.y + noise.z);
    let told = wide.xyz + 3.0 * (brightness - wide.w) / (part.x + part.y + part.z) * part;
    let e = (v - told) * (v - told) / noise;
    let kept = max(1.0 - 3.0 / max((e.x + e.y + e.z) / 2.0, 1e-12), 0.0);
    level[at] = vec4f(told + kept * (v - told), brightness);
}

// How much of a cell's colour the areas give where noise stands high against the picture.
fn dark(at: u32) -> f32 {
    return n.mix * clearness(levels[at].w, 1.0, 16.0);
}

// `cells`: `keep`'s; `levels`: `tones`'.
@group(0) @binding(19) var<storage, read> kept: array<vec4f>;

@compute @workgroup_size(8, 8)
fn tint(@builtin(global_invocation_id) id: vec3u) {
    let p = vec2u(id.x, id.y + n.y);
    if p.x >= n.w || p.y >= n.h {
        return;
    }
    let s = spot(p);
    let c = colour(p);
    let at = vec4u(s.at, s.at + 1u, s.at + n.sw, s.at + n.sw + 1u);
    var v: vec4f;
    for (var i = 0u; i < 4u; i++) {
        v[i] = dark(at[i]) * (kept[at[i]][c] - levels[at[i]][c]);
    }
    made[p.y * n.w + p.x] += mix(mix(v.x, v.y, s.f.x), mix(v.z, v.w, s.f.x), s.f.y);
}

// Where the signal is lost in its noise the areas give the colour, and only brightness is drawn
// finer than them. Reads `there`, writes `made`.
@compute @workgroup_size(8, 8)
fn deepen(@builtin(global_invocation_id) id: vec3u) {
    let p = vec2u(id.x, id.y + n.y);
    if p.x >= n.w || p.y >= n.h {
        return;
    }
    let own = (p.y - n.y) * n.w + p.x;
    let s = spot(p);
    let at = vec4u(s.at, s.at + 1u, s.at + n.sw, s.at + n.sw + 1u);
    var to = array<vec4f, 4>();
    var deep: vec4f;
    var floors: vec4f;
    for (var i = 0u; i < 4u; i++) {
        deep[i] = n.mix * clearness(levels[at[i]].w, 0.5, 2.0);
        to[i] = kept[at[i]];
        floors[i] = cells[at[i] * 2u + 1u].w;
    }
    let k = mix(mix(deep.x, deep.y, s.f.x), mix(deep.z, deep.w, s.f.x), s.f.y);
    let v = there[p.y * n.w + p.x];
    if k <= 0.0 {
        made[own] = v;
        return;
    }
    let first = max(vec2i(p) - AROUND, vec2i());
    let end = min(vec2i(p) + AROUND + 1, vec2i(vec2u(n.w, n.h)));
    var sum = vec3f();
    var count = vec3f();
    for (var y = first.y; y < end.y; y++) {
        for (var x = first.x; x < end.x; x++) {
            let q = vec2u(vec2i(x, y));
            let c = colour(q);
            sum[c] += there[q.y * n.w + q.x];
            count[c] += 1.0;
        }
    }
    let near = sum / max(count, vec3f(1e-6));
    let area = mix(mix(to[0], to[1], s.f.x), mix(to[2], to[3], s.f.x), s.f.y).xyz;
    let brightness = (near.x + near.y + near.z - (area.x + area.y + area.z)) / 3.0;
    let floor_here = mix(mix(floors.x, floors.y, s.f.x), mix(floors.z, floors.w, s.f.x), s.f.y);
    let part = max(area, vec3f()) + floor_here;
    let c = colour(p);
    made[own] = v + k * (area[c] + 3.0 * brightness * part[c] / (part.x + part.y + part.z) - v);
}

// ── The network's part ──

var<workgroup> part: array<f32, 256>;

// From `clean`, the patches' picture: how much of the network's goes into the mixture.
@compute @workgroup_size(16, 16)
fn shares(@builtin(workgroup_id) group: vec3u, @builtin(local_invocation_id) own: vec3u, @builtin(local_invocation_index) lane: u32) {
    let first = vec2u(group.x * 16u, group.y * 16u + n.y);
    for (var i = lane; i < 28u * 28u; i += 256u) {
        let q = first + vec2u(i % 28u, i / 28u) - 6u;
        var v = 0.0;
        if q.x < n.w && q.y < n.h {
            v = from_mean(colour(q), clean[q.y * n.w + q.x]);
        }
        held[i] = v;
    }
    let p = first + own.xy;
    let mean = mean_around(p, own.xy, lane, 6u);
    var v = 0.0;
    if p.x < n.w && p.y < n.h {
        let cell = p.y / CELL * n.cw + p.x / CELL;
        let heavy = 1.0 + 0.3 * ramp(seen[cell], 12.0, 18.0);
        let clear = mean / sqrt(variance(colour(p), mean));
        v = min(clearness(clear, 0.7, 16.0), 0.5) * heavy * seen[n.cw * n.ch + cell];
    }
    part[lane] = v;
    workgroupBarrier();
    if p.x < n.w && p.y < n.h && p.x % 2u == 0u {
        parts[p.y * ((n.w + 1u) / 2u) + p.x / 2u] = pack2x16unorm(vec2f(part[lane], part[lane + 1u]));
    }
}

fn share_of(p: vec2u) -> f32 {
    return unpack2x16unorm(share[p.y * ((n.w + 1u) / 2u) + p.x / 2u])[p.x % 2u];
}

// Whether any photosite of a cell of 12, counted in the network's pattern, asks for it.
@compute @workgroup_size(8, 8)
fn ask(@builtin(global_invocation_id) id: vec3u) {
    let cell = vec2u(id.x, id.y + n.y);
    if cell.x >= n.asked {
        return;
    }
    var any_here = 0u;
    for (var i = 0u; i < CELL * CELL; i++) {
        // Left of the frame and above it the numbers are huge.
        let p = cell * CELL + vec2u(i % CELL, i / CELL) - n.shift;
        if p.x < n.w && p.y < n.h && share_of(p) > 0.0 {
            any_here = 1u;
        }
    }
    asks[cell.y * n.asked + cell.x] = any_here;
}

@compute @workgroup_size(8, 8)
fn join(@builtin(global_invocation_id) id: vec3u) {
    let p = vec2u(id.x, id.y + n.y);
    if p.x < n.w && p.y < n.h {
        let at = p.y * n.w + p.x;
        let k = share_of(p);
        if k > 0.0 {
            made[at] += (there[at] - made[at]) * k;
        }
    }
}
