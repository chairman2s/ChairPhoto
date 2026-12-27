use super::*;

const XTRANS: Cfa = Cfa::XTrans([
    [1, 1, 0, 1, 1, 2],
    [1, 1, 2, 1, 1, 0],
    [2, 0, 1, 0, 2, 1],
    [1, 1, 2, 1, 1, 0],
    [1, 1, 0, 1, 1, 2],
    [0, 2, 1, 2, 0, 1],
]);
const BAYER: Cfa = Cfa::Bayer([0, 1, 1, 2]);
const W: usize = 240;
const H: usize = 192;
const NOISE: f32 = 0.0004;

/// A smooth scene with structure at several scales, in linear light.
fn scene(x: f32, y: f32, c: usize) -> f32 {
    let v = (x * 0.11).sin() * (y * 0.09).cos() + 0.6 * (x * 0.31 + y * 0.23).sin() + 0.5 * ((x - y) * 0.05).sin();
    (0.2 + 0.05 * v) * [0.7, 1.0, 0.6][c]
}

/// The same with texture that motion blur takes away.
fn textured(x: f32, y: f32, c: usize) -> f32 {
    scene(x, y, c) + 0.03 * ((x * 1.1).sin() + (y * 0.9 + x * 0.4).sin())
}

struct Rng(u64);

impl Rng {
    fn normal(&mut self) -> f32 {
        let mut next = || {
            self.0 = self.0.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            ((self.0 >> 33) as f64 + 1.0) / (1u64 << 31) as f64
        };
        let (a, b) = (next(), next());
        ((-2.0 * (a / 1.0001).min(1.0).ln()).sqrt() * (std::f64::consts::TAU * b).cos()) as f32
    }
}

fn frame(cfa: Cfa, seed: u64, shift: [f32; 2], light: impl Fn(f32, f32, usize) -> f32) -> Mosaic {
    let mut r = Rng(seed * 7919 + 13);
    let data = (0..W * H)
        .map(|p| {
            let (x, y) = (p % W, p / W);
            let v = light(x as f32 - shift[0], y as f32 - shift[1], cfa.at(x, y));
            v + (NOISE * v + 1e-6).sqrt() * r.normal()
        })
        .collect();
    Mosaic {
        width: W,
        height: H,
        data,
        cfa,
        wb: [2.0, 1.0, 1.5],
        cam_to_srgb: [[1.0, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, 0.0, 1.0]],
        iso: Some(800.0),
        camera: "Test".into(),
    }
}

const SHIFTS: [[f32; 2]; 6] = [[0.0, 0.0], [1.3, -0.7], [-2.6, 1.9], [4.4, 3.2], [-0.5, -5.1], [7.0, 0.4]];

fn burst(cfa: Cfa) -> Vec<Mosaic> {
    SHIFTS.iter().enumerate().map(|(i, s)| frame(cfa, i as u64, *s, scene)).collect()
}

/// Mean squared error against the true scene, away from the edges.
fn error(m: &Mosaic) -> f32 {
    let mut s = (0.0, 0.0);
    for y in 16..H - 16 {
        for x in 16..W - 16 {
            s.0 += (m.data[y * W + x] - scene(x as f32, y as f32, m.cfa.at(x, y))).powi(2);
            s.1 += 1.0;
        }
    }
    s.0 / s.1
}

#[test]
fn six_shaken_frames_come_close_to_a_sixth_of_the_noise() {
    for cfa in [BAYER, XTRANS] {
        let frames = burst(cfa);
        let (m, rgb) = merge_rgb(&frames, Some(0)).unwrap();
        let (one, all) = (error(&frames[0]), error(&m.mosaic));
        assert!(all < one / 4.5, "{cfa:?}: {one} -> {all}, {:?}", m.report);
        let said = m.variance.iter().sum::<f32>() / m.variance.len() as f32;
        assert!((0.6..1.4).contains(&(said / all)), "variance says {said}, truth {all}");
        let mut e = 0.0;
        for y in 16..H - 16 {
            for x in 16..W - 16 {
                for c in 0..3 {
                    e += (rgb.planes.rgb[c][y * W + x] / frames[0].wb[c] - scene(x as f32, y as f32, c)).powi(2);
                }
            }
        }
        let e = e / ((W - 32) * (H - 32) * 3) as f32;
        assert!(e < one / 4.0, "{cfa:?}: full colour {e}, one frame {one}");
    }
}

#[test]
fn what_moved_stays_as_the_reference_saw_it() {
    // A bright square in the other frames where the reference has none.
    for cfa in [BAYER, XTRANS] {
        let mut frames = burst(cfa);
        for (i, f) in frames.iter_mut().enumerate().skip(1) {
            let at = [90.0 + 6.0 * i as f32, 80.0];
            *f = frame(cfa, i as u64, SHIFTS[i], |x, y, c| {
                let square = (x - at[0]).abs() < 12.0 && (y - at[1]).abs() < 12.0;
                scene(x, y, c) + if square { 0.1 } else { 0.0 }
            });
        }
        let (m, rgb) = merge_rgb(&frames, Some(0)).unwrap();
        let (mut e, mut full, mut n) = (0.0, 0.0, 0.0);
        for y in 66..94 {
            for x in 80..140 {
                e += m.mosaic.data[y * W + x] - scene(x as f32, y as f32, cfa.at(x, y));
                full += rgb.planes.rgb[1][y * W + x] - scene(x as f32, y as f32, 1);
                n += 1.0;
            }
        }
        assert!((e / n).abs() < 0.002, "{cfa:?}: ghost of {}", e / n);
        assert!((full / n).abs() < 0.002, "{cfa:?}: ghost of {} in full colour", full / n);
        assert!(error(&m.mosaic) < error(&frames[0]));
    }
}

#[test]
fn a_brighter_frame_is_scaled_to_the_reference() {
    let mut frames = burst(BAYER);
    frames[2] = frame(BAYER, 2, SHIFTS[2], |x, y, c| 1.4 * scene(x, y, c));
    let m = merge(&frames, Some(0)).unwrap();
    assert!(matches!(m.report.frames[2], Used::Merged(s) if s > 0.8), "{:?}", m.report);
    assert!(error(&m.mosaic) < error(&frames[0]) / 4.5);
}

#[test]
fn frames_that_do_not_belong_are_left_out() {
    let mut frames: Vec<Mosaic> = SHIFTS.iter().enumerate().map(|(i, s)| frame(BAYER, i as u64, *s, textured)).collect();
    frames[1] = frame(BAYER, 1, SHIFTS[1], |x, y, c| 0.1 * textured(x, y, c));
    frames[2] = frame(BAYER, 2, [0.0; 2], |x, y, c| scene(y * 1.7 + 40.0, 300.0 - x * 0.6, c) * if x > y { 1.5 } else { 0.6 });
    // Motion blur of nine pixels.
    frames[3] = frame(BAYER, 3, [0.0; 2], |x, y, c| (-4..5).map(|d| textured(x + d as f32, y + 0.7 * d as f32, c)).sum::<f32>() / 9.0);
    frames[4].camera = "Another".into();
    let m = merge(&frames, None).unwrap();
    let r = &m.report;
    assert!([0, 5].contains(&r.reference), "{r:?}");
    for i in [1, 4] {
        assert!(matches!(r.frames[i], Used::Rejected(_)), "{i}: {r:?}");
    }
    for i in [2, 3] {
        assert!(!matches!(r.frames[i], Used::Merged(s) if s > 0.3), "{i}: {r:?}");
    }
}

#[test]
fn one_frame_comes_back_untouched() {
    let f = frame(BAYER, 1, [0.0; 2], scene);
    let m = merge(std::slice::from_ref(&f), None).unwrap();
    assert_eq!(m.mosaic.data, f.data);
    assert!(merge(&[], None).is_err());
    assert!(merge(&[f], Some(3)).is_err());
}

#[test]
fn any_thread_count_gives_the_same_bytes() {
    let frames = burst(XTRANS);
    let run = |n: usize| {
        let pool = rayon::ThreadPoolBuilder::new().num_threads(n).build().unwrap();
        pool.install(|| merge_rgb(&frames, None).unwrap())
    };
    let (a, b) = (run(1), run(3));
    assert_eq!(a.0.mosaic.data, b.0.mosaic.data);
    assert_eq!(a.0.variance, b.0.variance);
    assert_eq!((a.1.planes, a.1.variance), (b.1.planes, b.1.variance));
    assert_eq!(a.0.report.light, b.0.report.light);
}

#[test]
fn odd_frames_do_not_panic() {
    let flat = |v: f32, w: usize, h: usize| Mosaic { width: w, height: h, data: vec![v; w * h], ..frame(BAYER, 1, [0.0; 2], scene) };
    for (w, h) in [(16, 16), (17, 23), (300, 16), (131, 64)] {
        for v in [0.0, -0.01, 1.0, f32::NAN] {
            let m = merge(&[flat(v, w, h), flat(0.2, w, h), flat(v, w, h)], None).unwrap();
            assert_eq!(m.mosaic.data.len(), w * h);
        }
    }
}

#[test]
fn the_frames_noise_does_not_come_back_into_a_clean_guess() {
    for cfa in [BAYER, XTRANS] {
        let frames = burst(cfa);
        let b = Burst::new(&frames, Some(0)).unwrap();
        let wb = frames[0].wb;
        let truth = |c: usize| (0..W * H).map(|p| wb[c] * scene((p % W) as f32, (p / W) as f32, c)).collect::<Vec<f32>>();
        let guess = Planes { width: W, height: H, rgb: [truth(0), truth(1), truth(2)] };
        let full = b.full_colour(&guess).unwrap().planes;
        for c in 0..3 {
            let e: f32 = full.rgb[c].iter().zip(&guess.rgb[c]).map(|(a, b)| ((a - b) / wb[c]).powi(2)).sum::<f32>() / (W * H) as f32;
            assert!(e < 0.01 * error(&frames[0]), "{cfa:?} colour {c}: {e}, one frame {}", error(&frames[0]));
        }
    }
}

#[test]
fn a_much_shorter_frame_still_adds_its_light() {
    let mut frames = burst(BAYER);
    frames.truncate(2);
    let alone = error(&merge(&frames[..1], None).unwrap().mosaic);
    frames[1] = frame(BAYER, 1, SHIFTS[1], |x, y, c| 0.25 * scene(x, y, c));
    let m = merge(&frames, Some(0)).unwrap();
    assert!(matches!(m.report.frames[1], Used::Merged(s) if s > 0.8), "{:?}", m.report);
    assert!(error(&m.mosaic) < 0.95 * alone, "{} -> {}", alone, error(&m.mosaic));
}

#[test]
fn a_frame_laid_down_wrong_is_drawn_back_to_the_reference() {
    let frames = burst(BAYER);
    let (rf, noise) = (&frames[0], NoiseModel::measure(&frames[0]));
    let t = Tuning::default();
    // Half the picture is the truth with a quarter of the noise left, the other half is off by
    // several times the noise.
    let one = |p: usize| noise.variance(rf.cfa.at(p % W, p / W), rf.data[p]);
    let truth = |p: usize| scene((p % W) as f32, (p / W) as f32, rf.cfa.at(p % W, p / W));
    let mut data: Vec<f32> = (0..W * H).map(|p| truth(p) + 0.25 * (rf.data[p] - truth(p)) + if p % W > W / 2 { 6.0 * one(p).sqrt() } else { 0.0 }).collect();
    let mut variance: Vec<f32> = (0..W * H).map(|p| one(p) / 16.0).collect();
    let before = data.clone();
    let trust = trust::weigh(rf, &noise, &mut data, [&mut variance, &mut vec![0.0; W * H]], &vec![0.25; W * H], &t);
    let at = |x: usize| trust.share[H / 4 * (W / 2) + x / 2];
    assert!(at(W / 4) > 0.9 && at(3 * W / 4) < 0.1, "{} {}", at(W / 4), at(3 * W / 4));
    let p = H / 2 * W + 3 * W / 4;
    assert!((data[p] - rf.data[p]).abs() < 0.1 * (before[p] - rf.data[p]).abs());
    assert!(variance[p] > 0.8 * one(p));
}

/// The same small error, below the noise, in a texture and on flat ground: only there may it be
/// the reference's own noise.
#[test]
fn a_faint_error_counts_where_there_is_detail() {
    let light = |x: f32, y: f32, c: usize| if x < 120.0 { cloth(x, y, c) } else { 0.2 };
    let rf = &frame(BAYER, 3, [0.0; 2], light);
    let noise = NoiseModel::measure(rf);
    let truth = |p: usize| light((p % W) as f32, (p / W) as f32, rf.cfa.at(p % W, p / W));
    let one = |p: usize| NOISE * truth(p) + 1e-6;
    let spot = |p: usize| (H / 2 - 8..H / 2 + 8).contains(&(p / W)) && [60, 180].iter().any(|x| (x - 8..x + 8).contains(&(p % W)));
    let wrong = |p: usize| if spot(p) { 0.7 * one(p).sqrt() * if (p % W / 2 + p / W / 2) % 2 == 0 { 1.0 } else { -1.0 } } else { 0.0 };
    let mut data: Vec<f32> = (0..W * H).map(|p| truth(p) + 0.25 * (rf.data[p] - truth(p)) + wrong(p)).collect();
    let mut variance: Vec<f32> = (0..W * H).map(|p| one(p) / 16.0).collect();
    let trust = trust::weigh(rf, &noise, &mut data, [&mut variance, &mut vec![0.0; W * H]], &vec![0.25; W * H], &Tuning::default());
    let at = |x: usize| (0..16).map(|i| trust.share[(H / 4 - 2 + i / 4) * (W / 2) + x / 2 - 2 + i % 4]).sum::<f32>() / 16.0;
    assert!(at(60) < 0.6 && at(180) > 0.9, "{} {}", at(60), at(180));
}

#[test]
fn a_rejected_frame_leaves_no_mark() {
    let smeared = |x: f32, y: f32, c: usize| (0..9).map(|i| textured(x + i as f32 - 4.0, y + 0.7 * (i as f32 - 4.0), c)).sum::<f32>() / 9.0;
    let elsewhere = |x: f32, y: f32, c: usize| [0.7, 1.0, 0.6][c] * if (x * 0.07).sin() * (y * 0.13).sin() > 0.0 { 0.3 } else { 0.1 };
    for cfa in [BAYER, XTRANS] {
        // Shaken unlike one another, so that a frame laid down by its neighbour's movement shows.
        let [r, a, b] = [0, 3, 4].map(|i| frame(cfa, i as u64, SHIFTS[i], textured));
        let alone = [r.clone(), a.clone(), b.clone()];
        for (why, bad) in [("blurred", frame(cfa, 9, SHIFTS[1], smeared)), ("another scene", frame(cfa, 9, SHIFTS[1], elsewhere))] {
            let with = [r.clone(), bad.clone(), a.clone(), bad, b.clone()];
            let (m, rgb) = merge_rgb(&with, Some(0)).unwrap();
            let (n, rgb_alone) = merge_rgb(&alone, Some(0)).unwrap();
            let kept: Vec<Used> = m.report.frames.iter().filter(|u| **u != Used::Rejected(why)).cloned().collect();
            assert_eq!(kept, n.report.frames, "{cfa:?} {why}: {:?}", m.report);
            assert_eq!(kept.len(), 3);
            assert!(m.mosaic.data == n.mosaic.data && m.variance == n.variance, "{cfa:?} {why}");
            assert!(rgb.planes.rgb == rgb_alone.planes.rgb, "{cfa:?} {why}: colour");
        }
    }
}

/// [`textured`], coarse enough for red and blue to follow it from photosite to photosite.
fn cloth(x: f32, y: f32, c: usize) -> f32 {
    scene(x, y, c) + 0.02 * ((x * 0.8).sin() + (y * 0.7 + x * 0.3).sin())
}

/// `cloth` smeared over `length` photosites along the diagonal.
fn shaken(length: f32) -> impl Fn(f32, f32, usize) -> f32 {
    move |x, y, c| (0..9).map(|i| (i as f32 / 8.0 - 0.5) * length).map(|d| cloth(x + d, y + 0.7 * d, c)).sum::<f32>() / 9.0
}

#[test]
fn noise_does_not_pass_for_sharpness() {
    let noisy = |seed: u64| {
        let mut m = frame(BAYER, seed, SHIFTS[seed as usize], scene);
        let clean = |p: usize| scene((p % W) as f32 - SHIFTS[seed as usize][0], (p / W) as f32 - SHIFTS[seed as usize][1], BAYER.at(p % W, p / W));
        m.data.iter_mut().enumerate().for_each(|(p, v)| *v = clean(p) + 5.0 * (*v - clean(p)));
        Mosaic { iso: Some(20_000.0), ..m }
    };
    let clean = frame(BAYER, 0, SHIFTS[0], scene);
    for frames in [vec![clean.clone(), noisy(1)], vec![noisy(1), clean.clone()], vec![noisy(1), noisy(2), clean.clone(), noisy(3)]] {
        let at = frames.iter().position(|f| f.iso == clean.iso);
        assert_eq!(Some(sharpest(&frames)), at);
    }
}

#[test]
fn detail_the_merge_found_is_not_denoised_away() {
    // So much noise that a single frame hardly shows the cloth.
    let noisy = |i: usize| {
        let clean = |p: usize| cloth((p % W) as f32 - SHIFTS[i][0], (p / W) as f32 - SHIFTS[i][1], BAYER.at(p % W, p / W));
        let mut m = frame(BAYER, i as u64, SHIFTS[i], cloth);
        m.data.iter_mut().enumerate().for_each(|(p, v)| *v = clean(p) + 9.0 * (*v - clean(p)));
        m
    };
    let frames: Vec<Mosaic> = (0..6).map(noisy).collect();
    // The share of the fine cloth in the developed picture.
    let kept = |t: &Tuning| {
        let b = merge_with(&frames, Some(0), t, &mut Lab::default()).unwrap();
        let noise = crate::denoise::Noise { model: b.noise, map: Some(&b.merged.grain) };
        let p = crate::finish(&mut b.merged.mosaic.clone(), Some(noise), &Options::default(), &|| false).unwrap();
        let (mut both, mut all) = (0.0, 0.0);
        for (x, y) in (16..H - 16).flat_map(|y| (16..W - 16).map(move |x| (x, y))) {
            let fine = cloth(x as f32, y as f32, 1) - scene(x as f32, y as f32, 1);
            both += fine * (p.rgb[1][y * W + x] - scene(x as f32, y as f32, 1));
            all += fine * fine;
        }
        both / all
    };
    let (now, all) = (kept(&Tuning::default()), kept(&Tuning { coarse: 1.0, ..Tuning::default() }));
    assert!(now > 1.2 * all, "{now} of the detail is left, {all} with all the coarse noise");
}

#[test]
fn sharpness_is_seen_through_strong_noise() {
    // Three times the noise of the other tests.
    let noisy = |seed, shift, f: &dyn Fn(f32, f32, usize) -> f32| {
        let mut m = frame(BAYER, seed, shift, |x, y, c| f(x, y, c));
        let clean = |p: usize| f((p % W) as f32 - shift[0], (p / W) as f32 - shift[1], BAYER.at(p % W, p / W));
        m.data.iter_mut().enumerate().for_each(|(p, v)| *v = clean(p) + 3.0 * (*v - clean(p)));
        m
    };
    let frames = [noisy(1, SHIFTS[0], &cloth), noisy(2, SHIFTS[1], &cloth), noisy(3, SHIFTS[2], &shaken(6.0)), noisy(4, SHIFTS[3], &shaken(8.0))];
    let b = merge_with(&frames, Some(0), &Tuning { least: 0.0, ..Tuning::default() }, &mut Lab::default()).unwrap();
    let sharp: Vec<f32> = b.lined.iter().map(|l| l.sharp).collect();
    assert!((sharp[0] - 1.0).abs() < 0.1, "{sharp:?}");
    assert!(sharp[1..].iter().all(|s| *s < 0.85), "{sharp:?}");
    // And the sharpest is the reference when nobody says which.
    let [a, b, c, d] = frames;
    let r = sharpest(&[d, c, b, a]);
    assert!(r >= 2, "{r}");
}

/// The reference held still by luck, all others shaken: they agree with each other, and wrongly.
#[test]
fn a_sharp_frame_among_smeared_ones_is_not_made_worse() {
    for length in [4.0, 5.0] {
        let soft = |i: usize| frame(BAYER, i as u64, SHIFTS[i], shaken(length));
        let frames: Vec<Mosaic> = std::iter::once(frame(BAYER, 0, [0.0; 2], cloth)).chain((1..6).map(soft)).collect();
        let o = crate::Options::default();
        let one = picture_error(&crate::develop(&frames[0], &o).unwrap(), frames[0].wb, cloth);
        let (all, report) = crate::develop_burst(&frames, Some(0), &o).unwrap();
        let all = picture_error(&all, frames[0].wb, cloth);
        assert!(all < 1.02 * one, "{length}: burst {all} against single {one}, {report:?}");
    }
}

/// Ripples on water: below the noise of a photosite, and other ones in every frame. The merge
/// would even them out; next to them, where nothing moves, it is to be used all the same.
#[test]
fn faint_ripples_stay_as_the_reference_saw_them() {
    // The first column with ripples: where they are nearly everywhere, they must not pass for noise
    // that the model has too low.
    for (cfa, shore) in [(BAYER, 120.0), (XTRANS, 120.0), (BAYER, 64.0), (XTRANS, 64.0)] {
        let ripple = |i: usize, x: f32, y: f32| {
            let turn = i as f32 * 2.1;
            if x > shore { 0.0075 * ((x * 1.9 + y * 0.6 + turn).sin() + (y * 2.1 - x * 0.5 + 1.7 * turn).sin()) } else { 0.0 }
        };
        let frames: Vec<Mosaic> = SHIFTS.iter().enumerate().map(|(i, s)| frame(cfa, i as u64, *s, |x, y, c| scene(x, y, c) + ripple(i, x, y))).collect();
        let m = merge(&frames, Some(0)).unwrap();
        // How much of the ripples is left, and of the noise beside them.
        let (mut kept, mut all, mut noise, mut before) = (0.0, 0.0, 0.0, 0.0);
        for y in 16..H - 16 {
            for x in (16..shore as usize - 20).chain(shore as usize + 20..W - 16) {
                let r = ripple(0, x as f32, y as f32);
                let is = scene(x as f32, y as f32, cfa.at(x, y));
                kept += (m.mosaic.data[y * W + x] - is) * r;
                all += r * r;
                if r == 0.0 {
                    noise += (m.mosaic.data[y * W + x] - is).powi(2);
                    before += (frames[0].data[y * W + x] - is).powi(2);
                }
            }
        }
        assert!(kept > 0.7 * all && noise < 0.3 * before, "{cfa:?} from {shore}: {} of the ripples, {} of the noise", kept / all, noise / before);
    }
}

#[test]
fn a_burst_that_loses_is_given_up() {
    let merged = |r: &Report| r.frames.iter().any(|u| matches!(u, Used::Merged(_)));
    let good: Vec<Mosaic> = (0..6).map(|i| frame(BAYER, i as u64, [0.0; 2], cloth)).collect();
    // The same, with ripples in all but the first that are not in the scene, unlike one another.
    let rippled = |(i, f): (usize, &Mosaic)| {
        let wave = |p: usize| if i == 0 { 0.0 } else { 0.03 * ((p % W) as f32 * (0.28 + 0.07 * i as f32)).sin() };
        Mosaic { data: f.data.iter().enumerate().map(|(p, v)| v + wave(p)).collect(), ..f.clone() }
    };
    let bad: Vec<Mosaic> = good.iter().enumerate().map(rippled).collect();
    // Believing every frame, so that nothing else stands between them and the picture.
    let believing = Tuning { robust: false, ..Tuning::default() };
    for (frames, gains) in [(good, true), (bad, false)] {
        let b = merge_with(&frames, Some(0), &believing, &mut Lab::default()).unwrap();
        assert!(merged(&b.merged.report));
        let b = b.if_it_gains(&Options::default(), &|| false).unwrap();
        assert_eq!(merged(&b.merged.report), gains, "{:?}", b.merged.report);
        assert!(gains || b.merged.mosaic.data == frames[0].data);
    }
}

#[test]
fn a_merge_stops_when_told() {
    let frames = burst(BAYER);
    for after in 0..7 {
        let asked = std::sync::atomic::AtomicUsize::new(0);
        let stop = || asked.fetch_add(1, std::sync::atomic::Ordering::Relaxed) >= after;
        assert_eq!(Burst::new_unless(&frames, Some(0), &stop).err().as_deref(), Some(crate::STOPPED), "{after}");
    }
}

/// Flat dim light in noise as strong as itself, and `add` on a few photosites of the reference.
fn dim_with(add: impl Fn(usize, usize, f32) -> f32) -> (Vec<Mosaic>, Merged) {
    let mut frames: Vec<Mosaic> = (0..5).map(|i| frame(BAYER, 40 + i, SHIFTS[i as usize], |_, _, _| 0.002)).collect();
    let sd = (NOISE * 0.002 + 1e-6f32).sqrt();
    for y in 0..H {
        for x in 0..W {
            frames[0].data[y * W + x] += sd * add(x, y, sd);
        }
    }
    let m = merge(&frames, Some(0)).unwrap();
    (frames, m)
}

/// Mean of the merge over the 6 x 6 photosites from (`x`, `y`).
fn patch(m: &Merged, x: usize, y: usize) -> f32 {
    (0..36).map(|i| m.mosaic.data[(y + i / 6) * W + x + i % 6]).sum::<f32>() / 36.0
}

#[test]
fn the_references_darkest_noise_does_not_stay_as_a_black_dot() {
    // Where its noise happens to lie low together, all other frames differ from the reference.
    let places: Vec<(usize, usize)> = (0..20).map(|i| (30 + 36 * (i % 5), 30 + 36 * (i / 5))).collect();
    let low = |x: usize, y: usize, _: f32| if places.iter().any(|(a, b)| (*a..a + 6).contains(&x) && (*b..b + 6).contains(&y)) { -2.0 } else { 0.0 };
    let (frames, m) = dim_with(low);
    let mean = |f: &dyn Fn(usize, usize) -> f32| places.iter().map(|(x, y)| f(*x, *y)).sum::<f32>() / places.len() as f32;
    let one = mean(&|x, y| (0..36).map(|i| frames[0].data[(y + i / 6) * W + x + i % 6]).sum::<f32>() / 36.0);
    let all = mean(&|x, y| patch(&m, x, y));
    // A plain mean of the five gives 0.0015; judging each frame alone gave -0.0004.
    assert!(one < -0.0005, "the reference has no hole: {one}");
    assert!(all > 0.0003, "a hole of {all} is left, the light is 0.002, the reference {one}");
}

#[test]
fn a_small_light_only_the_reference_saw_is_kept() {
    let (frames, m) = dim_with(|x, y, _| if (90..96).contains(&x) && (90..96).contains(&y) { 12.0 } else { 0.0 });
    let one = (0..36).map(|i| frames[0].data[(90 + i / 6) * W + 90 + i % 6]).sum::<f32>() / 36.0;
    assert!(patch(&m, 90, 90) > 0.8 * one, "{} of {one}", patch(&m, 90, 90));
}

// The reference's lone photosites (`lone`).

const GROUND: f32 = 0.02;

/// Six frames of a dim ground plus `light` (frame, x, y), in units of the ground's noise,
/// from a tripod or held by hand.
fn night(cfa: Cfa, by_hand: bool, light: impl Fn(usize, f32, f32) -> f32) -> Vec<Mosaic> {
    let sd = (NOISE * GROUND + 1e-6f32).sqrt();
    let shift = |i: usize| if by_hand { SHIFTS[i] } else { [0.0; 2] };
    // A light is grey: it stands in the RAW as the white balance will undo it.
    let grey = [0.5, 1.0, 1.0 / 1.5];
    (0..6).map(|i| frame(cfa, 60 + i as u64, shift(i), |x, y, c| 5.0 * GROUND * scene(x, y, 1) + sd * grey[c] * light(i, x, y))).collect()
}

/// Which photosites of the reference were left out.
fn left_out(frames: &[Mosaic]) -> Vec<usize> {
    let b = Burst::new(frames, Some(0)).unwrap();
    assert!(b.merged.report.frames[1..].iter().all(|u| matches!(u, Used::Merged(_))), "{:?}", b.merged.report);
    (0..W * H).filter(|p| b.clean.data[*p] != frames[0].data[*p]).collect()
}

/// A point of light through a lens, `fwhm` photosites wide, with 1 in all.
fn point(dx: f32, dy: f32, fwhm: f32) -> f32 {
    // A photosite gathers over its whole width.
    let over = |d: f32| (0..8).map(|i| (-4.0 * std::f32::consts::LN_2 * ((d + (i as f32 - 3.5) / 8.0) / fwhm).powi(2)).exp()).sum::<f32>() / 8.0;
    over(dx) * over(dy) * 4.0 * std::f32::consts::LN_2 / (std::f32::consts::PI * fwhm * fwhm)
}

/// 42 places, each a little otherwise between the photosites.
fn places() -> Vec<[f32; 2]> {
    (0..42).map(|i| [20.0 + 30.0 * (i % 7) as f32 + 0.37 * i as f32 % 1.0, 16.0 + 30.0 * (i / 7) as f32 + 0.71 * i as f32 % 1.0]).collect()
}

fn near(p: usize, [x, y]: [f32; 2], r: f32) -> bool {
    ((p % W) as f32 - x).abs() <= r && ((p / W) as f32 - y).abs() <= r
}

#[test]
fn a_photosite_that_flickers_in_the_reference_leaves_no_dot() {
    for (cfa, by_hand) in [(BAYER, false), (BAYER, true), (XTRANS, false), (XTRANS, true)] {
        let mut frames = night(cfa, by_hand, |_, _, _| 0.0);
        let sd = (NOISE * GROUND + 1e-6f32).sqrt();
        let quiet = merge(&frames, Some(0)).unwrap();
        let spikes: Vec<usize> = places().iter().map(|p| p[1] as usize * W + p[0] as usize).collect();
        spikes.iter().for_each(|p| frames[0].data[*p] += 12.0 * sd);
        let left = |lone: f32| {
            let m = merge_with(&frames, Some(0), &Tuning { lone, ..Tuning::default() }, &mut Lab::default()).unwrap().merged;
            spikes.iter().filter(|p| m.mosaic.data[**p] > quiet.mosaic.data[**p] + 3.0 * sd).count()
        };
        let (with, without) = (left(5.0), left(0.0));
        assert!(2 * without > spikes.len() && 5 * with < spikes.len(), "{cfa:?} by hand {by_hand}: {with} dots, {without} without");
    }
}

#[test]
fn noise_alone_is_not_left_out() {
    for cfa in [BAYER, XTRANS] {
        let n = left_out(&night(cfa, true, |_, _, _| 0.0)).len();
        assert!(n < 3, "{cfa:?}: {n} photosites");
    }
}

#[test]
fn a_light_only_the_reference_saw_is_not_taken_for_a_flicker() {
    let lights = places();
    for (cfa, by_hand) in [(BAYER, false), (XTRANS, true)] {
        let lost = |light: &dyn Fn(f32, f32) -> f32| {
            let out = left_out(&night(cfa, by_hand, |i, x, y| if i == 0 { light(x, y) } else { 0.0 }));
            lights.iter().filter(|l| out.iter().any(|p| near(*p, **l, 3.0))).count()
        };
        for height in [10.0, 40.0] {
            // Two by two photosites, nothing beside them.
            let block = |x: f32, y: f32| if lights.iter().any(|l| (0.0..2.0).contains(&(x - l[0].floor())) && (0.0..2.0).contains(&(y - l[1].floor()))) { height } else { 0.0 };
            let n = lost(&block);
            assert!(n <= 1, "{cfa:?} by hand {by_hand}: {n} of 42 blocks of {height}");
            for fwhm in [1.0, 1.5, 3.0] {
                let top = height / point(0.0, 0.0, fwhm);
                let n = lost(&|x, y| lights.iter().filter(|l| (x - l[0]).abs() < 8.0 && (y - l[1]).abs() < 8.0).map(|l| top * point(x - l[0], y - l[1], fwhm)).sum());
                assert!(n <= 2, "{cfa:?} by hand {by_hand}: {n} of 42 lights of {height}, {fwhm} wide");
            }
        }
    }
}

#[test]
fn an_edge_that_moves_is_not_taken_for_flicker() {
    for cfa in [BAYER, XTRANS] {
        // A bar five photosites wide, sharp to one photosite, further along in every frame.
        let bar = |i: usize, x: f32, y: f32| if (60.0..110.0).contains(&y) { 25.0 * (3.0 - (x + 0.3 * y - 90.0 - 6.0 * i as f32).abs()).clamp(0.0, 1.0) } else { 0.0 };
        let out = left_out(&night(cfa, true, bar));
        assert!(out.len() < 3, "{cfa:?}: {} photosites", out.len());
    }
}

#[test]
fn stars_in_every_frame_stay_as_bright() {
    let stars = places();
    for (cfa, by_hand) in [(BAYER, false), (XTRANS, true)] {
        for (fwhm, height) in [(1.0, 6.0), (1.0, 40.0), (2.0, 6.0), (3.0, 40.0)] {
            let top = height / point(0.0, 0.0, fwhm);
            let sky = |_: usize, x: f32, y: f32| stars.iter().filter(|l| (x - l[0]).abs() < 8.0 && (y - l[1]).abs() < 8.0).map(|l| top * point(x - l[0], y - l[1], fwhm)).sum::<f32>();
            let out = left_out(&night(cfa, by_hand, sky));
            let n = stars.iter().filter(|l| out.iter().any(|p| near(*p, **l, 3.0))).count();
            assert!(n <= 1, "{cfa:?} by hand {by_hand}: {n} of 42 stars of {height}, {fwhm} wide");
        }
    }
}

/// The vector code and the plain code must agree to the last bit.
#[cfg(target_arch = "x86_64")]
#[test]
fn vector_and_plain_code_give_the_same_bytes() {
    if !std::arch::is_x86_feature_detected!("avx2") {
        println!("SKIPPED: vector_and_plain_code_give_the_same_bytes — no AVX2");
        return;
    }
    for cfa in [BAYER, XTRANS] {
        let m = frame(cfa, 1, [0.0; 2], scene);
        let kernel = Kernel::new(&m.cfa, 0.8);
        let rows = Rows { data: &m.data, width: W, top: 0 };
        for i in 0..500 {
            // From well outside the picture to well inside.
            let (x, y) = (-9.0 + 0.71 * i as f32 % 258.0, -9.0 + 0.53 * i as f32 % 210.0);
            let shape = [0.2 + 0.3 * (i % 5) as f32, 0.1, 0.1 + 0.2 * (i % 7) as f32];
            let own = |k| (kernel.own::<eight::Plain>(&rows, x, y, k, shape), kernel.own::<eight::Avx>(&rows, x, y, k, shape));
            let (a, b) = own(i % 3);
            assert_eq!(a, b);
            assert_eq!(kernel.all::<eight::Plain>(&rows, x, y), kernel.all::<eight::Avx>(&rows, x, y));
        }
    }
}

/// Root-mean-square error of a developed picture against the scene, away from the border.
fn picture_error(l: &crate::Linear, wb: [f32; 3], light: impl Fn(f32, f32, usize) -> f32) -> f32 {
    let (mut s, mut n) = (0.0, 0.0);
    for y in 16..H - 16 {
        for x in 16..W - 16 {
            for c in 0..3 {
                let e = l.rgb[(y * W + x) * 3 + c] - light(x as f32, y as f32, c) * wb[c];
                s += e * e;
                n += 1.0;
            }
        }
    }
    (s / n as f32).sqrt()
}

#[test]
fn a_whole_burst_develops_closer_to_the_scene_than_its_reference() {
    for cfa in [BAYER, XTRANS] {
        let frames = burst(cfa);
        for denoise in [0.0, 1.0] {
            let o = crate::Options { denoise };
            let one = picture_error(&crate::develop(&frames[0], &o).unwrap(), frames[0].wb, scene);
            let (all, report) = crate::develop_burst(&frames, Some(0), &o).unwrap();
            let all = picture_error(&all, frames[0].wb, scene);
            assert_eq!(report.reference, 0);
            assert!(all < one, "{cfa:?} denoise {denoise}: burst {all} against single {one}");
        }
    }
}
