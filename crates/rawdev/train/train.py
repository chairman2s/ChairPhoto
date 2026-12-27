#!/usr/bin/env python3
"""Train the RAW engine's denoising network on a GPU, from public photos only. See README.md.

  python train.py data                          download, crop and calibrate (about 36 GB fetched, 7 GB kept)
  python train.py train --kind bayer  --hours 4 train; run the same line again to resume
  python train.py score --kind bayer            export the weights and score them in the engine
  python train.py all --hours 10                everything, one after the other
  python train.py all --kind xtrans --size small --hours 3     one network only

No photo of yours is read: the only inputs are the files `data` downloads.
"""
import argparse, hashlib, html, json, math, os, re, signal, struct, subprocess, sys, time, urllib.parse, urllib.request
from pathlib import Path

import cv2
import numpy as np

# Before OpenCV starts threads of its own: `all` crops photos first, and the loader's processes, forked
# after that, would wait for ever on a lock of those threads.
cv2.setNumThreads(1)

HERE = Path(__file__).resolve().parent
REPO = HERE.parents[2]
SERVER = "https://dataverse.uclouvain.be/api"
DATASET = "doi:10.14428/DVN/DEQCIM"  # RawNIND, CC BY-SA 4.0
FLAGS_FILE = 30027  # dataset.yaml: which scenes its authors reserve for tests

CC0_LIST = "https://raw.pixls.us/json/getrepository.php?set=all"  # one RAW file or more of nearly every camera

BAYER = np.array([[0, 1], [1, 2]])
XTRANS = np.array([[1, 1, 0, 1, 1, 2], [1, 1, 2, 1, 1, 0], [2, 0, 1, 0, 2, 1],
                   [1, 1, 2, 1, 1, 0], [1, 1, 0, 1, 1, 2], [0, 2, 1, 2, 0, 1]])
KINDS = {"bayer": ("Bayer", BAYER, 4, 3), "xtrans": ("X-Trans", XTRANS, 6, 4)}  # name, pattern, cell, file kind

# Channels per level; residual blocks down 1, down 2, bottom, up 2, up 1. "small" is what the
# app runs on a processor, "large" wants a GPU there too.
SIZES = {
    "small": {"bayer": ((48, 96, 128), (1, 1, 2, 1, 1)), "xtrans": ((56, 96, 128), (1, 1, 2, 1, 1))},
    "large": {"bayer": ((48, 96, 192), (2, 2, 6, 2, 2)), "xtrans": ((72, 128, 192), (2, 2, 6, 2, 2))},
}
SIDE, BATCH, CROP = 240, 16, 384

# ---------------------------------------------------------------- which photos

# Scored here, never trained on: noisy frame and clean frame by the start of their SHA-1.
DEV = {
    "2pilesofplates_ISO12800": ("bayer", "7c5f212c12", "854554a34b"),
    "2pilesofplates_ISO65535": ("bayer", "b5c1ca049c", "854554a34b"),
    "7D-4_ISO3200": ("bayer", "b70bafbaf8", "5f31b10c65"),
    "7D-4_ISO12800": ("bayer", "9ae8835ec3", "5f31b10c65"),
    "Iain01_ISO1600": ("bayer", "e6747c7560", "4dd7a49d60"),
    "MuseeL-feathers-A7C_ISO65535": ("bayer", "19036bc195", "3be3753a40"),
    "Homarus-americanus_ISO400": ("xtrans", "9cb9f828ff", "e7d64765b1"),
    "Homarus-americanus_ISO6400": ("xtrans", "1fcdc5b4b9", "e7d64765b1"),
    "shells_ISO6400": ("xtrans", "67f04e80ff", "4dbb0d2b25"),
}
# Scenes some development score has looked at.
SEEN = {"2pilesofplates", "7D-1", "7D-4", "Bark", "couch", "Iain01", "MuseeL-feathers-A7C", "Homarus-americanus", "shells"}
# Scenes and cameras the engine's final score is taken on, or whose photos it has: by name, so that
# weights from this kit can be scored. A camera is known by what its files say (`allowed_body`).
RESERVED = {"ursulines-red", "stefantiek", "ursulines-building", "MuseeL-Bobo", "CourtineDeVillersDebris",
            "MuseeL-Bobo-C500D", "Pen-pile"}


BODIES = ("DMC-GH1", "DMC-GH2", "DMC-G1", "EOS 550D", "EOS REBEL T2i", "EOS Kiss X4", "EOS 10D", "EOS M50",
          "EOS Kiss M", "EOS M100", "EOS M6", "ILCE-7CM2", "ILCE-7CR")


# The same by the names raw.pixls.us gives them, with the cameras development looks at.
KEPT_BACK = re.compile(
    r"\b(GH1|GH2|G1|500D|550D|D60|10D|M50|M100|M6|Rebel T1i|Rebel T2i|Kiss X3|Kiss X4|5D Mark II|5D Mark III|6D|7D|R5|R6|D40"
    r"|Z ?6|Z ?8|X-T1|X-T5|E-M1 ?Mark ?II|E-M5|E-M5 ?Mark ?III|PEN-F|A7C|A7C ?II|A7CR|A7 ?IV|A7R ?III|ILCE-7C\w*|ILCE-7M4"
    r"|ILCE-7RM3A?)\b", re.I)


def allowed_body(path):
    """The model stands as plain text near the start of every RAW file."""
    with open(path, "rb") as f:
        head = f.read(1 << 16)
    return not any(re.search(re.escape(b.encode()) + rb"(?![0-9A-Za-z])", head) for b in BODIES)


def may_train(scene, flags):
    """Half of all scenes, by a hash of the name, are kept back for the engine's final score."""
    even = int(hashlib.sha1(scene.encode()).hexdigest()[:2], 16) % 2 == 0
    return even and scene not in flags and scene not in RESERVED | SEEN and not re.search(r"TEST|C500D|^D60-|LucieB|Pen-pile", scene)


def fetch(url, to, md5=None, sha256=None):
    for wait in (2, 5, 15, 60, 120, None):
        try:
            h = hashlib.sha256() if sha256 else hashlib.md5()
            with urllib.request.urlopen(url, timeout=120) as r, open(str(to) + ".part", "wb") as f:
                while b := r.read(1 << 20):
                    h.update(b)
                    f.write(b)
            if (md5 or sha256) and h.hexdigest() != (sha256 or md5):
                raise OSError("wrong checksum")
            os.replace(str(to) + ".part", to)
            return to
        except OSError as e:
            if wait is None:
                raise
            print(f"  {e}; again in {wait} s", flush=True)
            time.sleep(wait)


def index(work):
    """{sensor/scene: [file]} of the whole dataset, and the scenes its authors set aside."""
    p, q = work / "index.json", work / "dataset.yaml"
    if not p.exists():
        fetch(f"{SERVER}/datasets/:persistentId/?persistentId={DATASET}", p)
    if not q.exists():
        fetch(f"{SERVER}/access/datafile/{FLAGS_FILE}", q)
    d = json.loads(p.read_text())["data"]
    scenes = {}
    for f in d.get("latestVersion", d)["files"]:
        m = re.match(r"(Bayer|X-Trans)_(.+?)_(GT_)?ISO(.+?)_sha1=([0-9a-f]{40})\.(\w+)$", f["label"])
        if m:
            file = dict(clean=bool(m[3]), iso=int(re.sub(r"\D", "", m[4]) or 0), sha1=m[5], ext=m[6].lower(),
                        id=f["dataFile"]["id"], md5=f["dataFile"].get("md5"), size=f["dataFile"]["filesize"])
            scenes.setdefault((m[1], m[2]), []).append(file)
    flags, now = set(), None
    for line in q.read_text().splitlines():
        if m := re.match(r"^  (\S[^:]*):\s*$", line):
            now = m[1].strip("\"'")
        elif re.match(r"^\s+(unknown_sensor|test_reserve): true", line):
            flags.add(now)
    return scenes, flags


def chosen(files):
    """The clean frame and up to five noisy ones, spread over the ISOs, the highest always in."""
    clean = [f for f in files if f["clean"]][:1]
    by_iso = {}
    for f in sorted((f for f in files if not f["clean"]), key=lambda f: f["iso"]):
        by_iso.setdefault(f["iso"], f)
    noisy = list(by_iso.values())
    if len(noisy) > 5:
        noisy = [noisy[round(i * (len(noisy) - 1) / 4)] for i in range(5)]
    return clean, noisy


# ---------------------------------------------------------------- frames

def read_raw(path):
    """Mosaic (black 0, white 1), filter pattern from its top left, white balance."""
    import rawpy
    with rawpy.imread(str(path)) as r:
        d, col = r.raw_image_visible.astype(np.float32), r.raw_colors_visible
        n = r.raw_pattern.shape[0]
        cfa = col[:n, :n].astype(int)
        cfa[cfa == 3] = 1
        black = np.asarray(r.black_level_per_channel, np.float32)[col]
        wb = np.array(r.camera_whitebalance, float)
        if not (wb[:3] > 0).all():
            wb = np.array(r.daylight_whitebalance, float)
        return (d - black) / (float(r.white_level) - black), cfa, (wb[:3] / wb[1]).astype(np.float32)


def write_cpm(path, d, cfa, wb):
    with open(path, "wb") as f:
        f.write(b"CPM1" + struct.pack("<3I", d.shape[1], d.shape[0], len(cfa)))
        f.write(cfa.astype("<u4").tobytes() + np.asarray(wb, "<f4").tobytes() + np.eye(3, dtype="<f4").tobytes())
        f.write(struct.pack("<fI", 0.0, 0) + d.astype("<f4").tobytes())


def read_cpm(path):
    b = Path(path).read_bytes()
    w, h, n = struct.unpack_from("<3I", b, 4)
    at = 16 + 4 * n * n + 12 + 36
    at += 8 + struct.unpack_from("<I", b, at + 4)[0]
    return np.frombuffer(b, "<f4", w * h, at).reshape(h, w)


def tiled(p, h, w):
    return np.tile(p, (h // len(p) + 1, w // len(p) + 1))[:h, :w]


ENGINE = None


def engine(name):
    """The engine's own example programs: training sees noise exactly as the app measures it."""
    global ENGINE
    if ENGINE is None:
        subprocess.run(["cargo", "build", "--release", "-p", "chairphoto-rawdev", "--example", "noise", "--example", "denoise"],
                       cwd=REPO, check=True)
        ENGINE = Path(os.environ.get("CARGO_TARGET_DIR", REPO / "target")) / "release/examples"
    return str(ENGINE / name)


def measure(work, crops, pattern):
    """The engine's noise model for a stack of crops of one frame."""
    k = len(crops) // 4 * 4
    sheet = crops[:k].reshape(k // 4, 4, CROP, CROP).transpose(0, 2, 1, 3).reshape(k // 4 * CROP, 4 * CROP)
    p = work / "sheet.cpm"
    write_cpm(p, sheet, pattern, np.ones(3))
    out = subprocess.run([engine("noise"), str(p)], capture_output=True, text=True, check=True).stdout
    many = lambda key: [float(v) for v in re.search(key + r": \[(.*?)\]", out)[1].split(",")]
    one = lambda key: float(re.search(key + r": ([\d.e+-]+)", out)[1])
    return dict(gain=many("gain"), read=many("read"), prnu=one("prnu"), smoothed=one("smoothed"))


def same_brightness(noisy, clean, pattern):
    """The clean crop brought to the noisy one's brightness and colour, which drift with lamp
    and shutter, over areas far wider than any noise; and whether the two show the same thing."""
    cc, out = tiled(pattern, *clean.shape), np.zeros_like(clean)
    for c in range(3):
        q = (cc == c).astype(np.float32)
        mean = lambda v: cv2.blur(cv2.blur(v * q, (84, 84)), (84, 84)) / cv2.blur(cv2.blur(q, (84, 84)), (84, 84))
        out += clean * np.clip(mean(noisy) / np.maximum(mean(clean), 1e-5), 0.02, 50) * q
    return out


def fits(noisy, clean, m, pattern):
    """Is their difference only noise? Moved scenes and shaken cameras are left out."""
    cc = tiled(pattern, *clean.shape)
    v = np.array(m["read"])[cc] + np.array(m["gain"])[cc] * np.maximum(clean, 0) + m["prnu"] * clean ** 2
    z, green = (noisy - clean) / np.sqrt(v * (1 + m["smoothed"])), (cc == 1).astype(np.float32)
    inner = np.s_[8:-8, 8:-8]
    slow = (cv2.GaussianBlur(z * green, (0, 0), 3) / cv2.GaussianBlur(green, (0, 0), 3))[inner].std()
    slope = [((np.roll(clean, -6, a) - np.roll(clean, 6, a)) / np.sqrt(v))[inner].ravel() for a in (0, 1)]
    moved = max(abs(np.corrcoef(z[inner].ravel(), s)[0, 1]) for s in slope)
    return moved < 0.08 and slow < 0.35 and z[inner].std() < 1.35


def pack(a):
    return np.clip(np.round((a + 0.05) * 60000), 0, 65535).astype(np.uint16)


def unpack(a):
    return a.astype(np.float32) / 60000 - 0.05


def get(work, f):
    p = work / "raw" / f"{f['id']}.{f['ext']}"
    p.parent.mkdir(exist_ok=True)
    return p if p.exists() else fetch(f"{SERVER}/access/datafile/{f['id']}", p, f["md5"])


def crop_scene(work, kind, scene, files):
    """Up to 16 crops of a scene as pairs; its RAW files are deleted again."""
    out = work / "crops" / f"{kind}_{scene}.npz"
    if out.exists():
        return
    _, pattern, *_ = KINDS[kind]
    n = len(pattern)
    clean, noisy = chosen(files)
    frames, isos = [], []
    for f in clean + noisy:
        p = get(work, f)
        if not allowed_body(p):
            print(f"  left out, camera kept for the final score: {scene}")
            p.unlink()
            break
        try:
            d, cfa, _ = read_raw(p)
        except Exception as e:
            print(f"  unreadable: {scene} ISO {f['iso']} ({e})")
            d = None
        p.unlink()
        if d is None:
            if f["clean"]:
                break
            continue
        at = [(y, x) for y in range(n) for x in range(n)
              if len(cfa) == n and (np.roll(cfa, (-y, -x), (0, 1)) == pattern).all()]
        if not at:
            print(f"  another filter pattern: {scene}")
            break
        frames.append(d[at[0][0]:, at[0][1]:])
        isos.append(f["iso"])
    pairs, cleans, models = [], [], []
    if len(frames) > 1 and all(f.shape == frames[0].shape for f in frames):
        rng = np.random.default_rng(int(hashlib.sha1(scene.encode()).hexdigest()[:8], 16))
        h, w = frames[0].shape
        spots = []
        for _ in range(400):
            y, x = (int(rng.integers(0, (s - CROP) // 6)) * 6 for s in (h, w))
            g = frames[0][y:y + CROP, x:x + CROP]
            if (g > 0.95).mean() <= 0.02:
                spots.append((float(g.std() / (g.mean() + 1e-3)), y, x))
            if len(spots) == 32:
                break
        # Mostly the busier of two random places: flat walls teach little.
        spots = [max(a, b) if rng.random() < 0.7 else a for a, b in zip(spots[::2], spots[1::2])]
        if len(spots) >= 4:
            cut = lambda f: np.stack([f[y:y + CROP, x:x + CROP] for _, y, x in spots])
            g = cut(frames[0])
            own = measure(work, g, pattern)
            cleans = [(pack(a), own) for a in g]
            for f in frames[1:]:
                a = cut(f)
                m = measure(work, a, pattern)
                for x, y in zip(a, g):
                    t = same_brightness(x, y, pattern)
                    if m["gain"][1] + m["read"][1] > 0 and fits(x, t, m, pattern):
                        pairs.append((pack(x), pack(t), m))
    empty = np.zeros((0, CROP, CROP), np.uint16)
    np.savez(str(out) + ".tmp.npz", noisy=np.stack([p[0] for p in pairs]) if pairs else empty,
             clean=np.stack([p[1] for p in pairs]) if pairs else empty,
             alone=np.stack([c[0] for c in cleans]) if cleans else empty,
             models=json.dumps([[p[2] for p in pairs], [c[1] for c in cleans]]))
    os.replace(str(out) + ".tmp.npz", out)
    print(f"{kind} {scene}: ISO {isos}, {len(pairs)} pairs", flush=True)


def more_cameras(work):
    """One RAW file per camera from raw.pixls.us, those published under CC0 only: (name, address, SHA-256)."""
    p = work / "cameras.json"
    if not p.exists():
        fetch(CC0_LIST, p)
    models = {}
    for row in json.loads(p.read_text())["data"]:
        text = " ".join(map(str, row))
        url = re.search(r"href='(https://raw\.pixls\.us/getfile\.php/[^']*?)'>", text)
        size, sha = re.search(r"\(([\d.]+)MB\)", text), re.search(r"Checksum'>([0-9a-f]{64})", text)
        if (url and size and sha and "publicdomain/zero" in text and 4 < float(size[1]) < 70
                and not KEPT_BACK.search(f"{row[1]} {url[1]}")
                and not re.search("sraw|mraw|pixel ?shift|high ?res|phone|dng", text, re.I)):
            models.setdefault((row[0], row[1]), []).append((float(size[1]), url[1], sha[1]))
    for key in sorted(models, key=lambda k: hashlib.sha1(repr(k).encode()).hexdigest()):
        _, url, sha = min(models[key], key=lambda q: abs(q[0] - 22))
        yield re.sub(r"\W+", "_", "_".join(key)), urllib.parse.quote(html.unescape(url), safe=":/%"), sha


def crop_camera(work, name, url, sha):
    """Up to 12 crops of one photo, if the engine calls it clean and calm; the RAW file is deleted again."""
    out, p = work / "more" / f"{name}.npz", work / "raw" / "camera.raw"
    if out.exists():
        return "there"
    why, crops, kind, m, d = "", np.zeros((0, CROP, CROP), np.uint16), "", None, None
    try:
        fetch(url, p, sha256=sha)
    except OSError as e:
        return f"not fetched ({e})"  # tried again next time
    try:
        if allowed_body(p):
            d, cfa, _ = read_raw(p)
    except Exception as e:
        why = f"unreadable ({e})"
    p.unlink()
    for k, (_, pattern, *_) in KINDS.items():
        n = len(pattern)
        if d is not None and d.ndim == 2 and len(cfa) == n and cfa.max() < 3:
            for y, x in ((y, x) for y in range(n) for x in range(n)):
                if not kind and (np.roll(cfa, (-y, -x), (0, 1)) == pattern).all():
                    kind, d = k, d[y:, x:]
    if kind and min(d.shape) > CROP + 6:
        rng, spots = np.random.default_rng(int(sha[:8], 16)), []
        for _ in range(300):
            y, x = (int(rng.integers(0, (s - CROP) // 6)) * 6 for s in d.shape)
            g = d[y:y + CROP, x:x + CROP]
            if (g > 0.95).mean() <= 0.02 and g.mean() >= 0.004:
                spots.append((float(g.std() / (g.mean() + 1e-3)), y, x))
            if len(spots) == 24:
                break
        spots = [max(a, b) if rng.random() < 0.7 else a for a, b in zip(spots[::2], spots[1::2])]
        if len(spots) >= 4:
            cut = np.stack([d[y:y + CROP, x:x + CROP] for _, y, x in spots])
            m = measure(work, cut, KINDS[kind][1])
            if 1e-7 < m["gain"][1] < 1.5e-4 and m["read"][1] <= 1e-5:
                crops = pack(cut)
    why = why or ("" if len(crops) else "not a clean photo of a known pattern")
    np.savez(str(out) + ".tmp.npz", crops=crops, kind=kind, model=json.dumps(m))
    os.replace(str(out) + ".tmp.npz", out)
    return why or f"{kind}, {len(crops)} crops"


def crop_dev(work, name, clean, noisy):
    """The scored crop: the busiest 1536x1024 window, the clean frame moved and levelled onto the noisy one."""
    out = work / "dev" / name
    if out.with_suffix(".npy").exists():
        return
    g, cfa, wb = read_raw(get(work, clean))
    d, _, own_wb = read_raw(get(work, noisy))
    w, h, k = 1536, 1024, len(cfa)
    best = None
    for y in range(300, g.shape[0] - h - 300, h // 2):
        for x in range(300, g.shape[1] - w - 300, w // 2):
            y0, x0 = y // 6 * 6, x // 6 * 6
            a = g[y0:y0 + h, x0:x0 + w]
            if (a > 0.9).mean() > 0.01:
                continue
            s = np.sqrt(np.maximum(cv2.blur(a, (k, k)), 0))
            busy = (s - cv2.GaussianBlur(s, (0, 0), 6)).std() / s.mean() ** 0.5
            if best is None or busy > best[0]:
                best = (busy, y0, x0)
    _, y0, x0 = best

    def grey(q):
        q = cv2.blur(q * wb[tiled(cfa, *q.shape)], (k, k))
        q = cv2.GaussianBlur(np.sqrt(np.maximum(q, 0)), (0, 0), 2.5)[y0:y0 + h, x0:x0 + w]
        return np.float64(q - cv2.GaussianBlur(q, (0, 0), 25))

    (sx, sy), _ = cv2.phaseCorrelate(grey(g), grey(d), cv2.createHanningWindow((w, h), cv2.CV_64F))
    if k == 2:
        ix, iy = round(sx / 2) * 2, round(sy / 2) * 2
    else:
        steps = [(i, j) for i in range(-12, 13, 3) for j in range(-12, 13, 3) if (i // 3 + j // 3) % 2 == 0]
        ix, iy = min(steps, key=lambda q: (q[0] - sx) ** 2 + (q[1] - sy) ** 2)
    a, b = d[y0 + iy:y0 + iy + h, x0 + ix:x0 + ix + w], g[y0:y0 + h, x0:x0 + w].copy()
    cc = tiled(cfa, h, w)
    for c in range(3):
        q = cc == c
        f = q.astype(np.float32)
        near = lambda v: cv2.GaussianBlur(np.where(q, v, 0), (0, 0), 8) / np.maximum(cv2.GaussianBlur(f, (0, 0), 8), 1e-6)
        p, r = near(b), near(a)
        ok = (p < 0.8) & (r < 0.8)
        b[q] *= float((p[ok] * r[ok]).sum() / (p[ok] ** 2).sum())
        wide = lambda v: cv2.blur(cv2.blur(v * f, (96, 96)), (96, 96)) / cv2.blur(cv2.blur(f, (96, 96)), (96, 96))
        b[q] += (wide(a) - wide(b))[q]
    write_cpm(out.with_suffix(".cpm"), a, cfa, own_wb)
    np.savez(out.with_suffix(".info.npz"), cfa=cfa, wb=own_wb)
    np.save(out.with_suffix(".npy"), b.astype(np.float32))
    print(f"dev {name}: moved {sx:.2f}, {sy:.2f}", flush=True)


def data(work, kinds=tuple(KINDS), cameras=None):
    for d in ("raw", "crops", "dev", "more"):
        (work / d).mkdir(parents=True, exist_ok=True)
    scenes, flags = index(work)
    files = {f["sha1"][:10]: f for v in scenes.values() for f in v}
    for name, (_, noisy, clean) in DEV.items():
        crop_dev(work, name, files[clean], files[noisy])
    for f in (work / "raw").iterdir():
        f.unlink()
    todo = sorted((k, s) for k in kinds for (u, s) in scenes if u == KINDS[k][0] and may_train(s, flags))
    size = sum(f["size"] for k, s in todo for part in chosen(scenes[KINDS[k][0], s]) for f in part)
    print(f"{len(todo)} scenes, {size / 1e9:.1f} GB to download in all")
    for i, (k, s) in enumerate(todo):
        print(f"[{i + 1}/{len(todo)}]", end=" ", flush=True)
        crop_scene(work, k, s, scenes[KINDS[k][0], s])
        print(flush=True)
    # Bayer cameras for both kinds: too few X-Trans ones exist.
    todo = list(more_cameras(work))[:cameras]
    for i, camera in enumerate(todo):
        print(f"[{i + 1}/{len(todo)}] {camera[0]}: {crop_camera(work, *camera)}", flush=True)
    for k in kinds:
        gather(work, k)
    for k in KINDS:
        gather_more(work, k)


def gather(work, kind):
    """All crops of one sensor type in two flat files that every worker maps into memory."""
    models = [[], []]
    with open(work / f"{kind}.pairs", "wb") as p, open(work / f"{kind}.alone", "wb") as a:
        for f in sorted((work / "crops").glob(f"{kind}_*.npz")):
            z = np.load(f)
            m = json.loads(str(z["models"]))
            for x, y in zip(z["noisy"], z["clean"]):
                p.write(x.tobytes() + y.tobytes())
            a.write(z["alone"].tobytes())
            models[0] += m[0]
            models[1] += m[1]
    (work / f"{kind}.json").write_text(json.dumps(models))
    print(f"{kind}: {len(models[0])} pairs, {len(models[1])} clean crops")


def gather_more(work, kind):
    models = []
    with open(work / f"{kind}.more", "wb") as out:
        for f in sorted((work / "more").glob("*.npz")):
            z = np.load(f)
            if str(z["kind"]) == kind and len(z["crops"]):
                m = json.loads(str(z["model"]))
                for a in z["crops"]:
                    out.write(a.tobytes())
                    models.append(dict(gain=m["gain"], light=float(np.median(unpack(a)))))
    (work / f"{kind}.more.json").write_text(json.dumps(models))
    print(f"{kind}: {len(models)} clean crops from other cameras")


# ---------------------------------------------------------------- samples

class Curve:
    """Brightness -> a scale on which noise has standard deviation 1; as src/denoise/vst.rs."""
    X = 1.5 * (np.arange(2049) / 2048.0) ** 2

    def __init__(self, m, c):
        read, gain = m["read"][c], m["gain"][c]
        x = np.maximum(self.X, (gain + math.sqrt(gain * gain + 4 * read)) / 4)  # no steeper near black
        v = (read + gain * x + m["prnu"] * x ** 2) * (1 + np.clip(m["smoothed"] - 0.05, 0, 1))
        g = 1 / np.sqrt(np.maximum(v, v[-1] * 1e-7))
        self.u = np.concatenate([[0], np.cumsum((g[1:] + g[:-1]) / 2 * np.diff(self.X))])
        self.first, self.last, self.white = g[0], g[-1], np.interp(1.0, self.X, self.u)

    def to(self, x):
        top = self.u[-1] + (x - 1.5) * self.last
        return np.where(x < 0, x * self.first, np.where(x > 1.5, top, np.interp(x, self.X, self.u)))


class Samples:
    """Half real pairs, most of them dark. The rest are clean crops with noise made to measure: mostly
    of the many cameras, dark, with the noise the real dark pairs have; some at any strength."""

    def __init__(self, work, kind):
        self.pattern = KINDS[kind][1]
        self.pairs_file, self.alone_file = str(work / f"{kind}.pairs"), str(work / f"{kind}.alone")
        self.models = json.loads((work / f"{kind}.json").read_text())
        # Signal over noise at a tenth of white: about ISO 6400 and up of the scenes there are.
        level = [0.1 / math.sqrt(0.1 * m["gain"][1] + m["read"][1]) for m in self.models[0]]
        self.dark = np.flatnonzero(np.array(level) < (9 if len(self.pattern) == 2 else 20))
        self.more_files = {k: str(work / f"{k}.more") for k in KINDS}
        self.more_models = {k: json.loads((work / f"{k}.more.json").read_text()) for k in KINDS}
        self.pairs = None

    def __iter__(self):
        import torch
        info = torch.utils.data.get_worker_info()
        rng = np.random.default_rng([int(time.time()), info.id if info else 0])
        self.pairs = np.memmap(self.pairs_file, np.uint16, "r").reshape(-1, 2, CROP, CROP)
        self.alone = np.memmap(self.alone_file, np.uint16, "r").reshape(-1, CROP, CROP)
        self.more = {k: np.memmap(f, np.uint16, "r").reshape(-1, CROP, CROP) for k, f in self.more_files.items() if self.more_models[k]}
        cv2.setNumThreads(1)
        while True:
            yield self.one(rng)

    def cut(self, rng, images):
        """A crop on the pattern, mirrored and turned where that keeps the pattern."""
        n = len(self.pattern)
        if n == 2:
            # Dropping one line after a mirror puts red first again.
            for axis in (0, 1):
                if rng.random() < 0.5:
                    images = [np.delete(np.flip(a, axis), 0, axis) for a in images]
        y, x = (int(rng.integers(0, (s - SIDE) // n + 1)) * n for s in images[0].shape)
        images = [a[y:y + SIDE, x:x + SIDE] for a in images]
        return [a.T for a in images] if n == 2 and rng.random() < 0.5 else images

    def third(self, a):
        """A third of the size on the same Bayer pattern (the corners of every 3x3 block share its
        colour): texture as sharp as from cameras without a blur filter, which the data lacks."""
        a = (a[0::3, 0::3] + a[2::3, 0::3] + a[0::3, 2::3] + a[2::3, 2::3]) / 4
        return np.pad(a, ((0, max(0, SIDE + 2 - len(a))),) * 2, "reflect")

    def as_xtrans(self, a):
        """A Bayer crop at a third of the size in the X-Trans pattern: in a 3x3 block the photosites
        of each colour have the same centre."""
        n = len(a) // 3
        a, b = a[:3 * n, :3 * n], tiled(BAYER, 3 * n, 3 * n)
        blocks = lambda v: v.reshape(n, 3, n, 3).sum((1, 3))
        planes = np.stack([blocks(a * (b == c)) / blocks((b == c) * 1.0) for c in range(3)])
        side = -(-(SIDE + 6) // 6) * 6
        if n < side:
            planes = np.pad(planes, ((0, 0), (0, side - n), (0, side - n)), "reflect")
        planes = planes[:, :planes.shape[1] // 6 * 6, :planes.shape[1] // 6 * 6]
        return np.choose(tiled(XTRANS, *planes.shape[1:]), planes).astype(np.float32)

    def dark_photo(self, rng, cc):
        """Noise as measured on the real pairs at ISO 25,600 and up: gain 0.002 to 0.013, read noise
        about the gain squared, faint rows and columns, neighbours a little alike, hot photosites."""
        bayer = len(self.pattern) == 2
        kind = "bayer" if bayer or "xtrans" not in self.more or ("bayer" in self.more and rng.random() < 0.75) else "xtrans"
        i = int(rng.integers(len(self.more[kind])))
        a, own = unpack(self.more[kind][i]), self.more_models[kind][i]
        if not bayer and kind == "bayer":
            a = self.as_xtrans(a)
        elif bayer and rng.random() < 0.4:
            a = self.third(a)
        clean = self.cut(rng, [a])[0]
        dim = min(math.exp(rng.normal(math.log(0.015), 0.8)) / max(own["light"], 2e-3), 1.0)
        clean = np.clip(clean * dim * np.exp(rng.normal(0, 0.12, 3))[cc], -0.01, 1.2)
        # The photo's own noise must stay far below what is added.
        gain = max(10 ** rng.uniform(-2.8, -1.75), 12 * own["gain"][1] * dim)
        read = gain * gain * math.exp(rng.normal(0, 0.6))
        z = rng.poisson(np.maximum(clean, 0) / gain) * gain - clean + rng.normal(0, math.sqrt(read), clean.shape)
        alike, step = (rng.uniform(0, 0.05), 2) if bayer else (rng.uniform(0, 0.012), 1)
        for axis in (0, 1):
            z = z + alike * (np.roll(z, step, axis) + np.roll(z, -step, axis))
        deviation = math.sqrt(read + 0.02 * gain)
        z += rng.normal(0, deviation * rng.uniform(0, 0.03), (SIDE, 1)) + rng.normal(0, deviation * rng.uniform(0, 0.015), (1, SIDE))
        if rng.random() < 0.5:
            hot = rng.random(z.shape) < 10 ** rng.uniform(-5, -3.3)
            z = np.where(hot, z + deviation * rng.uniform(3, 25, z.shape), z)
        # The engine's reading of such a frame is off by a few per cent, and names the shared part.
        wrong = math.exp(rng.normal(0, 0.06)) * (1 + 2 * alike * alike) ** 2 / (1 + min(max(4 * alike - 0.05, 0), 1))
        return clean + z, clean, dict(gain=[gain * wrong] * 3, read=[read * wrong] * 3, prnu=0.0, smoothed=4 * alike)

    def one(self, rng):
        cc = tiled(self.pattern, SIDE, SIDE)
        if len(self.pairs) and (rng.random() < (0.5 if self.more else 0.67) or not len(self.alone)):
            i = int(rng.choice(self.dark) if len(self.dark) and rng.random() < 0.9 else rng.integers(len(self.pairs)))
            noisy, clean = (unpack(a) for a in self.cut(rng, [self.pairs[i, 0], self.pairs[i, 1]]))
            m = self.models[0][i]
        elif self.more and rng.random() < 0.8:
            noisy, clean, m = self.dark_photo(rng, cc)
        else:
            i = int(rng.integers(len(self.alone)))
            own = self.models[1][i]["gain"][1]
            if len(self.pattern) == 2 and rng.random() < 0.5:
                clean, own = self.cut(rng, [self.third(unpack(self.alone[i]))])[0], own / 4
            else:
                clean = unpack(self.cut(rng, [self.alone[i]])[0])
            gain = max(10 ** rng.uniform(-4.6, -1.7), 6 * own)
            read = gain * gain * 10 ** rng.uniform(-0.5, 1.5) * 0.5
            clean = np.clip(clean * np.exp(rng.uniform(-1.2, 0.5)) * np.exp(rng.normal(0, 0.2, 3))[cc], -0.01, 1.2)
            m = dict(gain=[gain] * 3, read=[read] * 3, prnu=float(rng.choice([0, 3e-5, 1e-4])), smoothed=0.0)
            v = np.maximum(clean, 0)
            z = rng.poisson(v / gain) * gain - clean + rng.normal(0, 1, v.shape) * np.sqrt(read + m["prnu"] * v * v)
            if rng.random() < 0.25:
                # What a merged burst leaves is correlated between neighbours.
                a, s = (rng.uniform(0.03, 0.1), 2) if len(self.pattern) == 2 else (rng.uniform(0.08, 0.2), 1)
                for axis in (0, 1):
                    z = (z + a * (np.roll(z, s, axis) + np.roll(z, -s, axis))) / math.sqrt(1 + 2 * a * a)
            noisy = clean + z
        curves = [Curve(m, c) for c in range(3)]

        def put(a):
            out = np.empty_like(a, np.float32)
            for c, curve in enumerate(curves):
                out[cc == c] = curve.to(a[cc == c])
            return out

        return put(noisy)[None], put(clean)[None], np.float32(curves[1].white)


# ---------------------------------------------------------------- network

def network(kind, size):
    import torch
    from torch import nn
    from torch.nn import functional as F
    (a, b, c), blocks = SIZES[size][kind]
    cell = KINDS[kind][2]
    cells = cell * cell

    class Block(nn.Module):
        def __init__(self, n):
            super().__init__()
            self.a, self.b = nn.Conv2d(n, n, 3, padding=1), nn.Conv2d(n, n, 3, padding=1)
            nn.init.zeros_(self.b.weight)
            nn.init.zeros_(self.b.bias)

        def forward(self, x):
            return x + self.b(F.relu(self.a(x)))

    class Net(nn.Module):
        """Prepared cells in, the noise in them out; the layers of src/denoise/small.rs, in its file order."""

        def __init__(self):
            super().__init__()
            self.head, self.tail = nn.Conv2d(2 * cells + 1, a, 3, padding=1), nn.Conv2d(a, cells, 3, padding=1)
            self.down = nn.ModuleList([nn.Conv2d(a, b, 2, 2), nn.Conv2d(b, c, 2, 2)])
            self.up = nn.ModuleList([nn.Conv2d(c, 4 * b, 1), nn.Conv2d(b, 4 * a, 1)])
            self.blocks = nn.ModuleList([nn.Sequential(*[Block(n) for _ in range(k)]) for n, k in zip((a, b, c, b, a), blocks)])
            nn.init.zeros_(self.tail.weight)
            nn.init.zeros_(self.tail.bias)

        def forward(self, x):
            x = self.blocks[0](F.relu(self.head(x)))
            y = self.blocks[1](self.down[0](x))
            z = self.blocks[2](self.down[1](y))
            y = self.blocks[3](y + F.pixel_shuffle(self.up[0](z), 2))
            x = self.blocks[4](x + F.pixel_shuffle(self.up[1](y), 2))
            return self.tail(x)

    torch.manual_seed(1)
    return Net()


def prepare(u, white, kind):
    """What small.rs feeds the network: each photosite against the mean of its colour, that mean, the noise."""
    import torch
    from torch.nn import functional as F
    _, pattern, cell, _ = KINDS[kind]
    cc = tiled(pattern, *u.shape[-2:])
    on = torch.from_numpy(np.stack([cc == c for c in range(3)]).astype(np.float32)).to(u.device)[None]
    box = lambda t: F.avg_pool2d(t, 9, 1, 4, count_include_pad=False)
    mean = (box(u * on) / box(on).clamp_min(1e-6) * on).sum(1, keepdim=True)
    white = white.view(-1, 1, 1, 1)
    cells = lambda t: F.pixel_unshuffle(t, cell)
    return torch.cat([cells(((u - mean) / 4).clamp(-4, 4)), cells((mean / white).clamp(max=1.2)),
                      cells((4 / white).expand_as(u))[:, :1]], 1)


def loss_of(net, batch, kind):
    import torch
    from torch.nn import functional as F
    noisy, clean, white = batch
    _, pattern, cell, _ = KINDS[kind]
    e = noisy - F.pixel_shuffle(net(prepare(noisy, white, kind)).float(), cell) - clean
    # Errors as the eye meets them: the mean of each colour over the smallest cell that holds all
    # three, how these differ (coloured mottling) at several scales, and slow blotches.
    n = 2 if len(pattern) == 2 else 3
    cc = tiled(pattern, SIDE, SIDE)
    on = torch.from_numpy(np.stack([cc == c for c in range(3)]).astype(np.float32)).to(e.device)[None]
    mean = F.avg_pool2d(e * on, n) / F.avg_pool2d(on, n)
    colour = mean[:, [0, 2]] - mean[:, 1:2]
    at = lambda t, s: F.avg_pool2d(t, s).abs().mean()
    return (torch.sqrt(e * e + 1e-3).clamp_max(6).mean() + 0.5 * colour.abs().mean()
            + at(colour, 2) + at(colour, 4) + at(colour, 8) + at(mean, 4))


# ---------------------------------------------------------------- training

def train(work, kind, size, hours, vram, steps_max=None, device=None):
    import torch
    device = device or ("cuda" if torch.cuda.is_available() else "cpu")
    if device == "cpu":
        print("NO GPU FOUND: this will run, very slowly", flush=True)
    else:
        total = torch.cuda.get_device_properties(0).total_memory
        torch.cuda.set_per_process_memory_fraction(min(1.0, vram * 1e9 / total))
        torch.backends.cudnn.benchmark = True
    ckpt = work / f"{kind}-{size}.ckpt"
    net = network(kind, size).to(device, memory_format=torch.channels_last)
    opt = torch.optim.AdamW(net.parameters(), lr=1e-3, betas=(0.9, 0.99), weight_decay=1e-4)
    ema = {k: v.detach().clone() for k, v in net.state_dict().items()}
    step, spent, parts = 0, 0.0, 1
    if ckpt.exists():
        s = torch.load(ckpt, map_location=device, weights_only=True)
        net.load_state_dict(s["net"])
        opt.load_state_dict(s["opt"])
        ema, step, spent, parts = s["ema"], s["step"], s["spent"], s["parts"]
        print(f"resumed at step {step}, {spent / 3600:.2f} h of {hours} h done", flush=True)

    def save():
        torch.save(dict(net=net.state_dict(), opt=opt.state_dict(), ema=ema, step=step, spent=spent, parts=parts), str(ckpt) + ".tmp")
        os.replace(str(ckpt) + ".tmp", ckpt)

    stop = []
    for s in (signal.SIGINT, signal.SIGTERM):
        signal.signal(s, lambda *_: stop.append(1))
    workers = min(6, (os.cpu_count() or 2) - 1) if device == "cuda" else 0

    class Set(Samples, torch.utils.data.IterableDataset):
        pass

    feed = iter(torch.utils.data.DataLoader(Set(work, kind), batch_size=BATCH, num_workers=workers, pin_memory=device == "cuda",
                                            timeout=300 if workers else 0))  # a stuck loader is an error, not a wait
    amp = torch.autocast("cuda", torch.bfloat16) if device == "cuda" else torch.autocast("cpu", enabled=False)
    clock, seen, since = time.time(), 0.0, step
    while spent < hours * 3600 and not stop and (steps_max is None or step < steps_max):
        t = time.time()
        f = spent / (hours * 3600)
        rate = 1.5e-3 * min(1, (step + 1) / 1000) * (0.01 + 0.99 * 0.5 * (1 + math.cos(math.pi * f)))
        for g in opt.param_groups:
            g["lr"] = rate
        batch = [b.to(device, non_blocking=True) for b in next(feed)]
        opt.zero_grad(set_to_none=True)
        full = 0.0
        try:
            for i in range(parts):
                piece = [b[i::parts] for b in batch]
                with amp:
                    loss = loss_of(net, piece, kind) / parts
                loss.backward()
                full += loss.detach()
        except torch.cuda.OutOfMemoryError:
            if parts >= BATCH:
                raise
            parts *= 2
            torch.cuda.empty_cache()
            print(f"out of memory: {parts} pieces per step from here", flush=True)
            continue
        norm = torch.nn.utils.clip_grad_norm_(net.parameters(), 1.0)
        if torch.isfinite(norm):
            opt.step()
            keep = min(0.999, (1 + step) / (10 + step))
            with torch.no_grad():
                for k, v in net.state_dict().items():
                    ema[k].lerp_(v, 1 - keep)
        step += 1
        seen += float(full)
        spent += time.time() - t
        if step in (50, 200) or step % 1000 == 0:
            each = (time.time() - clock) / (step - since)
            used = f", {torch.cuda.max_memory_reserved() / 1e9:.1f} GB" if device == "cuda" else ""
            print(f"{kind} {size} step {step} loss {seen / (step - since):.4f}, {each * 1000:.0f} ms per step{used}, "
                  f"{(hours * 3600 - spent) / each:.0f} steps to go, {hours - spent / 3600:.2f} h", flush=True)
            if step <= 200:
                print(f"  at this pace 100000 steps of this network take {each * 1e5 / 3600:.1f} h in all", flush=True)
            clock, seen, since = time.time(), 0.0, step
        if step % 1000 == 0:
            save()
    save()
    print("stopped; run the same line to go on" if stop else f"{kind} {size}: done, {step} steps", flush=True)
    return not stop


def export(work, kind, size):
    """The engine's weight file (half floats, src/denoise/small.rs) and the same network as ONNX."""
    import torch
    s = torch.load(work / f"{kind}-{size}.ckpt", map_location="cpu", weights_only=True)
    net = network(kind, size)
    net.load_state_dict(s["ema"])
    ch, blocks = SIZES[size][kind]
    out = work / f"denoise-{kind}-{size}.bin"
    with open(out, "wb") as f:
        f.write(b"CPN1" + struct.pack("<9I", KINDS[kind][3], *ch, *blocks))
        for v in net.state_dict().values():
            f.write(v.numpy().astype("<f2").tobytes())
    n = 768 // KINDS[kind][2]
    x = torch.zeros(1, 2 * KINDS[kind][2] ** 2 + 1, n, n)
    torch.onnx.export(net.eval(), x, str(out.with_suffix(".onnx")), input_names=["cells"], output_names=["noise"], opset_version=17, dynamo=False)
    print(f"wrote {out} ({out.stat().st_size / 1e6:.1f} MB) and .onnx after {s['step']} steps", flush=True)
    return out


def score(work, kind, size):
    """PSNR against the clean frame (gamma 2.2), and of the colour error left after averaging
    18x18 pixels (blotches), of the whole denoise stage as the app runs it."""
    weights = export(work, kind, size)
    table = []
    for name, (k, *_) in DEV.items():
        if k != kind:
            continue
        p = work / "dev" / name
        truth, info = np.load(p.with_suffix(".npy")), np.load(p.with_suffix(".info.npz"))
        cc = tiled(info["cfa"], *truth.shape)
        w = info["wb"][cc]
        w = w / np.percentile(truth * w, 99.5)
        out = work / "out.cpm"
        subprocess.run([engine("denoise"), str(p.with_suffix(".cpm")), str(out), "1", str(weights)], check=True, capture_output=True)
        row = []
        for d in (read_cpm(p.with_suffix(".cpm")), read_cpm(out)):
            inner = np.s_[32:-32, 32:-32]
            show = lambda q: np.clip(q * w, 0, 1) ** (1 / 2.2)
            wide = [(cv2.blur(np.where(cc == c, (d - truth) * w, 0).astype(np.float32), (18, 18))
                     / np.maximum(cv2.blur((cc == c).astype(np.float32), (18, 18)), 1e-3))[inner] for c in range(3)]
            row += [-10 * np.log10(np.mean((show(d) - show(truth))[inner] ** 2)), -10 * np.log10(np.mean(np.stack(wide) ** 2))]
        table.append([float(v) for v in row])
        print(f"{name:32s} noisy {row[0]:.2f} | {row[1]:.2f}   denoised {row[2]:.2f} | {row[3]:.2f}", flush=True)
    mean = np.mean(table, 0)
    print(f"{'MEAN ' + kind + ' ' + size:32s} noisy {mean[0]:.2f} | {mean[1]:.2f}   denoised {mean[2]:.2f} | {mean[3]:.2f}", flush=True)
    weights.with_suffix(".score.json").write_text(json.dumps(dict(mean=mean.tolist(), rows=table)))


def main():
    a = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    a.add_argument("do", choices=["data", "train", "score", "all"])
    a.add_argument("--work", type=Path, default=HERE / "work", help="downloads, checkpoints and results")
    a.add_argument("--kind", choices=list(KINDS), help="`data` and `all`: both if not given; else bayer")
    a.add_argument("--size", choices=list(SIZES), help="`all`: both if not given; else large")
    a.add_argument("--hours", type=float, default=4, help="training time; for `all`, of all its networks together")
    a.add_argument("--cameras", type=int, default=420, help="how many cameras to try from raw.pixls.us, about 22 MB each")
    a.add_argument("--vram", type=float, default=9.5, help="most GPU memory to take, in GB")
    a.add_argument("--steps", type=int, help="stop after so many steps (for a trial)")
    o = a.parse_args()
    o.work.mkdir(parents=True, exist_ok=True)
    if o.do in ("data", "all"):
        data(o.work, [o.kind] if o.kind else tuple(KINDS), o.cameras)
    if o.do == "train":
        train(o.work, o.kind or "bayer", o.size or "large", o.hours, o.vram, o.steps)
    if o.do == "score":
        score(o.work, o.kind or "bayer", o.size or "large")
    if o.do == "all":
        plan = (("bayer", "large", 0.3), ("xtrans", "large", 0.3), ("bayer", "small", 0.2), ("xtrans", "small", 0.2))
        plan = [p for p in plan if o.kind in (None, p[0]) and o.size in (None, p[1])]
        for kind, size, share in plan:
            if not train(o.work, kind, size, o.hours * share / sum(p[2] for p in plan), o.vram, o.steps):
                return
            score(o.work, kind, size)


if __name__ == "__main__":
    main()
