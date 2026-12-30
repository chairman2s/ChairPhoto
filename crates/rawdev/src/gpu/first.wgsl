// The same filter from a noisy group of 4x4 patches: the directions of `matrix` whose variance
// noise alone could explain are dropped, the others keep their excess over 1. They are taken off
// one by one, the strongest first, until a cheap exact test says that none is left.
//
// N * Q is 64: each thread holds one four of every matrix.

var<workgroup> power: array<vec4f, 64>;
var<workgroup> along: array<f32, 16>;

fn unit(v: array<vec4f, 4>) -> array<vec4f, 4> {
    let size = max(sqrt(dot(v[0], v[0]) + dot(v[1], v[1]) + dot(v[2], v[2]) + dot(v[3], v[3])), 1e-20);
    return array<vec4f, 4>(v[0] / size, v[1] / size, v[2] / size, v[3] / size);
}

fn line() -> array<vec4f, 4> {
    var v: array<vec4f, 4>;
    for (var j = 0u; j < 4u; j++) {
        v[j] = vec4f(along[4u * j], along[4u * j + 1u], along[4u * j + 2u], along[4u * j + 3u]);
    }
    return v;
}

fn filtering(lane: u32, k: f32) {
    let r = lane / 4u;
    let j = lane % 4u;
    var c = matrix[lane];
    var kept = vec4f();
    let part = 1.0 + sqrt(f32(N) / k);
    let edge = n.wider * part * part;
    for (var turn = 0u; turn < N; turn++) {
        // Is every variance below `edge`? Then `edge - c` is positive and has a Cholesky factor.
        var a = -c;
        if j == r / 4u {
            a[r % 4u] += edge;
            column[r] = a[r % 4u];
        }
        workgroupBarrier();
        // It has none where a number on its diagonal is not positive: most often the answer is as
        // near as that.
        if lane == 0u {
            var positive = true;
            for (var i = 0u; i < N; i++) {
                positive = positive && column[i] > 0.0;
            }
            go = u32(!positive);
        }
        if workgroupUniformLoad(&go) == 0u {
            var positive = true;
            for (var i = 0u; i < N; i++) {
                if r == i {
                    pivot[j] = a;
                }
                if j == i / 4u {
                    column[r] = a[i % 4u];
                }
                workgroupBarrier();
                let own = column[i];
                positive = positive && own > 0.0;
                if r > i {
                    a -= column[r] / own * pivot[j];
                }
                workgroupBarrier();
            }
            if lane == 0u {
                go = u32(!positive);
            }
            if workgroupUniformLoad(&go) == 0u {
                break;
            }
        }
        // The strongest direction outgrows the others in the powers of the matrix: first its
        // fourth, then a vector sent through that a few times.
        var p = c;
        for (var twice = 0u; twice < 2u; twice++) {
            power[lane] = p;
            workgroupBarrier();
            var size = 1e-20;
            for (var i = 0u; i < N; i++) {
                size = max(size, power[i * 4u + i / 4u][i % 4u]);
            }
            var q = vec4f();
            for (var i = 0u; i < N; i++) {
                q += power[r * 4u + i / 4u][i % 4u] / size * power[i * 4u + j];
            }
            p = q;
            workgroupBarrier();
        }
        power[lane] = p;
        workgroupBarrier();
        var most = 0u;
        var top = power[0].x;
        for (var i = 1u; i < N; i++) {
            let v = power[i * 4u + i / 4u][i % 4u];
            if v > top {
                top = v;
                most = i;
            }
        }
        var dir = unit(array<vec4f, 4>(power[most * 4u], power[most * 4u + 1u], power[most * 4u + 2u], power[most * 4u + 3u]));
        for (var i = 0u; i < 4u; i++) {
            if lane < N {
                let at = lane * 4u;
                along[lane] = dot(power[at], dir[0]) + dot(power[at + 1u], dir[1]) + dot(power[at + 2u], dir[2]) + dot(power[at + 3u], dir[3]);
            }
            workgroupBarrier();
            dir = unit(line());
            workgroupBarrier();
        }
        power[lane] = c;
        workgroupBarrier();
        if lane < N {
            let at = lane * 4u;
            along[lane] = dot(power[at], dir[0]) + dot(power[at + 1u], dir[1]) + dot(power[at + 2u], dir[2]) + dot(power[at + 3u], dir[3]);
        }
        workgroupBarrier();
        let to = line();
        let l = dot(to[0], dir[0]) + dot(to[1], dir[1]) + dot(to[2], dir[2]) + dot(to[3], dir[3]);
        workgroupBarrier();
        if lane == 0u {
            go = u32(l > edge);
        }
        if workgroupUniformLoad(&go) == 0u {
            break;
        }
        let both = dir[r / 4u][r % 4u] * dir[j];
        c -= l * both;
        kept += (1.0 - 1.0 / l) * both;
    }
    matrix[lane] = kept;
    workgroupBarrier();
}
