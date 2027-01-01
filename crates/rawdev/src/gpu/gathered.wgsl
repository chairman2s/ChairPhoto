// A block's sums in the memory a group of threads shares, and left behind once at the end.
var<workgroup> total: array<vec2f, FOOT * FOOT>;

fn open_block(lane: u32, to: u32) {
    for (var i = lane; i < FOOT * FOOT; i += 64u) {
        total[i] = vec2f();
    }
}

fn gain(to: u32, i: u32, sum: vec2f) {
    total[i] += sum;
}

fn close_patch() {}

fn close_block(lane: u32, to: u32) {
    for (var i = lane; i < FOOT * FOOT; i += 64u) {
        blocks[to + i] = total[i];
    }
}
