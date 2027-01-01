// The demosaic net, `demosaic.rs`, over a strip of the frame. A quad is 2x2 photosites. Places
// count in the pattern the net was trained on, in which the frame begins at `shift`.
//
// The loader puts first: PHASES, FIRST and WINDOW (sides of the first layer's window and of the
// linear ones), EXTRA (gated windows), REACH (quads the layers look past a strip), MARGIN (the
// same in photosites), E and SOFT.

const FOURS = 4u;
const TAPS = FIRST * FIRST;
const UNDER = WINDOW * WINDOW;

struct Numbers {
    w: u32,
    h: u32,
    shift: vec2u,
    // Quads across the frame, the strip's first row of them, and how many rows it has.
    across: u32,
    first: u32,
    rows: u32,
}
@group(0) @binding(0) var<uniform> n: Numbers;
@group(0) @binding(1) var<storage, read> frame: array<f32>;
// Where each column, then each row, of the pattern lies in the frame, mirrored at its edges.
@group(0) @binding(2) var<storage, read> folds: array<u32>;
// White balance by place in the frame's 6x6.
@group(0) @binding(3) var<storage, read> gains: array<f32>;
@group(0) @binding(4) var<storage, read_write> opened: array<f32>;

fn wide() -> u32 {
    return 2u * (n.across + MARGIN);
}

@compute @workgroup_size(8, 8)
fn open(@builtin(global_invocation_id) id: vec3u) {
    if id.x >= wide() || id.y >= 2u * (n.rows + MARGIN) {
        return;
    }
    let x = folds[id.x];
    let y = folds[wide() + 2u * n.first + id.y];
    let v = frame[y * n.w + x] * gains[y % 6u * 6u + x % 6u];
    opened[id.y * wide() + id.x] = v / sqrt(abs(v) + E);
}

@group(0) @binding(5) var<storage, read> input: array<f32>;
@group(0) @binding(6) var<storage, read> weights: array<vec4f>;
@group(0) @binding(7) var<storage, read> bias: array<vec4f>;
@group(0) @binding(8) var<storage, read_write> made: array<vec4f>;

// Which of the weight sets a quad takes; `q` counts from REACH before the pattern's start.
fn set_of(q: vec2u) -> u32 {
    let p = (q + PHASES * REACH - REACH) % PHASES;
    return p.y * PHASES + p.x;
}

@compute @workgroup_size(8, 8)
fn first(@builtin(global_invocation_id) id: vec3u) {
    let line = n.across + 2u * REACH;
    if id.x >= line || id.y >= n.rows + 2u * REACH {
        return;
    }
    let own = set_of(vec2u(id.x, id.y + n.first));
    let corner = 2u * id.xy + MARGIN - 2u * REACH - (FIRST - 2u) / 2u;
    var sum: array<vec4f, FOURS>;
    for (var g = 0u; g < FOURS; g++) {
        sum[g] = bias[own * FOURS + g];
    }
    for (var t = 0u; t < TAPS; t++) {
        let v = input[(corner.y + t / FIRST) * wide() + corner.x + t % FIRST];
        for (var g = 0u; g < FOURS; g++) {
            sum[g] += v * weights[(own * TAPS + t) * FOURS + g];
        }
    }
    for (var g = 0u; g < FOURS; g++) {
        made[(id.y * line + id.x) * FOURS + g] = max(sum[g], vec4f());
    }
}

@group(0) @binding(9) var<storage, read> before: array<vec4f>;
@group(0) @binding(10) var<storage, read> dense: array<mat4x4f>;

// Four quads by two at a time, so that the weights are read once for the eight.
@compute @workgroup_size(8, 8)
fn body(@builtin(global_invocation_id) id: vec3u) {
    let line = n.across + 2u * REACH;
    let rows = n.rows + 2u * REACH;
    let corner = vec2u(4u * id.x, 2u * id.y);
    if corner.x >= line || corner.y >= rows {
        return;
    }
    let first = (corner.y * line + corner.x) * FOURS;
    let next = first + line * FOURS;
    var sum: array<array<vec4f, 8>, FOURS>;
    for (var g = 0u; g < FOURS; g++) {
        for (var q = 0u; q < 8u; q++) {
            sum[g][q] = bias[g];
        }
    }
    for (var t = 0u; t < 9u; t++) {
        // Before the first quad and past the last one lies nothing, or somebody else's row; what
        // comes of it is not kept.
        let step = ((t / 3u) * line + t % 3u) * FOURS - (line + 1u) * FOURS;
        for (var i = 0u; i < FOURS; i++) {
            let at = first + step + i;
            let below = next + step + i;
            let a = before[at];
            let b = before[at + FOURS];
            let c = before[at + 2u * FOURS];
            let d = before[at + 3u * FOURS];
            let e = before[below];
            let f = before[below + FOURS];
            let g = before[below + 2u * FOURS];
            let h = before[below + 3u * FOURS];
            for (var o = 0u; o < FOURS; o++) {
                let k = dense[(t * FOURS + i) * FOURS + o];
                sum[o][0] += k * a;
                sum[o][1] += k * b;
                sum[o][2] += k * c;
                sum[o][3] += k * d;
                sum[o][4] += k * e;
                sum[o][5] += k * f;
                sum[o][6] += k * g;
                sum[o][7] += k * h;
            }
        }
    }
    for (var q = 0u; q < 8u; q++) {
        let p = corner + vec2u(q % 4u, q / 4u);
        // The outermost quads have no neighbours, and nobody asks for them.
        if any(p == vec2u()) || p.x + 1u >= line || p.y + 1u >= rows {
            continue;
        }
        let own = (p.y * line + p.x) * FOURS;
        for (var g = 0u; g < FOURS; g++) {
            made[own + g] = max(sum[g][q], vec4f()) + before[own + g];
        }
    }
}

// For each photosite the two colours its filter does not have.
@group(0) @binding(12) var<storage, read> gaps: array<vec2f>;
@group(0) @binding(13) var<storage, read_write> sums: array<vec2f>;

// The sums of `level::Level::filled` for a filter's cell of 2x2, in areas of 24x24: by place in
// the cell the sum of each of the two colours made there.
@compute @workgroup_size(8, 8)
fn gather(@builtin(global_invocation_id) id: vec3u) {
    let areas = vec2u((n.w + 23u) / 24u, (n.h + 23u) / 24u);
    let area = vec2u(id.x, id.y + n.first);
    if area.x >= areas.x || area.y >= areas.y {
        return;
    }
    var four = array<vec2f, 4>();
    for (var i = 0u; i < 24u * 12u; i++) {
        // The first six rows of twelve.
        let row = i / 24u;
        let p = area * 24u + vec2u(i % 24u, row / 6u * 12u + row % 6u);
        if p.x < n.w && p.y < n.h {
            four[p.y % 2u * 2u + p.x % 2u] += gaps[p.y * n.w + p.x];
        }
    }
    for (var k = 0u; k < 4u; k++) {
        sums[(area.y * areas.x + area.x) * 4u + k] = four[k];
    }
}

@group(0) @binding(11) var<storage, read_write> missing: array<f32>;

fn decode(v: vec4f) -> vec4f {
    let s = v * v;
    return 0.5 * sign(v) * (s + sqrt(s * s + 4.0 * E * s));
}

@compute @workgroup_size(8, 8)
fn last(@builtin(global_invocation_id) id: vec3u) {
    if id.x >= n.across || id.y >= n.rows {
        return;
    }
    let line = n.across + 2u * REACH;
    let own = set_of(vec2u(id.x, id.y + n.first) + REACH);
    // The correction in the first two, then the gates and what they are measured against.
    var made: array<vec4f, FOURS>;
    for (var g = 0u; g < FOURS; g++) {
        made[g] = bias[own * FOURS + g];
    }
    for (var t = 0u; t < 9u; t++) {
        let at = ((id.y + REACH + t / 3u - 1u) * line + id.x + REACH + t % 3u - 1u) * FOURS;
        for (var i = 0u; i < FOURS; i++) {
            let v = before[at + i];
            for (var g = 0u; g < FOURS; g++) {
                made[g] += dense[((own * 9u + t) * FOURS + i) * FOURS + g] * v;
            }
        }
    }
    // Each photosite's part in the blend is the same for all windows but for its gate.
    let strength = abs(made[(8u + EXTRA) / 4u][(8u + EXTRA) % 4u]) + SOFT;
    var gates: array<f32, EXTRA + 1u>;
    gates[0] = 1.0;
    for (var k = 0u; k < EXTRA; k++) {
        gates[k + 1u] = made[(8u + k) / 4u][k % 4u] / strength;
    }
    let corner = 2u * id.xy + MARGIN - (WINDOW - 2u) / 2u;
    var a = made[0];
    var b = made[1];
    for (var t = 0u; t < UNDER; t++) {
        let v = input[(corner.y + t / WINDOW) * wide() + corner.x + t % WINDOW];
        for (var k = 0u; k <= EXTRA; k++) {
            let w = ((own * UNDER + t) * (EXTRA + 1u) + k) * 2u;
            a += v * gates[k] * weights[w];
            b += v * gates[k] * weights[w + 1u];
        }
    }
    let out = array<vec4f, 2>(decode(a), decode(b));
    for (var i = 0u; i < 4u; i++) {
        // Past an edge this wraps to a number that is too large.
        let p = 2u * vec2u(id.x, id.y + n.first) + vec2u(i % 2u, i / 2u) - n.shift;
        if p.x < n.w && p.y < n.h {
            let to = 2u * (p.y * n.w + p.x);
            missing[to] = out[i / 2u][i % 2u * 2u];
            missing[to + 1u] = out[i / 2u][i % 2u * 2u + 1u];
        }
    }
}
