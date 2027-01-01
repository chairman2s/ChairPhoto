        // Is every variance below `edge`? Then `edge - c` is positive and has a Cholesky factor.
        // The turn would find that out as well, with fewer waits and more to count.
        var a = -c;
        if j == r / 4u {
            a[r % 4u] += edge;
        }
        var positive = true;
        for (var i = 0u; i < N; i++) {
            if r == i {
                power[j] = a;
            }
            if j == i / 4u {
                along[r] = a[i % 4u];
            }
            workgroupBarrier();
            let own = along[i];
            positive = positive && own > 0.0;
            if r > i {
                a -= along[r] / own * power[j];
            }
            workgroupBarrier();
        }
        if lane == 0u {
            go = u32(!positive);
        }
        if workgroupUniformLoad(&go) == 0u {
            break;
        }
