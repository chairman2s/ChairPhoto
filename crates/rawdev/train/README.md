# Training the denoiser

`train.py` trains the networks behind `chairphoto_rawdev::denoise` on one NVIDIA card with
10 GB, writes the weight files the engine reads, and scores them by running the engine itself.
It reads **no photo of yours**: its only input is a public data set that it downloads.

```bash
python -m venv venv && . venv/bin/activate
pip install -r requirements.txt        # see the note on CUDA in that file
python train.py all --hours 8          # over night; the same line resumes after a stop
```

Ctrl-C saves and stops. Checkpoints are written every 1000 steps. `--vram 9.5` is the most GPU
memory it takes, in GB; if a step does not fit, it splits the step. It needs Rust (`cargo`), because
noise is measured and the result is scored by the crate's own examples, and about 6 GB of disk in
`work/` (`--work DIR`). Steps can be run alone: `data`, `train --kind bayer|xtrans --size
small|large --hours N`, `score`.

What comes out, in `work/`, per sensor type (`bayer`, `xtrans`) and size:

| File | For |
|---|---|
| `denoise-KIND-small.bin` | the built-in network, on a processor (0.6 and 1.3 MB) |
| `denoise-KIND-large.bin`, `.onnx` | the optional one, for a GPU (10 and 12 MB) |
| `denoise-*.score.json` | the development score: PSNR, and PSNR of blotches, noisy → denoised |

## How long

After 50 and 200 steps the script prints its own measured step time and the hours that makes; trust
that over this table. **Nothing
here was run on a GPU.** Measured on a processor: the arithmetic of one step and the loader. Assumed:
an RTX 3080 does 1 to 3 T multiply-adds per second in training (a tenth to a fifth of its peak).

| | arithmetic per step (16 crops of 240²) | estimate per step |
|---|---|---|
| large, Bayer / X-Trans | 107 / 78 G multiply-adds | 0.04–0.11 s |
| small, Bayer / X-Trans | 11 / 12 G | the loader decides, 0.03–0.06 s |

100 000 steps of a large network are then 1–3 hours. A night of 8 hours covers all four networks
with room; the download (27 GB, deleted scene by scene) comes on top and depends on the server.

## Data and licences

[RawNIND](https://doi.org/10.14428/DVN/DEQCIM) by Benoit Brummer and Christophe De Vleeschouwer:
real noisy/clean RAW pairs, CC BY-SA 4.0 (single photos CC0 or CC BY, listed in its
`permissions.txt`). Files are checked against the server's checksums. Weights trained on it should
name the data set and its authors; the engine is GPL-3.0-only, to which CC BY-SA 4.0 may be converted.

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

Two thirds of the samples are real pairs; the rest are clean crops with noise added at strengths no
pair covers. No synthetic noise enters a score.
