# denoise-xtrans-small

The small X-Trans network, made on 2026-12-27 with

```bash
python train.py all --kind xtrans --size small --hours 3
```

| | |
|---|---|
| Steps | 364,232, 16 crops each, never split |
| Training time | 3.00 h, 29 to 30 ms per step |
| Data stage | about 10 minutes, once |
| GPU memory | 0.1 GB reserved by PyTorch, on an RTX 3080 beside a desktop in use |
| Software | Python 3.13.13, torch 2.16.0+cu132, the other versions as in `requirements.txt` |
| Samples | 1777 pairs and 880 clean crops of RawNIND; 3132 Bayer and 168 X-Trans crops of raw.pixls.us |
| Loss | 1.79 at step 50, 0.66 at 100,000, 0.60 at 300,000 |
| SHA-256 of the `.bin` | `cd99af9d0c1b9dcecdf2bb2f116bb12ae966d85c619c582621cf4e6fc0763fa8` |

## Score

PSNR | PSNR of blotches, in dB. "Without" is the example `denoise` with `PATCHES=1`, run on the same
three development frames and measured the same way as `train.py score`.

| Frame | noisy | without a network | with this one | gain in PSNR |
|---|---|---|---|---|
| Homarus-americanus ISO 400 | 40.13 / 47.21 | 41.54 / 47.21 | 41.54 / 47.21 | +0.00 |
| Homarus-americanus ISO 6400 | 26.00 / 24.81 | 30.12 / 24.81 | 30.16 / 24.81 | +0.04 |
| shells ISO 6400 | 29.39 / 45.67 | 37.21 / 47.23 | 37.36 / 47.57 | +0.15 |
| Mean | 31.84 / 39.23 | 36.29 / 39.75 | 36.36 / 39.86 | +0.06 |

**Not ready to ship on this evidence.** The gain is small, and the README asks for a comparison on
frames far darker than these, where an earlier network gained 0.03 dB here and lost 0.74 dB. That
comparison (the Fujifilm scenes of See-in-the-Dark) has not been made. The network is not in
`BUILT_IN`.

## Fixes to train.py

`all` hung for ever between the data and the first step. The data stage lets OpenCV start its
threads; the loader's processes, forked after that, then waited on a lock in `cv2.setNumThreads(1)`.
Reproduced by filtering an image before `train`; the same case runs through with the fix.

- OpenCV is held to one thread from the start.
- The loader has a time limit of 300 s, so that a stuck one ends the run with an error.

Nothing else had to change for the graphics card. Stop, resume, export and score were tried on it.

## Data

RawNIND by Benoit Brummer and Christophe De Vleeschouwer (UCLouvain),
<https://doi.org/10.14428/DVN/DEQCIM>, CC BY-SA 4.0, and files published under CC0 on
<https://raw.pixls.us>. No photo is contained in the weights file or in this branch.
