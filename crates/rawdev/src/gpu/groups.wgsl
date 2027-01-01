// The groups of look-alike patches: `denoise/patches.rs`, `shrink` and what it calls. A thread
// group does the references of one block, 4x4 of them, one after the other; all 64 threads work
// on the group at hand.
//
// The loader puts first: P, KEEP, STRIDE, R, COUNT, WORDS as in match.wgsl, STEP (what the
// places of the candidates are apart along an axis), and AGAIN (whether an earlier estimate
// guides the group).

const N = P * P;
// Fours in a row of a matrix.
const Q = N / 4u;
// What one reference looks at, and what a block of them writes to.
const SIDE = 2u * R + P;
const FOOT = 3u * STRIDE + SIDE;
const REACH = 2u * R + 1u;

struct Numbers {
    w: u32,
    h: u32,
    across: u32,
    // The first job of this run, and the first of those that share the room of the blocks.
    job: u32,
    slot: u32,
    // What the largest variance of pure noise is multiplied by.
    wider: f32,
}
struct Job {
    x: u32,
    y: u32,
    first: u32,
    count: u32,
}
@group(0) @binding(0) var<uniform> n: Numbers;
@group(0) @binding(1) var<storage, read> guide: array<f32>;
@group(0) @binding(2) var<storage, read> noisy: array<f32>;
@group(0) @binding(3) var<storage, read> steps: array<vec2i>;
@group(0) @binding(4) var<storage, read> members: array<u32>;
// By how far a patch lies from the search window's corner: 1 + which candidate it is, or 0.
@group(0) @binding(5) var<storage, read> which: array<u32>;
@group(0) @binding(6) var<storage, read> jobs: array<Job>;
@group(0) @binding(7) var<storage, read> needed: array<u32>;
// The blocks' sums and weights.
@group(0) @binding(8) var<storage, read_write> blocks: array<vec2f>;

var<workgroup> like: array<f32, SIDE * SIDE>;
var<workgroup> raw: array<f32, SIDE * SIDE>;
var<workgroup> places: array<u32, KEEP>;
var<workgroup> middle: array<f32, N>;
var<workgroup> base: array<f32, N>;
var<workgroup> matrix: array<vec4f, N * Q>;
var<workgroup> pivot: array<vec4f, Q>;
var<workgroup> column: array<f32, N>;
var<workgroup> total: array<vec2f, FOOT * FOOT>;
var<workgroup> go: u32;

fn place(r: vec2u) -> vec2i {
    return vec2i(min(r * STRIDE, vec2u(n.w, n.h) - P));
}

// Where value `c` of a patch lies from its corner in a window.
fn within(c: u32) -> u32 {
    return c / P * SIDE + c % P;
}

// `matrix` = the covariance of the group in `like`, about `middle`, of `k` patches.
fn covariance(lane: u32, k: u32) {
    for (var e = lane; e < N * Q; e += 64u) {
        let i = e / Q;
        let j = e % Q;
        if j < i / 4u {
            // The lower half is the upper one.
            continue;
        }
        let at = within(i);
        let to = vec4u(within(4u * j), within(4u * j + 1u), within(4u * j + 2u), within(4u * j + 3u));
        let ci = middle[i];
        let cj = vec4f(middle[4u * j], middle[4u * j + 1u], middle[4u * j + 2u], middle[4u * j + 3u]);
        var sum = vec4f();
        for (var m = 0u; m < k; m++) {
            let p = places[m];
            sum += (like[p + at] - ci) * (vec4f(like[p + to.x], like[p + to.y], like[p + to.z], like[p + to.w]) - cj);
        }
        matrix[e] = sum / f32(k);
    }
    workgroupBarrier();
    for (var e = lane; e < N * Q; e += 64u) {
        let i = e / Q;
        let j = e % Q;
        if j < i / 4u {
            matrix[e] = vec4f(
                matrix[4u * j * Q + i / 4u][i % 4u],
                matrix[(4u * j + 1u) * Q + i / 4u][i % 4u],
                matrix[(4u * j + 2u) * Q + i / 4u][i % 4u],
                matrix[(4u * j + 3u) * Q + i / 4u][i % 4u],
            );
        }
    }
    workgroupBarrier();
}

// The means of a window's values over the group.
fn mean(guided: bool, c: u32, k: u32) -> f32 {
    let at = within(c);
    var sum = 0.0;
    for (var m = 0u; m < k; m++) {
        if guided {
            sum += like[places[m] + at];
        } else {
            sum += raw[places[m] + at];
        }
    }
    return sum / f32(k);
}

FILTER

@compute @workgroup_size(64)
fn groups(@builtin(workgroup_id) group: vec3u, @builtin(local_invocation_index) lane: u32) {
    let slot = n.job + group.x;
    let job = jobs[slot];
    let origin = place(vec2u(job.x, job.y) * 4u) - i32(R);
    for (var i = lane; i < FOOT * FOOT; i += 64u) {
        total[i] = vec2f();
    }
    for (var r = 0u; r < job.count; r++) {
        let me = needed[job.first + r];
        let at = place(vec2u(me % n.across, me / n.across));
        let corner = at - i32(R);
        // Small numbers round less: everything is taken from the level at the reference.
        let own = u32(at.y) * n.w + u32(at.x);
        let level = noisy[own];
        let guided = guide[own];
        for (var i = lane; i < SIDE * SIDE; i += 64u) {
            let p = corner + vec2i(vec2u(i % SIDE, i / SIDE));
            var v = vec2f();
            if p.x >= 0 && p.y >= 0 && p.x < i32(n.w) && p.y < i32(n.h) {
                let q = u32(p.y) * n.w + u32(p.x);
                v = vec2f(guide[q] - guided, noisy[q] - level);
            }
            like[i] = v.x;
            raw[i] = v.y;
        }
        // The members in their order.
        var bits: array<u32, WORDS>;
        var k = 0u;
        for (var i = 0u; i < WORDS; i++) {
            bits[i] = members[me * WORDS + i];
            k += countOneBits(bits[i]);
        }
        for (var i = lane; i < COUNT; i += 64u) {
            if (bits[i / 32u] >> (i % 32u) & 1u) == 1u {
                var before = countOneBits(bits[i / 32u] & ((1u << (i % 32u)) - 1u));
                for (var j = 0u; j < i / 32u; j++) {
                    before += countOneBits(bits[j]);
                }
                let s = vec2u(steps[i] + i32(R));
                places[before] = s.y * SIDE + s.x;
            }
        }
        workgroupBarrier();
        if lane < N {
            middle[lane] = mean(true, lane, k);
            column[lane] = mean(false, lane, k);
        }
        workgroupBarrier();
        var centre: f32;
        if lane < N {
            centre = column[lane];
        }
        covariance(lane, k);
        filtering(lane, f32(k));
        // What the filter leaves of the group's mean, so that a patch goes through it as it is.
        if lane < N {
            middle[lane] = centre;
        }
        workgroupBarrier();
        var left = f32(N) / f32(k);
        for (var i = 0u; i < N; i++) {
            left += matrix[i * Q + i / 4u][i % 4u];
        }
        let trust = 1.0 / max(left, 0.05);
        if lane < N {
            var b = centre;
            for (var j = 0u; j < Q; j++) {
                b -= dot(matrix[lane * Q + j], vec4f(middle[4u * j], middle[4u * j + 1u], middle[4u * j + 2u], middle[4u * j + 3u]));
            }
            base[lane] = b;
        }
        workgroupBarrier();
        // Each photosite of the window takes what the patches over it say of it.
        let shift = vec2u(corner - origin);
        for (var i = lane; i < SIDE * SIDE; i += 64u) {
            let p = vec2u(i % SIDE, i / SIDE);
            // The candidates are a whole number of STEP from the reference.
            let from_x = (p.x + STEP * R - R) % STEP;
            let from_y = (p.y + STEP * R - R) % STEP;
            var sum = vec2f();
            for (var y = from_y; y < P; y += STEP) {
                for (var x = from_x; x < P; x += STEP) {
                    if x > p.x || y > p.y || p.x - x >= REACH || p.y - y >= REACH {
                        continue;
                    }
                    let c = p - vec2u(x, y);
                    let candidate = which[c.y * REACH + c.x];
                    if candidate == 0u || (bits[(candidate - 1u) / 32u] >> ((candidate - 1u) % 32u) & 1u) == 0u {
                        continue;
                    }
                    let own = y * P + x;
                    let patch_at = c.y * SIDE + c.x;
                    var v = base[own];
                    for (var j = 0u; j < Q; j++) {
                        let d = vec4f(
                            raw[patch_at + within(4u * j)],
                            raw[patch_at + within(4u * j + 1u)],
                            raw[patch_at + within(4u * j + 2u)],
                            raw[patch_at + within(4u * j + 3u)],
                        );
                        v += dot(matrix[own * Q + j], d);
                    }
                    sum += vec2f(trust * (v + level), trust);
                }
            }
            if sum.y > 0.0 {
                let to = shift + p;
                total[to.y * FOOT + to.x] += sum;
            }
        }
        workgroupBarrier();
    }
    let to = (slot - n.slot) * FOOT * FOOT;
    for (var i = lane; i < FOOT * FOOT; i += 64u) {
        blocks[to + i] = total[i];
    }
}
