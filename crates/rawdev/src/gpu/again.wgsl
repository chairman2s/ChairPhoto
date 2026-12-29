// `matrix` C, the covariance of an already clean group, becomes C(C+1)^-1 = 1 - (C+1)^-1, by
// Gauss-Jordan in place; C+1 is positive with a unit floor, so no pivoting.
fn filtering(lane: u32, k: f32) {
    if lane < N {
        matrix[lane * Q + lane / 4u][lane % 4u] += 1.0;
    }
    workgroupBarrier();
    for (var i = 0u; i < N; i++) {
        let by = 1.0 / max(matrix[i * Q + i / 4u][i % 4u], 1e-6);
        if lane < N {
            column[lane] = matrix[lane * Q + i / 4u][i % 4u];
        }
        if lane < Q {
            var v = matrix[i * Q + lane];
            if lane == i / 4u {
                v[i % 4u] = 1.0;
            }
            pivot[lane] = v * by;
        }
        workgroupBarrier();
        for (var e = lane; e < N * Q; e += 64u) {
            let r = e / Q;
            let j = e % Q;
            if r == i {
                matrix[e] = pivot[j];
                continue;
            }
            var v = matrix[e];
            if j == i / 4u {
                v[i % 4u] = 0.0;
            }
            matrix[e] = v - column[r] * pivot[j];
        }
        workgroupBarrier();
    }
    for (var e = lane; e < N * Q; e += 64u) {
        var v = -matrix[e];
        let r = e / Q;
        if e % Q == r / 4u {
            v[r % 4u] += 1.0;
        }
        matrix[e] = v;
    }
    workgroupBarrier();
}
