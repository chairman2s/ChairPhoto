// Which patches look like each reference patch: `denoise/patches.rs`, the search of a group.
//
// The loader puts first: P (a patch's side), KEEP (patches of a group), STRIDE (photosites
// between two references), R (the farthest step along an axis), COUNT (how many steps there
// are), WORDS (of 32 steps each).

const SIDE = 7u * STRIDE + 2u * R + P;
const NONE = 0xffffffffu;

struct Numbers {
    w: u32,
    h: u32,
    // References across and down, and the first of the rows done here.
    across: u32,
    down: u32,
    row: u32,
}
@group(0) @binding(0) var<uniform> n: Numbers;
@group(0) @binding(1) var<storage, read> guide: array<f32>;
// The steps to the candidates, in the order of the places they lead to.
@group(0) @binding(2) var<storage, read> steps: array<vec2i>;
// WORDS for each reference: a bit for each step whose patch is in the group.
@group(0) @binding(3) var<storage, read_write> members: array<u32>;

// The photosites 8x8 references look at.
var<workgroup> seen: array<f32, SIDE * SIDE>;

fn place(r: vec2u) -> vec2i {
    return vec2i(min(r * STRIDE, vec2u(n.w, n.h) - P));
}

@compute @workgroup_size(8, 8)
fn search(@builtin(workgroup_id) group: vec3u, @builtin(local_invocation_id) own: vec3u, @builtin(local_invocation_index) lane: u32) {
    let first = vec2u(group.x * 8u, n.row + group.y * 8u);
    let origin = place(first) - i32(R);
    for (var i = lane; i < SIDE * SIDE; i += 64u) {
        let p = origin + vec2i(vec2u(i % SIDE, i / SIDE));
        var v = 0.0;
        if p.x >= 0 && p.y >= 0 && p.x < i32(n.w) && p.y < i32(n.h) {
            v = guide[u32(p.y) * n.w + u32(p.x)];
        }
        seen[i] = v;
    }
    workgroupBarrier();
    let me = first + own.xy;
    if me.x >= n.across || me.y >= n.down {
        return;
    }
    let at = place(me);
    let corner = vec2u(at - origin);
    var here: array<f32, P * P>;
    for (var i = 0u; i < P * P; i++) {
        here[i] = seen[(corner.y + i / P) * SIDE + corner.x + i % P];
    }
    // The distances, as whole numbers that sort the same way.
    var far: array<u32, COUNT>;
    var count = 0u;
    let last = vec2i(vec2u(n.w, n.h) - P);
    for (var i = 0u; i < COUNT; i++) {
        let to = at + steps[i];
        far[i] = NONE;
        if any(to < vec2i()) || any(to > last) {
            continue;
        }
        let start = vec2u(to - origin);
        var d = 0.0;
        for (var k = 0u; k < P * P; k++) {
            let e = seen[(start.y + k / P) * SIDE + start.x + k % P] - here[k];
            d += e * e;
        }
        far[i] = bitcast<u32>(d);
        count += 1u;
    }
    // The distance of the last one kept: the largest that fewer than KEEP lie below.
    var top = NONE - 1u;
    var room = COUNT;
    if count > KEEP {
        top = 0u;
        room = KEEP;
        for (var bit = 31u; bit > 0u; bit--) {
            let higher = top | (1u << (bit - 1u));
            var below = 0u;
            for (var i = 0u; i < COUNT; i++) {
                below += u32(far[i] < higher);
            }
            if below < KEEP {
                top = higher;
                room = KEEP - below;
            }
        }
    }
    // Of those as far as the last one, the first ones.
    var words: array<u32, WORDS>;
    for (var i = 0u; i < WORDS; i++) {
        words[i] = 0u;
    }
    for (var i = 0u; i < COUNT; i++) {
        var take = far[i] < top;
        if far[i] == top && room > 0u {
            take = true;
            room -= 1u;
        }
        if take {
            words[i / 32u] |= 1u << (i % 32u);
        }
    }
    let to = (me.y * n.across + me.x) * WORDS;
    for (var i = 0u; i < WORDS; i++) {
        members[to + i] = words[i];
    }
}
