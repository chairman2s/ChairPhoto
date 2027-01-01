// A block's sums right where they are left: takes the card's memory for each patch, and next to
// none of the little that a group of threads shares, so that more groups work at once.
fn open_block(lane: u32, to: u32) {
    for (var i = lane; i < FOOT * FOOT; i += 64u) {
        blocks[to + i] = vec2f();
    }
    storageBarrier();
}

fn gain(to: u32, i: u32, sum: vec2f) {
    blocks[to + i] += sum;
}

fn close_patch() {
    storageBarrier();
}

fn close_block(lane: u32, to: u32) {}
