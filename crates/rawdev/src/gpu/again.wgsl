// `matrix` C, the covariance of an already clean group, becomes C(C+1)^-1 = 1 - (C+1)^-1, by
// Gauss-Jordan; C+1 is positive with a unit floor, so no pivoting. Each thread keeps its fours
// to itself and hands on only what the next step reads of them, the row and the column of the
// next number on the diagonal, where nobody still reads: one wait for each step.

const EACH = (N * Q + 63u) / 64u;
var<workgroup> pivot: array<vec4f, 2u * Q>;
var<workgroup> column: array<f32, 2u * N>;

fn filtering(lane: u32, k: f32) {
    var own: array<vec4f, EACH>;
    for (var m = 0u; m < EACH; m++) {
        let e = lane + 64u * m;
        if e >= N * Q {
            break;
        }
        let r = e / Q;
        let j = e % Q;
        var v = matrix[e];
        if j == r / 4u {
            v[r % 4u] += 1.0;
        }
        own[m] = v;
        if r == 0u {
            pivot[j] = v;
        }
        if j == 0u {
            column[r] = v.x;
        }
    }
    workgroupBarrier();
    for (var i = 0u; i < N; i++) {
        let now = i % 2u;
        let by = 1.0 / max(pivot[now * Q + i / 4u][i % 4u], 1e-6);
        for (var m = 0u; m < EACH; m++) {
            let e = lane + 64u * m;
            if e >= N * Q {
                break;
            }
            let r = e / Q;
            let j = e % Q;
            var p = pivot[now * Q + j];
            var v = own[m];
            if j == i / 4u {
                p[i % 4u] = 1.0;
                v[i % 4u] = 0.0;
            }
            p *= by;
            if r == i {
                v = p;
            } else {
                v -= column[now * N + r] * p;
            }
            own[m] = v;
            if r == i + 1u {
                pivot[(1u - now) * Q + j] = v;
            }
            if j == (i + 1u) / 4u {
                column[(1u - now) * N + r] = v[(i + 1u) % 4u];
            }
        }
        workgroupBarrier();
    }
    for (var m = 0u; m < EACH; m++) {
        let e = lane + 64u * m;
        if e >= N * Q {
            break;
        }
        let r = e / Q;
        var v = -own[m];
        if e % Q == r / 4u {
            v[r % 4u] += 1.0;
        }
        matrix[e] = v;
    }
    workgroupBarrier();
}
