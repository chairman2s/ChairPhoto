//! Where each point of the reference went in another frame: a coarse-to-fine search, then a
//! dense sub-pixel fit on small windows, held to the camera's own movement where the picture
//! has nothing to hold on to.

use rayon::prelude::*;

#[derive(Clone)]
pub struct Plane {
    pub w: usize,
    pub h: usize,
    pub d: Vec<f32>,
}

impl Plane {
    /// Half size. The even kernel keeps pixel centres where halving puts them.
    pub fn half(&self) -> Plane {
        let (w, h) = (self.w / 2, self.h / 2);
        const K: [f32; 4] = [0.125, 0.375, 0.375, 0.125];
        let mut d = vec![0f32; w * h];
        d.par_chunks_mut(w).enumerate().for_each(|(y, row)| {
            let mut mid = vec![0f32; self.w];
            for (k, f) in K.iter().enumerate() {
                let yy = (2 * y + k).saturating_sub(1).min(self.h - 1);
                let src = &self.d[yy * self.w..(yy + 1) * self.w];
                mid.iter_mut().zip(src).for_each(|(m, s)| *m += f * s);
            }
            for (x, o) in row.iter_mut().enumerate() {
                *o = K.iter().enumerate().map(|(k, f)| f * mid[(2 * x + k).saturating_sub(1).min(self.w - 1)]).sum();
            }
        });
        Plane { w, h, d }
    }
}

/// Keys cubic weights for a fraction `t` of the way from sample 1 to sample 2 of four.
#[inline]
pub fn cubic(t: f32) -> [f32; 4] {
    const A: f32 = -0.5;
    let near = |x: f32| ((A + 2.0) * x - (A + 3.0)) * x * x + 1.0;
    let far = |x: f32| ((A * x - 5.0 * A) * x + 8.0 * A) * x - 4.0 * A;
    [far(1.0 + t), near(t), near(1.0 - t), far(2.0 - t)]
}

/// Displacements at the centres of square cells of `STEP` pixels, linear in between.
#[derive(Clone)]
pub struct Flow {
    pub gw: usize,
    pub gh: usize,
    pub d: Vec<[f32; 2]>,
}

pub const STEP: usize = 8;

/// The node before `v` of `n`, and how far `v` lies towards the next.
#[inline(always)]
fn cell(v: f32, n: usize) -> (usize, f32) {
    let v = ((v + 0.5) / STEP as f32 - 0.5).max(0.0).min((n - 1) as f32);
    let i = v as usize;
    (i, v - i as f32)
}

/// One row of a [`Flow`].
pub struct Along(Vec<[f32; 2]>);

impl Along {
    #[inline(always)]
    pub fn at(&self, x: f32) -> [f32; 2] {
        let (i, f) = cell(x, self.0.len() - 1);
        let (a, b) = (self.0[i], self.0[i + 1]);
        [a[0] + (b[0] - a[0]) * f, a[1] + (b[1] - a[1]) * f]
    }

    /// The least and the most this row moves down.
    pub fn down(&self) -> (f32, f32) {
        self.0.iter().fold((f32::MAX, f32::MIN), |(lo, hi), d| (lo.min(d[1]), hi.max(d[1])))
    }
}

impl Flow {
    pub fn new(w: usize, h: usize, d: [f32; 2]) -> Flow {
        let (gw, gh) = (w.div_ceil(STEP).max(1), h.div_ceil(STEP).max(1));
        Flow { gw, gh, d: vec![d; gw * gh] }
    }

    /// The displacements along row `y` of the flow's own level.
    pub fn row(&self, y: f32) -> Along {
        let (j, f) = cell(y, self.gh);
        let below = if j + 1 < self.gh { self.gw } else { 0 };
        let a = &self.d[j * self.gw..][..self.gw];
        let b = &self.d[j * self.gw + below..][..self.gw];
        let mix = |(a, b): (&[f32; 2], &[f32; 2])| [a[0] + (b[0] - a[0]) * f, a[1] + (b[1] - a[1]) * f];
        let mut d: Vec<[f32; 2]> = a.iter().zip(b).map(mix).collect();
        // A second node even in the narrowest picture, so `at` never has to ask.
        d.push(d[d.len() - 1]);
        Along(d)
    }

    /// The displacement at pixel `(x, y)` of the flow's own level.
    pub fn at(&self, x: f32, y: f32) -> [f32; 2] {
        self.row(y).at(x)
    }

    /// The way back: where a pixel of the other frame lies in the reference.
    pub fn turned(&self) -> Flow {
        let c = |v: usize| v as f32 * STEP as f32 + STEP as f32 / 2.0 - 0.5;
        let back = |p: usize| {
            let (x, y) = (c(p % self.gw), c(p / self.gw));
            // Movement changes slowly from place to place, so this settles at once.
            (0..4).fold([0f32; 2], |d, _| self.at(x + d[0], y + d[1]).map(|v| -v))
        };
        Flow { gw: self.gw, gh: self.gh, d: (0..self.d.len()).into_par_iter().with_min_len(1024).map(back).collect() }
    }

    /// The same movement on a level twice as large.
    fn up(&self, w: usize, h: usize) -> Flow {
        let mut f = Flow::new(w, h, [0.0; 2]);
        let c = |v: usize| (v as f32 * STEP as f32 + STEP as f32 / 2.0) / 2.0 - 0.5;
        for j in 0..f.gh {
            let along = self.row(c(j));
            for i in 0..f.gw {
                f.d[j * f.gw + i] = along.at(c(i)).map(|v| v * 2.0);
            }
        }
        f
    }
}

/// `m` sampled where the flow says, NaN outside the frame.
pub fn warp(m: &Plane, flow: &Flow) -> Plane {
    let mut d = vec![f32::NAN; m.w * m.h];
    d.par_chunks_mut(m.w).enumerate().for_each(|(y, row)| {
        let along = flow.row(y as f32);
        for (x, o) in row.iter_mut().enumerate() {
            let [u, v] = along.at(x as f32);
            *o = sample(m, x as f32 + u, y as f32 + v);
        }
    });
    Plane { w: m.w, h: m.h, d }
}

/// Bicubic sample, NaN outside the picture.
#[inline]
pub fn sample(m: &Plane, x: f32, y: f32) -> f32 {
    if !(x >= 0.0 && y >= 0.0 && x <= (m.w - 1) as f32 && y <= (m.h - 1) as f32) {
        return f32::NAN;
    }
    let (i, j) = (x as usize, y as usize);
    let (kx, ky) = (cubic(x - i as f32), cubic(y - j as f32));
    let mut s = 0.0;
    if i >= 1 && j >= 1 && i + 2 < m.w && j + 2 < m.h {
        for (b, fy) in ky.iter().enumerate() {
            let r = &m.d[(j + b - 1) * m.w + i - 1..][..4];
            s += fy * (r[0] * kx[0] + r[1] * kx[1] + r[2] * kx[2] + r[3] * kx[3]);
        }
    } else {
        for (b, fy) in ky.iter().enumerate() {
            let yy = (j + b).saturating_sub(1).min(m.h - 1);
            for (a, fx) in kx.iter().enumerate() {
                s += fy * fx * m.d[yy * m.w + (i + a).saturating_sub(1).min(m.w - 1)];
            }
        }
    }
    s
}

/// The levels of one frame, finest first. The guide has unit noise at level 0.
pub fn pyramid(p: Plane) -> Vec<Plane> {
    let mut v = vec![p];
    while v[v.len() - 1].w.max(v[v.len() - 1].h) > 140 && v[v.len() - 1].w.min(v[v.len() - 1].h) >= 32 {
        let n = v[v.len() - 1].half();
        v.push(n);
    }
    v
}

/// Whole-pixel shift between two small pictures, up to a third of the frame, by the best
/// normalised correlation over the overlap; and that correlation.
pub fn shift(r: &Plane, m: &Plane) -> ([f32; 2], f32) {
    let (w, h) = (r.w as isize, r.h as isize);
    let (sx, sy) = (w / 3, h / 3);
    let score = |dx: isize, dy: isize| -> f64 {
        let mut s = [0f64; 6];
        for y in 0.max(-dy)..h.min(h - dy) {
            let (a, n) = (0.max(-dx), (w.min(w - dx) - 0.max(-dx)) as usize);
            let p = &r.d[(y * w + a) as usize..][..n];
            let q = &m.d[((y + dy) * w + a + dx) as usize..][..n];
            for (p, q) in p.iter().zip(q) {
                let (p, q) = (*p as f64, *q as f64);
                s = [s[0] + 1.0, s[1] + p, s[2] + q, s[3] + p * p, s[4] + q * q, s[5] + p * q];
            }
        }
        let c = s[5] - s[1] * s[2] / s[0];
        let v = (s[3] - s[1] * s[1] / s[0]) * (s[4] - s[2] * s[2] / s[0]);
        c / v.max(1e-12).sqrt()
    };
    let rows: Vec<(f64, isize, isize)> = (-sy..=sy)
        .into_par_iter()
        .map(|dy| (-sx..=sx).map(|dx| (score(dx, dy), dx, dy)).max_by(|a, b| a.0.total_cmp(&b.0)).unwrap())
        .collect();
    let b = rows.iter().max_by(|a, b| a.0.total_cmp(&b.0)).unwrap();
    ([b.1 as f32, b.2 as f32], b.0 as f32)
}

/// Normal equations of one cell: gxx, gxy, gyy, gx·e, gy·e.
type Cell = [f32; 5];

fn cells(r: &Plane, m: &Plane) -> Vec<Cell> {
    let (w, h) = (r.w, r.h);
    let (gw, gh) = (w.div_ceil(STEP), h.div_ceil(STEP));
    let mut out = vec![[0f32; 5]; gw * gh];
    out.par_chunks_mut(gw).enumerate().for_each(|(j, row)| {
        for (i, cell) in row.iter_mut().enumerate() {
            let (x0, x1) = ((i * STEP).max(1), ((i + 1) * STEP).min(w - 1));
            let (y0, y1) = ((j * STEP).max(1), ((j + 1) * STEP).min(h - 1));
            let (mut s, mut n) = (0f32, 0f32);
            for y in y0..y1 {
                for x in x0..x1 {
                    let e = r.d[y * w + x] - m.d[y * w + x];
                    if e.is_finite() {
                        s += e * e;
                        n += 1.0;
                    }
                }
            }
            if n < 8.0 {
                continue;
            }
            // Errors far above the cell's own are something moving through it.
            let soft = 1.0 / (2.0 * s / n + 1.0);
            for y in y0..y1 {
                for x in x0..x1 {
                    let p = y * w + x;
                    let e = r.d[p] - m.d[p];
                    let g = |a: usize, b: usize| 0.25 * (r.d[a] - r.d[b] + m.d[a] - m.d[b]);
                    let (gx, gy) = (g(p + 1, p - 1), g(p + w, p - w));
                    if !(e.is_finite() && gx.is_finite() && gy.is_finite()) {
                        continue;
                    }
                    let k = 1.0 / (1.0 + e * e * soft);
                    let v = [gx * gx, gx * gy, gy * gy, gx * e, gy * e];
                    cell.iter_mut().zip(v).for_each(|(c, v)| *c += k * v);
                }
            }
        }
    });
    out
}

/// Spread each cell over its neighbours, so a window is about 24 pixels wide with soft edges.
fn spread(c: &[Cell], gw: usize, gh: usize) -> Vec<Cell> {
    let pass = |c: &[Cell], dx: isize, dy: isize| -> Vec<Cell> {
        (0..gw * gh)
            .into_par_iter()
            .with_min_len(1024)
            .map(|p| {
                let (x, y) = ((p % gw) as isize, (p / gw) as isize);
                let mut o = [0f32; 5];
                for (k, f) in [(-1, 0.25f32), (0, 0.5), (1, 0.25)] {
                    let (xx, yy) = (x + k * dx, y + k * dy);
                    if xx >= 0 && yy >= 0 && xx < gw as isize && yy < gh as isize {
                        let s = &c[yy as usize * gw + xx as usize];
                        o.iter_mut().zip(s).for_each(|(o, s)| *o += f * s);
                    }
                }
                o
            })
            .collect()
    };
    pass(&pass(c, 1, 0), 0, 1)
}

/// The camera's movement over the whole frame: a quadratic in x and y (rotation, zoom,
/// perspective, rolling shutter), fitted to the cells that hold structure and refitted
/// without the ones that disagree.
fn camera(flow: &Flow, trust: &[f32], full: bool) -> Flow {
    let n = if full { 6 } else { 3 };
    let basis = |p: usize| -> [f64; 6] {
        let x = (p % flow.gw) as f64 / flow.gw as f64 * 2.0 - 1.0;
        let y = (p / flow.gw) as f64 / flow.gw as f64 * 2.0 - flow.gh as f64 / flow.gw as f64;
        if full { [1.0, x, y, x * x, x * y, y * y] } else { [1.0, x, y, 0.0, 0.0, 0.0] }
    };
    let mut keep: Vec<f64> = trust.iter().map(|t| *t as f64).collect();
    let mut k = [[0f64; 6]; 2];
    for _ in 0..8 {
        // Row by row, added up in order: the same digits for any number of threads.
        let rows: Vec<Sums> = keep
            .par_chunks(flow.gw)
            .enumerate()
            .map(|(y, keep)| {
                let (mut a, mut b) = ([[0f64; 6]; 6], [[0f64; 6]; 2]);
                for (x, w) in keep.iter().enumerate() {
                    let p = y * flow.gw + x;
                    let f = basis(p);
                    for i in 0..n {
                        for j in 0..n {
                            a[i][j] += w * f[i] * f[j];
                        }
                        b[0][i] += w * f[i] * flow.d[p][0] as f64;
                        b[1][i] += w * f[i] * flow.d[p][1] as f64;
                    }
                }
                (a, b)
            })
            .collect();
        let (mut a, mut b) = ([[0f64; 6]; 6], [[0f64; 6]; 2]);
        for (ra, rb) in rows {
            a.as_flattened_mut().iter_mut().zip(ra.as_flattened()).for_each(|(a, r)| *a += r);
            b.as_flattened_mut().iter_mut().zip(rb.as_flattened()).for_each(|(b, r)| *b += r);
        }
        // A touch of ridge keeps empty frames solvable without moving a real fit.
        let t = a[0][0].max(1e-6) * 1e-5;
        for (i, r) in a.iter_mut().enumerate() {
            r[i] += if i < n { t } else { 1.0 };
        }
        k = b.map(|b| solve(a, b));
        let e: Vec<f64> = (0..keep.len())
            .into_par_iter()
            .with_min_len(1024)
            .map(|p| {
                let f = basis(p);
                (0..2)
                    .map(|c| (f.iter().zip(&k[c]).map(|(f, k)| f * k).sum::<f64>() - flow.d[p][c] as f64).powi(2))
                    .sum()
            })
            .collect();
        let mut m: Vec<(f64, f64)> = e.iter().zip(trust).map(|(e, t)| (*e, *t as f64)).collect();
        m.par_sort_by(|a, b| a.0.total_cmp(&b.0));
        let (all, mut half) = (trust.iter().map(|t| *t as f64).sum::<f64>(), 0.0);
        let mid = m
            .iter()
            .find(|v| {
                half += v.1;
                half >= all / 2.0
            })
            .map_or(0.0, |v| v.0);
        keep = e.iter().zip(trust).map(|(e, t)| *t as f64 / (1.0 + e / (2.0 * mid + 1e-3)).powi(2)).collect();
    }
    let d = (0..flow.d.len())
        .into_par_iter()
        .with_min_len(1024)
        .map(|p| {
            let f = basis(p);
            k.map(|k| f.iter().zip(&k).map(|(f, k)| f * k).sum::<f64>() as f32)
        })
        .collect();
    Flow { gw: flow.gw, gh: flow.gh, d }
}

/// Normal equations of the camera's movement: the matrix, and one right side per direction.
type Sums = ([[f64; 6]; 6], [[f64; 6]; 2]);

fn solve(mut a: [[f64; 6]; 6], mut b: [f64; 6]) -> [f64; 6] {
    for i in 0..6 {
        let p = (i..6).max_by(|x, y| a[*x][i].abs().total_cmp(&a[*y][i].abs())).unwrap();
        a.swap(i, p);
        b.swap(i, p);
        if a[i][i].abs() < 1e-30 {
            return [0.0; 6];
        }
        for r in i + 1..6 {
            let f = a[r][i] / a[i][i];
            for c in i..6 {
                a[r][c] -= f * a[i][c];
            }
            b[r] -= f * b[i];
        }
    }
    for i in (0..6).rev() {
        for c in i + 1..6 {
            b[i] -= a[i][c] * b[c];
        }
        b[i] /= a[i][i];
    }
    b
}

/// Movement from `r` to `m` (levels finest first), in pixels of level 0, starting from the
/// coarsest level's `shift`.
pub fn align(r: &[Plane], m: &[Plane], shift: [f32; 2]) -> Flow {
    let top = r.len() - 1;
    let mut flow = Flow::new(r[top].w, r[top].h, shift);
    let mut global = flow.clone();
    for l in (0..=top).rev() {
        let (r, m) = (&r[l], &m[l]);
        if l < top {
            flow = flow.up(r.w, r.h);
            global = global.up(r.w, r.h);
        }
        let rounds = if l == 0 { 3 } else { 5 };
        for _ in 0..rounds {
            let c = spread(&cells(r, &warp(m, &flow)), flow.gw, flow.gh);
            // Below this much structure the cell follows the camera instead of its own noise.
            const HOLD: f32 = 6.0;
            let mut trust = Vec::with_capacity(c.len());
            for (p, c) in c.iter().enumerate() {
                let [a, b, d, u, v] = *c;
                let (gx, gy) = (global.d[p][0] - flow.d[p][0], global.d[p][1] - flow.d[p][1]);
                let (a1, d1, u1, v1) = (a + HOLD, d + HOLD, u + HOLD * gx, v + HOLD * gy);
                let det = a1 * d1 - b * b;
                let step = |s: f32| (s / det).clamp(-1.5, 1.5);
                flow.d[p][0] += step(d1 * u1 - b * v1);
                flow.d[p][1] += step(a1 * v1 - b * u1);
                let small = 0.5 * (a + d - ((a - d).powi(2) + 4.0 * b * b).sqrt());
                trust.push((small / (small + 40.0)).max(0.0) + 1e-6);
            }
            global = camera(&flow, &trust, flow.gw >= 12);
        }
    }
    flow
}
