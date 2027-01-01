// The groups of look-alike patches: `denoise/patches.rs`, `shrink` and what it calls. A thread
// group does the references of one block, 4x4 of them, one after the other; all 64 threads work
// on the group at hand.
//
// The loader puts first: P, KEEP, STRIDE, R, COUNT, WORDS as in match.wgsl, AGAIN (whether an
// earlier estimate guides the group; else `guide` is the noisy picture itself), STEP (what the
// places of the candidates are apart along an axis).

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

// The window round a reference: first of the guide, then of the noisy picture. The less the
// threads of a group share, the more groups a card has at work at once.
var<workgroup> window: array<f32, SIDE * SIDE>;
var<workgroup> places: array<u32, KEEP>;
var<workgroup> middle: array<f32, N>;
var<workgroup> base: array<f32, N>;
var<workgroup> matrix: array<vec4f, N * Q>;
var<workgroup> go: u32;

fn place(r: vec2u) -> vec2i {
    return vec2i(min(r * STRIDE, vec2u(n.w, n.h) - P));
}

// Where value `c` of a patch lies from its corner in a window.
fn within(c: u32) -> u32 {
    return c / P * SIDE + c % P;
}

// Fill `window` round `corner`, from the level of the reference: small numbers round less.
fn show(lane: u32, corner: vec2i, guided: bool, level: f32) {
    for (var i = lane; i < SIDE * SIDE; i += 64u) {
        let p = corner + vec2i(vec2u(i % SIDE, i / SIDE));
        var v = 0.0;
        if p.x >= 0 && p.y >= 0 && p.x < i32(n.w) && p.y < i32(n.h) {
            let q = u32(p.y) * n.w + u32(p.x);
            if guided {
                v = guide[q] - level;
            } else {
                v = noisy[q] - level;
            }
        }
        window[i] = v;
    }
}

// The fours of the upper half of `matrix`, diagonal included. Their rows are 4 of Q, 4 of Q - 1
// and so on to 4 of 1; where Q is odd a long and a short one make one of Q, and they fill 64
// threads evenly.
const FOLDED = Q % 2u == 1u;
const UPPER = select(N * Q, 2u * Q * (Q + 1u), FOLDED);

// `matrix` = the covariance of the group in `window`, about `middle`, of `k` patches.
fn covariance(lane: u32, k: u32) {
    for (var e = lane; e < UPPER; e += 64u) {
        var i = e / Q;
        var j = e % Q;
        if j < i / 4u {
            if !FOLDED {
                // The lower half is the upper one.
                continue;
            }
            i = 4u * (Q - i / 4u) + i % 4u;
            j = Q - 1u - j;
        }
        let at = within(i);
        let to = vec4u(within(4u * j), within(4u * j + 1u), within(4u * j + 2u), within(4u * j + 3u));
        let ci = middle[i];
        let cj = vec4f(middle[4u * j], middle[4u * j + 1u], middle[4u * j + 2u], middle[4u * j + 3u]);
        var sum = vec4f();
        for (var m = 0u; m < k; m++) {
            let p = places[m];
            sum += (window[p + at] - ci) * (vec4f(window[p + to.x], window[p + to.y], window[p + to.z], window[p + to.w]) - cj);
        }
        matrix[i * Q + j] = sum / f32(k);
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

// The mean of a value of the group's patches in `window`.
fn mean(c: u32, k: u32) -> f32 {
    let at = within(c);
    var sum = 0.0;
    for (var m = 0u; m < k; m++) {
        sum += window[places[m] + at];
    }
    return sum / f32(k);
}

FILTER

SUMS

@compute @workgroup_size(64)
fn groups(@builtin(workgroup_id) group: vec3u, @builtin(local_invocation_index) lane: u32) {
    let slot = n.job + group.x;
    let job = jobs[slot];
    let origin = place(vec2u(job.x, job.y) * 4u) - i32(R);
    let to = (slot - n.slot) * FOOT * FOOT;
    open_block(lane, to);
    for (var r = 0u; r < job.count; r++) {
        let me = needed[job.first + r];
        let at = place(vec2u(me % n.across, me / n.across));
        let corner = at - i32(R);
        let own = u32(at.y) * n.w + u32(at.x);
        show(lane, corner, AGAIN, guide[own]);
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
            middle[lane] = mean(lane, k);
        }
        workgroupBarrier();
        covariance(lane, k);
        let level = noisy[own];
        if AGAIN {
            show(lane, corner, false, level);
        }
        filtering(lane, f32(k));
        if AGAIN {
            if lane < N {
                middle[lane] = mean(lane, k);
            }
            workgroupBarrier();
        }
        // What the filter leaves of the group's mean, so that a patch goes through it as it is.
        var left = f32(N) / f32(k);
        for (var i = 0u; i < N; i++) {
            left += matrix[i * Q + i / 4u][i % 4u];
        }
        let trust = 1.0 / max(left, 0.05);
        if lane < N {
            var b = middle[lane];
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
                            window[patch_at + within(4u * j)],
                            window[patch_at + within(4u * j + 1u)],
                            window[patch_at + within(4u * j + 2u)],
                            window[patch_at + within(4u * j + 3u)],
                        );
                        v += dot(matrix[own * Q + j], d);
                    }
                    sum += vec2f(trust * (v + level), trust);
                }
            }
            if sum.y > 0.0 {
                let there = shift + p;
                gain(to, there.y * FOOT + there.x, sum);
            }
        }
        close_patch();
        workgroupBarrier();
    }
    close_block(lane, to);
}
