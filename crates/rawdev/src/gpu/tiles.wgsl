// What the denoising network reads of a frame, and what becomes of its answer.

struct Numbers {
    w: i32,
    h: i32,
    // The tile's first photosite, which may lie outside the frame.
    x: i32,
    y: i32,
    // Which tile of the maps it is, and the maps' size without their border.
    tile: u32,
    cells: u32,
    // Photosites after which the filters repeat.
    period: i32,
    range: f32,
    // Whether each photosite has a noise of its own.
    unit: u32,
}
@group(0) @binding(0) var<uniform> n: Numbers;

// --- the mean of the photosites of the same colour around each

@group(0) @binding(1) var<storage, read> stable: array<f32>;
@group(0) @binding(2) var<storage, read_write> mean: array<f32>;
// For each place of the 6x6 pattern 82 pairs: how many there are, then the steps.
@group(0) @binding(3) var<storage, read> near: array<vec2i>;

@compute @workgroup_size(8, 8)
fn local_mean(@builtin(global_invocation_id) id: vec3u) {
    let p = vec2i(id.xy) + vec2i(0, n.y);
    if p.x >= n.w || p.y >= n.h {
        return;
    }
    let list = u32(p.y % 6 * 6 + p.x % 6) * 82u;
    var sum = 0.0;
    var count = 0.0;
    for (var i = 1; i <= near[list].x; i++) {
        let q = p + near[list + u32(i)];
        if q.x >= 0 && q.y >= 0 && q.x < n.w && q.y < n.h {
            sum += stable[q.y * n.w + q.x];
            count += 1.0;
        }
    }
    mean[p.y * n.w + p.x] = sum / count;
}

// --- a tile of the frame as the network reads it

@group(0) @binding(4) var<storage, read> means: array<f32>;
@group(0) @binding(5) var<storage, read> units: array<f32>;
@group(0) @binding(6) var<storage, read_write> input: array<vec4f>;

// A coordinate past the edge, brought back in on the same place of the pattern.
fn repeated(i: i32, size: i32) -> i32 {
    if i < 0 {
        return ((i % n.period) + n.period) % n.period;
    }
    if i >= size {
        return max(i - ((i - size) / n.period + 1) * n.period, 0);
    }
    return i;
}

@compute @workgroup_size(8, 8)
fn fetch(@builtin(global_invocation_id) id: vec3u) {
    if id.x >= n.cells || id.y >= n.cells {
        return;
    }
    var v: array<vec4f, INPUTS>;
    for (var i = 0u; i < INPUTS; i++) {
        v[i] = vec4f();
    }
    for (var i = 0u; i < CELL * CELL; i++) {
        let p = vec2i(n.x, n.y) + vec2i(id.xy * CELL + vec2u(i % CELL, i / CELL));
        let at = repeated(p.y, n.h) * n.w + repeated(p.x, n.w);
        var range = n.range;
        if n.unit != 0u {
            range /= units[at];
        }
        let noise = clamp((stable[at] - means[at]) / 4.0, -4.0, 4.0);
        v[i / 4u][i % 4u] = noise;
        let j = CELL * CELL + i;
        v[j / 4u][j % 4u] = min(means[at] / range, 1.2);
        if i == 0u {
            v[CELL * CELL / 2u][0] = 4.0 / range;
        }
    }
    let line = n.cells + 2u;
    let to = ((n.tile * line + id.y + 1u) * line + id.x + 1u) * INPUTS;
    for (var i = 0u; i < INPUTS; i++) {
        input[to + i] = v[i];
    }
}

// --- the answers of the tiles together

@group(0) @binding(7) var<storage, read> answer: array<vec4f>;
@group(0) @binding(8) var<storage, read_write> sum: array<f32>;
@group(0) @binding(9) var<storage, read_write> weight: array<f32>;

fn ramp(i: i32) -> f32 {
    let edge = f32(max(min(i, TILE - 1 - i) - TRIM, 0)) + 0.5;
    return min(edge / f32(SHARED - 2 * TRIM), 1.0);
}

@compute @workgroup_size(8, 8)
fn join(@builtin(global_invocation_id) id: vec3u) {
    let p = vec2i(n.x, n.y) + vec2i(id.xy);
    if p.x < 0 || p.y < 0 || p.x >= n.w || p.y >= n.h || i32(id.x) >= TILE || i32(id.y) >= TILE {
        return;
    }
    let line = n.cells + 2u;
    let own = id.y % CELL * CELL + id.x % CELL;
    let first = ((n.tile * line + id.y / CELL + 1u) * line + id.x / CELL + 1u) * (CELL * CELL / 4u) + own / 4u;
    let k = ramp(i32(id.x)) * ramp(i32(id.y));
    let at = p.y * n.w + p.x;
    sum[at] += k * answer[first][own % 4u];
    weight[at] += k;
}

@group(0) @binding(10) var<storage, read> summed: array<f32>;
@group(0) @binding(11) var<storage, read> weighed: array<f32>;
@group(0) @binding(12) var<storage, read_write> clean: array<f32>;

@compute @workgroup_size(8, 8)
fn end(@builtin(global_invocation_id) id: vec3u) {
    let p = vec2i(id.xy) + vec2i(0, n.y);
    if p.x >= n.w || p.y >= n.h {
        return;
    }
    let at = p.y * n.w + p.x;
    clean[at] = stable[at] - summed[at] / max(weighed[at], 1e-6);
}
