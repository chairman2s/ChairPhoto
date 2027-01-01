// The blocks' answers together, and the picture from them. Of the sums only the rows are there that
// blocks still add to: row y is row y % RING of `total`, zero before the first of them does.
//
// The loader puts first: P, STRIDE and R as in match.wgsl.

const FOOT = 3u * STRIDE + 2u * R + P;
const BLOCK = 4 * i32(STRIDE);

struct Numbers {
    w: u32,
    h: u32,
    // The first row done here.
    y: u32,
    // Blocks across and down; the jobs that are in the room now.
    across: u32,
    down: u32,
    slot: u32,
    slots: u32,
    // Whether what is there is an earlier estimate to be mixed with.
    again: u32,
    cells: u32,
    // The row after the last one done here, for `end`; the rows of `total`.
    last: u32,
    ring: u32,
}
@group(0) @binding(0) var<uniform> n: Numbers;
@group(0) @binding(1) var<storage, read> blocks: array<vec2f>;
// For each block 1 + its job, or 0.
@group(0) @binding(2) var<storage, read> job_of: array<u32>;
@group(0) @binding(3) var<storage, read_write> total: array<vec2f>;

@compute @workgroup_size(8, 8)
fn add(@builtin(global_invocation_id) id: vec3u) {
    let p = vec2i(vec2u(id.x, id.y + n.y));
    if p.x >= i32(n.w) || p.y >= i32(n.h) {
        return;
    }
    let last = vec2i(vec2u(n.w, n.h) - P);
    // The blocks that may reach here; the last ones begin a little sooner than their number says.
    let least = max((p + i32(R) - i32(FOOT) + 1) / BLOCK, vec2i());
    let most = min((p + i32(R) + i32(STRIDE)) / BLOCK, vec2i(vec2u(n.across, n.down)) - 1);
    var sum = vec2f();
    for (var y = least.y; y <= most.y; y++) {
        for (var x = least.x; x <= most.x; x++) {
            let job = job_of[u32(y) * n.across + u32(x)];
            if job <= n.slot || job > n.slot + n.slots {
                continue;
            }
            let at = p - (min(vec2i(x, y) * BLOCK, last) - i32(R));
            if all(at >= vec2i()) && all(at < vec2i(i32(FOOT))) {
                sum += blocks[((job - 1u - n.slot) * FOOT + u32(at.y)) * FOOT + u32(at.x)];
            }
        }
    }
    if sum.y > 0.0 {
        total[u32(p.y) % n.ring * n.w + u32(p.x)] += sum;
    }
}

@group(0) @binding(5) var<storage, read> noisy: array<f32>;
@group(0) @binding(6) var<storage, read> shown: array<f32>;
@group(0) @binding(7) var<storage, read_write> clean: array<f32>;

@compute @workgroup_size(8, 8)
fn end(@builtin(global_invocation_id) id: vec3u) {
    let p = vec2u(id.x, id.y + n.y);
    if p.x >= n.w || p.y >= n.last {
        return;
    }
    let at = p.y * n.w + p.x;
    let held = p.y % n.ring * n.w + p.x;
    let sum = total[held];
    total[held] = vec2f();
    var v = noisy[at];
    if sum.y > 0.0 {
        v = sum.x / sum.y;
    }
    if n.again == 1u {
        // On a clean photo the first estimate leaves nothing that shows.
        let first = clean[at];
        let part = clamp((shown[p.y / 12u * n.cells + p.x / 12u] - 1.4) / 0.8, 0.0, 1.0);
        v = first + (v - first) * part;
    }
    clean[at] = v;
}
