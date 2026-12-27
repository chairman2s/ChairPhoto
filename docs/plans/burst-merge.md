# Better burst merging in RAW engine 3

Left out of #278 on 2026-12-27; this branch keeps it. Five commits on 7fd06b2, `4c0211f` to
`b9d6457`, all in `crates/rawdev/src/burst/` and `denoise/`. Each commit message says which
fault it mends. `REVISION` is still 9: raise it before merging, since merged pixels change.
Single photos come out byte-identical.

## Why it was left out

On 19 hidden handheld bursts (11 phones, one action camera; 10,737 tiles), against a single frame:

| | 7fd06b2 (#278) | b9d6457 (this) | difference, 95 % interval |
|---|---|---|---|
| Tiles worse | 2.55 % | 2.01 % | -0.54 points [-1.36, +0.07] |
| Tiles better | 51.3 % | 50.3 % | -0.97 points [-7.80, +3.29] |
| Gain, in one frame's noise variance | +0.066 | +0.061 | -0.005 [-0.011, -0.001] |
| Bursts with more worse than better | 1 | 0 | |

Fewer worse tiles is not proven there, a slightly smaller gain is. The goal, under 1 % worse and
no burst that loses, is not met by either.

On development bursts it looked better than that: 2.74 to 1.34 % worse. The real gain was moving
water, whose ripples were taken for noise: 185 to 28 clearly worse tiles of 316 in one burst.

## Where to start

1. **Gain in low light.** On the hidden set better tiles fell from 44 to 37 % there, mostly
   because one crop was no longer merged at all. `4c0211f` to `d5db116` trade gain for safety;
   find which of them costs it, on development bursts.
2. **Merged but evened out:** one burst (`0382_20150912_131056_666`) lost gain with `b9d6457`
   (0.454 to 0.425 dB).
3. **Not built:** a weight per frame by how far the scene has drifted from the reference. The
   merge leans in time in 11 % of the tiles.
4. **When every frame is rejected** the result differs from the single frame by about 0.0001.
   That is enough to count a few tiles as worse.

Cost against 7fd06b2, two threads: four 42 MP frames 74.5 to 87.3 s and 4.21 to 4.56 GB at the
peak; four dark 24 MP frames 63.6 to 66.4 s and 2.78 to 2.97 GB.

## Measuring

`crates/rawdev/examples/burst_hidden.rs` hides frames and compares merge and single frame against
them; `burst_pairs.py` beside it adds the tiles up. Hiding the last frame alone counts a steady
change of the scene as a fault of the merge. `pair` hides the frames before and after the
reference and cancels it, but needs 5 frames. Steam and spray cannot be judged by either.

Frames are read as `.cpm`, which `dump::write_mosaic` writes.

A change needs new hidden bursts, scored once, by someone who did not tune it. All bursts in
`burst-merge-used.txt` have been seen. For HDR+ leave out everything with the same phone and day
(the first 13 characters). RAW bursts from interchangeable-lens cameras are missing most: the 19
hidden ones held none.
