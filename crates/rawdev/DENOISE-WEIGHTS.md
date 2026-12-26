# Denoise weights

`denoise_bayer.bin` holds the weights of the small network in
`src/denoise/small.rs`, trained for ChairPhoto with the kit in `crates/rawdev/train/` (`--size small`).

They were trained on **RawNIND**, the Raw Natural Image Noise Dataset, by **Benoit Brummer and
Christophe De Vleeschouwer** (UCLouvain), <https://doi.org/10.14428/DVN/DEQCIM>, licensed
[CC BY-SA 4.0](https://creativecommons.org/licenses/by-sa/4.0/); single photos in it are CC0 or
CC BY, as listed in its `permissions.txt`. Changes made: crops of the RAW files were normalised,
aligned in brightness and in part given added noise; no photo is contained in the weights file or
in this repository. CC BY-SA 4.0 names the GNU GPL version 3 as a compatible licence, and
the weights are distributed with ChairPhoto under GPL-3.0-only. (A reading of the licences, not
legal advice.)

Which scenes were used and which were left out: `may_train` in `crates/rawdev/train/train.py`.
