# Training the denoiser

`train.py` trains the networks behind `chairphoto_rawdev::denoise` on one NVIDIA card with
10 GB, writes the weight files the engine reads, and scores them by running the engine itself.
It reads **no photo of yours**: its only inputs are two public collections that it downloads.

```bash
python -m venv venv && . venv/bin/activate
pip install -r requirements.txt        # see the note on CUDA in that file
python train.py all --hours 8          # over night; the same line resumes after a stop
```

One network alone, for example the one for X-Trans that the engine runs on a processor:

```bash
python train.py all --kind xtrans --size small --hours 3
```

Ctrl-C saves and stops. Checkpoints are written every 1000 steps. `--vram 9.5` is the most GPU
memory it takes, in GB; if a step does not fit, it splits the step. It needs Rust (`cargo`), because
noise is measured and the result is scored by the crate's own examples, and about 7 GB of disk in
`work/` (`--work DIR`). Steps can be run alone: `data`, `train --kind bayer|xtrans --size
small|large --hours N`, `score`.

What comes out, in `work/`, per sensor type (`bayer`, `xtrans`) and size:

| File | For |
|---|---|
| `denoise-KIND-small.bin` | the built-in network, on a processor (2.3 and 2.5 MB) |
| `denoise-KIND-large.bin`, `.onnx` | the optional one, for a GPU (10 and 12 MB) |
| `denoise-*.score.json` | the development score: PSNR, and PSNR of blotches, noisy → denoised |

## How long

After 50 and 200 steps the script prints its own measured step time and the hours that makes; trust
that over this table. One run on an RTX 3080 is known, the small X-Trans network: 29 to 30 ms per
step, 364,232 steps in 3 hours, 0.1 GB of GPU memory. The table was made before it. Measured on a
processor: the arithmetic of one step and the loader. Assumed:
an RTX 3080 does 1 to 3 T multiply-adds per second in training (a tenth to a fifth of its peak).

| | arithmetic per step (16 crops of 240²) | estimate per step |
|---|---|---|
| large, Bayer / X-Trans | 107 / 78 G multiply-adds | 0.04–0.11 s |
| small, Bayer / X-Trans | not measured at today's widths | the loader decides: 0.02 / 0.04 s per crop and core, so 0.06 / 0.1 s with six |

100 000 steps of a small network are then about 3 hours, and no less of a large one: the loader makes
the same samples for both. A night of 8 hours gives each of the four networks 50 000 or more. The
download (27 GB of scenes, 9 GB of single photos, deleted one by one) comes on top and depends on the
servers; for X-Trans alone it is 16 GB.

## Data and licences

[RawNIND](https://doi.org/10.14428/DVN/DEQCIM) by Benoit Brummer and Christophe De Vleeschouwer:
real noisy/clean RAW pairs, CC BY-SA 4.0 (single photos CC0 or CC BY, listed in its
`permissions.txt`). Files are checked against the server's checksums. Weights trained on it should
name the data set and its authors; the engine is GPL-3.0-only, to which CC BY-SA 4.0 may be converted.

[raw.pixls.us](https://raw.pixls.us): one RAW file each of up to 420 cameras, only files published there
under CC0, checked against its checksums. Those the engine calls clean give more kinds of scenes. They
get noise like that of the real pairs at ISO 25,600 and up (`dark_photo`). For X-Trans, Bayer photos
are brought to its pattern at a third of the size, since few X-Trans cameras exist.

Not used, by rule in `may_train`: scenes its authors reserve for tests; every scene whose name
hashes to an odd number (kept for the engine's final score); photos of the cameras that score uses (`BODIES`, read from
each file); all scenes scored during development.
The development score uses nine frames of six of those last scenes, so it can be compared with the
numbers in the commit messages, but it is not a final verdict: choices were made by looking at it.

**Values below black are kept**, here and in the engine. In a dark photo up to half of all
photosites read below the black level by chance; cutting them at zero makes the shadows brighter and
tinted, and a network trained or run on cut values cannot take that back. Crops are stored down to
5 % of full scale below black. The same goes for comparing with other networks: feed them what their
own program feeds them.

Half of the samples are real pairs, mostly dark ones; the rest are clean crops with noise added. No
synthetic noise enters a score.

**Before a new X-Trans network ships**, compare it with the engine without one (`PATCHES=1` for the example
`denoise`) on frames far darker than the two scored here: an earlier one gained 0.03 dB on these and lost
0.74 dB on three Fujifilm scenes of
[See-in-the-Dark](https://github.com/cchen156/Learning-to-See-in-the-Dark). The one that ships gains 0.1 dB there. To build a network in, add
its file to `BUILT_IN` in `src/denoise/small.rs`.
