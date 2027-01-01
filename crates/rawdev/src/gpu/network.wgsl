// The denoising network of `denoise/small.rs`. Tiles lie one behind the other in a buffer; a
// tile's map is stored row by row, pixel by pixel, its channels in fours, with a border of one
// pixel of zeros all around.
//
// CI and CO are the fours of channels read and written; the loader puts them first.

struct Numbers {
    // The map that is read, without its border.
    w: u32,
    h: u32,
    tiles: u32,
}
@group(0) @binding(0) var<uniform> n: Numbers;
@group(0) @binding(1) var<storage, read> source: array<vec4f>;
@group(0) @binding(2) var<storage, read_write> result: array<vec4f>;
// Per four outputs and four inputs: a matrix for each place of the window.
@group(0) @binding(3) var<storage, read> weights: array<mat4x4f>;
@group(0) @binding(4) var<storage, read> bias: array<vec4f>;

fn four(a: mat4x4f, b: mat4x4f, c: mat4x4f, p: vec4f, q: vec4f, r: vec4f) -> vec4f {
    return a * p + b * q + c * r;
}

// Two rows of four pixels, and four of their channels, at a time: the weights are read once for
// the eight, and what the pixels' windows share is read once as well.
fn window(id: vec3u) -> array<vec4f, 8> {
    let o = id.z % CO;
    let line = n.w + 2u;
    let start = ((id.z / CO * (n.h + 2u) + 2u * id.y) * line + 4u * id.x) * CI;
    var a = bias[o];
    var b = a;
    var c = a;
    var d = a;
    var e = a;
    var f = a;
    var g = a;
    var h = a;
    for (var i = 0u; i < CI; i++) {
        let first = start + i;
        var p0 = source[first];
        var p1 = source[first + CI];
        var p2 = source[first + 2u * CI];
        var p3 = source[first + 3u * CI];
        var p4 = source[first + 4u * CI];
        var p5 = source[first + 5u * CI];
        for (var y = 0u; y < 3u; y++) {
            let k = ((o * CI + i) * 3u + y) * 3u;
            let k0 = weights[k];
            let k1 = weights[k + 1u];
            let k2 = weights[k + 2u];
            a += four(k0, k1, k2, p0, p1, p2);
            b += four(k0, k1, k2, p1, p2, p3);
            c += four(k0, k1, k2, p2, p3, p4);
            d += four(k0, k1, k2, p3, p4, p5);
            // The row below, which is the upper one's next.
            let at = first + (y + 1u) * line * CI;
            p0 = source[at];
            p1 = source[at + CI];
            p2 = source[at + 2u * CI];
            p3 = source[at + 3u * CI];
            p4 = source[at + 4u * CI];
            p5 = source[at + 5u * CI];
            e += four(k0, k1, k2, p0, p1, p2);
            f += four(k0, k1, k2, p1, p2, p3);
            g += four(k0, k1, k2, p2, p3, p4);
            h += four(k0, k1, k2, p3, p4, p5);
        }
    }
    return array<vec4f, 8>(a, b, c, d, e, f, g, h);
}

// The place of the first of the eight; the second row's lie `below()` further.
fn place(id: vec3u) -> u32 {
    return ((id.z / CO * (n.h + 2u) + 2u * id.y + 1u) * (n.w + 2u) + 4u * id.x + 1u) * CO + id.z % CO;
}

fn below() -> u32 {
    return (n.w + 2u) * CO;
}

fn outside(id: vec3u) -> bool {
    return 4u * id.x >= n.w || 2u * id.y >= n.h || id.z >= n.tiles * CO;
}

// 3x3, then what is below zero is cut.
@compute @workgroup_size(4, 4, 4)
fn cut(@builtin(global_invocation_id) id: vec3u) {
    if outside(id) {
        return;
    }
    let v = window(id);
    let at = place(id);
    let next = at + below();
    result[at] = max(v[0], vec4f());
    result[at + CO] = max(v[1], vec4f());
    result[at + 2u * CO] = max(v[2], vec4f());
    result[at + 3u * CO] = max(v[3], vec4f());
    result[next] = max(v[4], vec4f());
    result[next + CO] = max(v[5], vec4f());
    result[next + 2u * CO] = max(v[6], vec4f());
    result[next + 3u * CO] = max(v[7], vec4f());
}

// 3x3, as it is.
@compute @workgroup_size(4, 4, 4)
fn same(@builtin(global_invocation_id) id: vec3u) {
    if outside(id) {
        return;
    }
    let v = window(id);
    let at = place(id);
    let next = at + below();
    result[at] = v[0];
    result[at + CO] = v[1];
    result[at + 2u * CO] = v[2];
    result[at + 3u * CO] = v[3];
    result[next] = v[4];
    result[next + CO] = v[5];
    result[next + 2u * CO] = v[6];
    result[next + 3u * CO] = v[7];
}

// 3x3, added to what is there.
@compute @workgroup_size(4, 4, 4)
fn add(@builtin(global_invocation_id) id: vec3u) {
    if outside(id) {
        return;
    }
    let v = window(id);
    let at = place(id);
    let next = at + below();
    result[at] += v[0];
    result[at + CO] += v[1];
    result[at + 2u * CO] += v[2];
    result[at + 3u * CO] += v[3];
    result[next] += v[4];
    result[next + CO] += v[5];
    result[next + 2u * CO] += v[6];
    result[next + 3u * CO] += v[7];
}

// 2x2 pixels become one.
@compute @workgroup_size(4, 4, 4)
fn halve(@builtin(global_invocation_id) id: vec3u) {
    let half = vec2u(n.w, n.h) / 2u;
    if id.x >= half.x || id.y >= half.y || id.z >= n.tiles * CO {
        return;
    }
    let o = id.z % CO;
    let tile = id.z / CO;
    let line = n.w + 2u;
    let start = ((tile * (n.h + 2u) + 2u * id.y + 1u) * line + 2u * id.x + 1u) * CI;
    var a = bias[o];
    for (var i = 0u; i < CI; i++) {
        let k = (o * CI + i) * 4u;
        let at = start + i;
        a += weights[k] * source[at] + weights[k + 1u] * source[at + CI];
        a += weights[k + 2u] * source[at + line * CI] + weights[k + 3u] * source[at + (line + 1u) * CI];
    }
    result[((tile * (half.y + 2u) + id.y + 1u) * (half.x + 2u) + id.x + 1u) * CO + o] = a;
}

// Each pixel becomes 2x2, by weights of their own, added to what is there.
@compute @workgroup_size(4, 4, 4)
fn double(@builtin(global_invocation_id) id: vec3u) {
    if id.x >= 2u * n.w || id.y >= 2u * n.h || id.z >= n.tiles * CO {
        return;
    }
    let o = id.z % CO;
    let tile = id.z / CO;
    let own = (id.y % 2u * 2u + id.x % 2u) * CO + o;
    let start = ((tile * (n.h + 2u) + id.y / 2u + 1u) * (n.w + 2u) + id.x / 2u + 1u) * CI;
    var a = bias[own];
    for (var i = 0u; i < CI; i++) {
        a += weights[own * CI + i] * source[start + i];
    }
    result[((tile * (2u * n.h + 2u) + id.y + 1u) * (2u * n.w + 2u) + id.x + 1u) * CO + o] += a;
}
