//! A plain file for one [`Mosaic`] or [`Linear`], so the scoring tools can hand the engine a
//! frame and read its answer without LibRaw. A development format, never shown to a user.
//!
//! Little-endian. Mosaic: `CPM1`, u32 width, u32 height, u32 pattern side (2 or 6), the
//! pattern as u32s, f32 wb×3, f32 matrix×9, f32 iso (0 = unknown), u32 name length, the camera
//! name, then f32 samples. Linear: `CPL1`, u32 width, u32 height, f32 RGB.

use crate::{Cfa, Linear, Mosaic};
use std::io::{Error, ErrorKind, Read, Result, Write};

fn bad(why: &str) -> Error {
    Error::new(ErrorKind::InvalidData, why)
}

fn u32_of(r: &mut impl Read) -> Result<u32> {
    let mut b = [0u8; 4];
    r.read_exact(&mut b)?;
    Ok(u32::from_le_bytes(b))
}

fn f32s(r: &mut impl Read, n: usize) -> Result<Vec<f32>> {
    let mut b = vec![0u8; n * 4];
    r.read_exact(&mut b)?;
    Ok(b.chunks_exact(4).map(|c| f32::from_le_bytes([c[0], c[1], c[2], c[3]])).collect())
}

fn put(w: &mut impl Write, v: &[f32]) -> Result<()> {
    let b: Vec<u8> = v.iter().flat_map(|f| f.to_le_bytes()).collect();
    w.write_all(&b)
}

pub fn read_mosaic(r: &mut impl Read) -> Result<Mosaic> {
    let mut magic = [0u8; 4];
    r.read_exact(&mut magic)?;
    if &magic != b"CPM1" {
        return Err(bad("not a mosaic dump"));
    }
    let (width, height, side) = (u32_of(r)? as usize, u32_of(r)? as usize, u32_of(r)? as usize);
    if width.checked_mul(height).is_none_or(|n| n > 1 << 30) || !(side == 2 || side == 6) {
        return Err(bad("implausible size"));
    }
    let mut p = Vec::with_capacity(side * side);
    for _ in 0..side * side {
        match u32_of(r)? {
            c @ 0..=2 => p.push(c as u8),
            _ => return Err(bad("unknown filter colour")),
        }
    }
    let cfa = if side == 2 {
        Cfa::Bayer([p[0], p[1], p[2], p[3]])
    } else {
        let mut t = [[0u8; 6]; 6];
        p.iter().enumerate().for_each(|(i, c)| t[i / 6][i % 6] = *c);
        Cfa::XTrans(t)
    };
    let wb = f32s(r, 3)?;
    let k = f32s(r, 9)?;
    let iso = f32s(r, 1)?[0];
    let mut name = vec![0u8; (u32_of(r)? as usize).min(1024)];
    r.read_exact(&mut name)?;
    Ok(Mosaic {
        width,
        height,
        data: f32s(r, width * height)?,
        cfa,
        wb: [wb[0], wb[1], wb[2]],
        cam_to_srgb: [[k[0], k[1], k[2]], [k[3], k[4], k[5]], [k[6], k[7], k[8]]],
        iso: (iso > 0.0).then_some(iso),
        camera: String::from_utf8_lossy(&name).into_owned(),
    })
}

pub fn write_mosaic(w: &mut impl Write, m: &Mosaic) -> Result<()> {
    w.write_all(b"CPM1")?;
    let side = if matches!(m.cfa, Cfa::Bayer(_)) { 2 } else { 6 };
    let mut head = vec![m.width as u32, m.height as u32, side as u32];
    head.extend((0..side * side).map(|i| m.cfa.at(i % side, i / side) as u32));
    for v in head {
        w.write_all(&v.to_le_bytes())?;
    }
    put(w, &m.wb)?;
    put(w, m.cam_to_srgb.as_flattened())?;
    put(w, &[m.iso.unwrap_or(0.0)])?;
    w.write_all(&(m.camera.len() as u32).to_le_bytes())?;
    w.write_all(m.camera.as_bytes())?;
    put(w, &m.data)
}

pub fn write_linear(w: &mut impl Write, l: &Linear) -> Result<()> {
    w.write_all(b"CPL1")?;
    w.write_all(&(l.width as u32).to_le_bytes())?;
    w.write_all(&(l.height as u32).to_le_bytes())?;
    put(w, &l.rgb)
}

pub fn read_linear(r: &mut impl Read) -> Result<Linear> {
    let mut magic = [0u8; 4];
    r.read_exact(&mut magic)?;
    if &magic != b"CPL1" {
        return Err(bad("not a linear dump"));
    }
    let (width, height) = (u32_of(r)? as usize, u32_of(r)? as usize);
    if width.checked_mul(height).is_none_or(|n| n > 1 << 30) {
        return Err(bad("implausible size"));
    }
    Ok(Linear { width, height, rgb: f32s(r, width * height * 3)? })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_mosaic_survives_the_round_trip() {
        let m = Mosaic {
            width: 16,
            height: 16,
            data: (0..256).map(|i| i as f32 / 255.0 - 0.01).collect(),
            cfa: Cfa::Bayer([1, 2, 0, 1]),
            wb: [2.1, 1.0, 1.4],
            cam_to_srgb: [[1.5, -0.4, -0.1], [-0.2, 1.4, -0.2], [0.0, -0.5, 1.5]],
            iso: Some(800.0),
            camera: "Maker Model".into(),
        };
        let mut b = Vec::new();
        write_mosaic(&mut b, &m).unwrap();
        let back = read_mosaic(&mut b.as_slice()).unwrap();
        assert_eq!((back.data, back.cfa, back.wb, back.iso, back.camera), (m.data, m.cfa, m.wb, m.iso, m.camera));
        assert_eq!(back.cam_to_srgb, m.cam_to_srgb);
    }
}
