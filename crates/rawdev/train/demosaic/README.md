# How the demosaic nets are made

`src/demosaic_bayer.bin` and `src/demosaic_xtrans.bin` come out of this folder and nothing else.

- **Pictures:** `PICTURES.md`, all CC0 from raw.pixls.us. Each RAW is interpolated by LibRaw and
  shrunk 3 or 4 times, so every pixel of the result has all three colours measured. That is the
  truth: it is sampled down to a mosaic, and the net has to give it back.
- **Split:** `split.json`, by camera. `train` is learnt from, `tune` picks between nets, `report`
  is only scored. Files showing a report or tune scene again are in none of the three.
- **Noise** added in training only teaches the net to stay calm on noisy input. Part of the
  training goes further: `dnmake.py` puts camera-like noise on the pictures and sends them
  through the engine's own denoiser, because that is what the demosaic receives from a high-ISO
  photo. Remake those files when the denoiser changes much.

Python 3 with numpy, torch (CPU is enough), opencv and rawpy; a work folder of about 3 GB.

```sh
export DEMOSAIC_WORK=/path/to/work; mkdir -p $DEMOSAIC_WORK/truth $DEMOSAIC_WORK/tmp
curl -s 'https://raw.pixls.us/json/getrepository.php?set=all' > $DEMOSAIC_WORK/repo.json
python pick.py          # low-ISO candidates -> cands.json
python fetch.py 0 1     # one RAW at a time: download, shrink, delete
python prep.py          # split and training patches
DENOISE_BIN=.../release/examples/denoise python dnmake.py train bay 6   # and: train xt 4
python train.py NAME --cfa bay|xt --dn .4 ...   # checkpoint every 2000 steps
python score.py tune NAME ahd aahd      # dB: linear, sRGB, colour only
python export.py NAME   # writes the .bin into src/
```

`score.py` also takes LibRaw's methods by name (`ahd aahd dcb dht ppg markesteijn`): they get the
same mosaic as a white-balanced 16-bit DNG. The librtprocess methods (`amaze rcd lmmse igv xt3`)
need a small shared library, `librtp.so`, built from that project (GPL-3) beside the script;
nothing of it is used by the engine.
