// Which patches look like each reference patch: `denoise/patches.rs`, the search of a group.
//
// The loader puts first: P (a patch's side), KEEP (patches of a group), STRIDE (photosites
// between two references), R (the farthest step along an axis), COUNT (how many steps there
// are), WORDS (of 32 steps each).

const NONE = 0xffffffffu;

struct Numbers {
    w: u32,
    h: u32,
    // References across; the first of the list done here, and how many.
    across: u32,
    first: u32,
    count: u32,
}
@group(0) @binding(0) var<uniform> n: Numbers;
@group(0) @binding(1) var<storage, read> guide: array<f32>;
// The steps to the candidates, in the order of the places they lead to.
@group(0) @binding(2) var<storage, read> steps: array<vec2i>;
// WORDS for each reference: a bit for each step whose patch is in the group.
@group(0) @binding(3) var<storage, read_write> members: array<u32>;
// The references asked for, by their numbers, and the same bits in the order of this list.
@group(0) @binding(4) var<storage, read> asked: array<u32>;
@group(0) @binding(5) var<storage, read_write> told: array<u32>;

@compute @workgroup_size(64)
fn search(@builtin(global_invocation_id) id: vec3u) {
    if id.x >= n.count {
        return;
    }
    let me = asked[n.first + id.x];
    let last = vec2i(vec2u(n.w, n.h) - P);
    let at = min(vec2i(vec2u(me % n.across, me / n.across) * STRIDE), last);
    let own = u32(at.y) * n.w + u32(at.x);
    var here: array<f32, P * P>;
    for (var i = 0u; i < P * P; i++) {
        here[i] = guide[own + i / P * n.w + i % P];
    }
    // The distances, as whole numbers that sort the same way.
    var far: array<u32, COUNT>;
    var count = 0u;
    var least = NONE;
    var most = 0u;
    for (var i = 0u; i < COUNT; i++) {
        let to = at + steps[i];
        far[i] = NONE;
        if any(to < vec2i()) || any(to > last) {
            continue;
        }
        let start = u32(to.y) * n.w + u32(to.x);
        var d = 0.0;
        for (var y = 0u; y < P; y++) {
            for (var x = 0u; x < P; x++) {
                let e = guide[start + y * n.w + x] - here[y * P + x];
                d += e * e;
            }
        }
        far[i] = bitcast<u32>(d);
        least = min(least, far[i]);
        most = max(most, far[i]);
        count += 1u;
    }
    // The distance of the last one kept: the largest that fewer than KEEP lie below. Bit by bit
    // from the first in which the distances differ, and no further than it takes to part them.
    var top = NONE - 1u;
    var room = COUNT;
    if count > KEEP {
        room = KEEP;
        let bits = u32(firstLeadingBit(least ^ most) + 1u);
        top = least >> bits << bits;
        for (var bit = bits; bit > 0u && room > 0u; bit--) {
            let higher = top | (1u << (bit - 1u));
            var below = 0u;
            for (var i = 0u; i < COUNT; i++) {
                below += u32(far[i] < higher);
            }
            if below <= KEEP {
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
    for (var i = 0u; i < WORDS; i++) {
        members[me * WORDS + i] = words[i];
        told[(n.first + id.x) * WORDS + i] = words[i];
    }
}
