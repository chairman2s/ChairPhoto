# Denoise weights

`denoise_bayer.bin` holds the weights of the small network in
`src/denoise/small.rs`: 1.16 million, as half floats, for channels 48/96/128. The kit in
`crates/rawdev/train/` trains the same design from the same sources (`--size small`). These weights
themselves began at half the widths and were then widened and trained on by a script outside it.

`denoise_xtrans.bin` is the same network for X-Trans sensors, 1.23 million weights, made by the kit
itself on 27 December 2026: `python train.py all --kind xtrans --size small --hours 3`, 364,232 steps.
SHA-256 `cd99af9d0c1b9dcecdf2bb2f116bb12ae966d85c619c582621cf4e6fc0763fa8`.

Both were trained on **RawNIND**, the Raw Natural Image Noise Dataset, by **Benoit Brummer and
Christophe De Vleeschouwer** (UCLouvain), <https://doi.org/10.14428/DVN/DEQCIM>, licensed
[CC BY-SA 4.0](https://creativecommons.org/licenses/by-sa/4.0/); single photos in it are CC0 or
CC BY, as listed in its `permissions.txt`. Changes made: crops of the RAW files were normalised,
aligned in brightness and in part given added noise, and for X-Trans also brought from Bayer to its
pattern; no photo is contained in the weights file or in this repository. CC BY-SA 4.0 names the GNU
GPL version 3 as a compatible licence, and the weights are distributed with ChairPhoto under GPL-3.0-only. (A reading of the licences, not
legal advice.)

Further clean scenes come from **raw.pixls.us** (<https://raw.pixls.us>), only files published there
under CC0: one photo each from 263 cameras with a Bayer sensor, given noise like that of the real
pairs at ISO 25,600 and up. The X-Trans network saw crops of the kit's own choice of cameras, Bayer
and X-Trans.

Which scenes of RawNIND were used and which were left out: `may_train` in `crates/rawdev/train/train.py`.
