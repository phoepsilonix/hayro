//! Pass-through of JPEG (DCT) images.
//!
//! The interpreter decodes every image, so writing the decoded pixels as PNG makes the SVG much
//! larger than the PDF (a photo stored as a JPEG becomes several times bigger as a PNG). When the
//! image stream is a plain JPEG that every SVG viewer shows exactly like the PDF would, the
//! original bytes are written as they are, without being decoded and encoded again.
//!
//! This is only done when it cannot change how the image looks:
//! - `DCTDecode` is the last filter and the filters before it are plain data filters (Canva, for
//!   example, stores its JPEGs inside a `FlateDecode` stream), and there is no `ColorTransform`
//!   in the decode parameters,
//! - the JPEG is a baseline, extended-sequential or progressive 8-bit image with 1 or 3
//!   components (no CMYK / YCCK, no 12 bit, no arithmetic coding, no lossless),
//! - the color space is `DeviceGray`, `DeviceRGB` or an sRGB `ICCBased` (an SVG viewer assumes
//!   sRGB; other profiles need a color conversion, which only the decoder does),
//! - there is no `Decode` array (other than the identity) and no color key `Mask`,
//! - the stored size is the size of the image dictionary.

use hayro_interpret::RasterImage;
use hayro_interpret::hayro_syntax::object::dict::keys::{
    BITS_PER_COMPONENT, COLOR_TRANSFORM, COLORSPACE, CS, DECODE, DECODE_PARMS, MASK,
};
use hayro_interpret::hayro_syntax::object::{Array, Dict, Object, Stream};

/// The original bytes of a JPEG image that can be written to the SVG as they are.
pub(crate) struct Jpeg {
    pub(crate) data: Vec<u8>,
}

/// Return the JPEG bytes of `raster` if it can be written without decoding it.
pub(crate) fn passthrough(raster: &RasterImage<'_>) -> Option<Jpeg> {
    let stream = raster.stream();
    let dict = stream.dict();

    if has_color_transform(dict) {
        return None;
    }
    if dict
        .get::<u32>(BITS_PER_COMPONENT)
        .is_some_and(|bpc| bpc != 8)
    {
        return None;
    }
    // A color key mask (an array) is applied to the decoded samples.
    if dict.get::<Array<'_>>(MASK).is_some() {
        return None;
    }
    if !is_identity_decode(dict) {
        return None;
    }
    let components = color_space_components(dict)?;

    let data = stream.dct_data()?;
    let info = scan(&data)?;
    if info.components != components
        || info.width != raster.width()
        || info.height != raster.height()
    {
        return None;
    }

    Some(Jpeg {
        data: data.into_owned(),
    })
}

fn has_color_transform(dict: &Dict<'_>) -> bool {
    let params = dict.get::<Object<'_>>(DECODE_PARMS);
    match params {
        Some(Object::Dict(d)) => d.contains_key(COLOR_TRANSFORM),
        Some(Object::Array(a)) => a
            .iter::<Object<'_>>()
            .any(|o| matches!(o, Object::Dict(d) if d.contains_key(COLOR_TRANSFORM))),
        _ => false,
    }
}

fn is_identity_decode(dict: &Dict<'_>) -> bool {
    let Some(decode) = dict.get::<Array<'_>>(DECODE) else {
        return true;
    };
    decode
        .iter::<f32>()
        .enumerate()
        .all(|(i, v)| v == if i % 2 == 0 { 0.0 } else { 1.0 })
}

/// The number of components of the color space, if it is one that needs no conversion.
fn color_space_components(dict: &Dict<'_>) -> Option<u8> {
    let cs = dict
        .get::<Object<'_>>(COLORSPACE)
        .or_else(|| dict.get::<Object<'_>>(CS))?;

    match cs {
        Object::Name(n) => match &*n {
            b"DeviceGray" | b"G" => Some(1),
            b"DeviceRGB" | b"RGB" => Some(3),
            _ => None,
        },
        Object::Array(a) => {
            let mut items = a.flex_iter();
            let kind = items.next::<hayro_interpret::hayro_syntax::object::Name<'_>>()?;
            if &*kind != b"ICCBased" {
                return None;
            }
            let profile = items.next::<Stream<'_>>()?;
            // Only sRGB: an SVG viewer shows an untagged JPEG as sRGB.
            let n = profile.dict().get::<u32>(b"N")?;
            if n != 3 {
                return None;
            }
            let icc = profile.decoded().ok()?;
            is_srgb_profile(&icc).then_some(3)
        }
        _ => None,
    }
}

/// Whether an ICC profile describes sRGB: an RGB matrix/TRC profile whose primaries are the
/// sRGB primaries (adapted to D50) and whose tone curves are the sRGB curve. This is decided by
/// the values, not by the name: profiles made by Skia (Canva, Chrome), by Windows and by HP all
/// describe the same colors, with different names.
fn is_srgb_profile(icc: &[u8]) -> bool {
    is_srgb_profile_inner(icc).unwrap_or(false)
}

fn be16(b: &[u8], i: usize) -> Option<u16> {
    Some(u16::from_be_bytes(
        b.get(i..i.checked_add(2)?)?.try_into().ok()?,
    ))
}

fn be32(b: &[u8], i: usize) -> Option<u32> {
    Some(u32::from_be_bytes(
        b.get(i..i.checked_add(4)?)?.try_into().ok()?,
    ))
}

/// s15Fixed16Number
fn s15(b: &[u8], i: usize) -> Option<f64> {
    Some(f64::from(be32(b, i)? as i32) / 65536.0)
}

fn find_tag<'a>(icc: &'a [u8], sig: &[u8; 4]) -> Option<&'a [u8]> {
    let count = usize::try_from(be32(icc, 128)?).ok()?.min(128);
    for k in 0..count {
        let e = 132 + 12 * k;
        if icc.get(e..e + 4)? == sig {
            let off = usize::try_from(be32(icc, e + 4)?).ok()?;
            let len = usize::try_from(be32(icc, e + 8)?).ok()?;
            return icc.get(off..off.checked_add(len)?);
        }
    }
    None
}

fn is_srgb_profile_inner(icc: &[u8]) -> Option<bool> {
    // Header: data color space "RGB ", PCS "XYZ ".
    if icc.get(16..20)? != b"RGB " || icc.get(20..24)? != b"XYZ " {
        return Some(false);
    }

    // sRGB primaries, adapted to D50.
    const PRIMARIES: [(&[u8; 4], [f64; 3]); 3] = [
        (b"rXYZ", [0.4360, 0.2225, 0.0139]),
        (b"gXYZ", [0.3851, 0.7169, 0.0971]),
        (b"bXYZ", [0.1431, 0.0606, 0.7141]),
    ];
    for (sig, expected) in PRIMARIES {
        let tag = find_tag(icc, sig)?;
        if tag.get(0..4)? != b"XYZ " {
            return Some(false);
        }
        for (k, e) in expected.iter().enumerate() {
            if (s15(tag, 8 + 4 * k)? - e).abs() > 0.003 {
                return Some(false);
            }
        }
    }

    for sig in [b"rTRC", b"gTRC", b"bTRC"] {
        if !is_srgb_curve(find_tag(icc, sig)?)? {
            return Some(false);
        }
    }
    Some(true)
}

fn srgb_eotf(x: f64) -> f64 {
    if x <= 0.04045 {
        x / 12.92
    } else {
        ((x + 0.055) / 1.055).powf(2.4)
    }
}

/// Whether a tone reproduction curve tag (`curv` or `para`) is the sRGB curve (within 0.005).
fn is_srgb_curve(tag: &[u8]) -> Option<bool> {
    const POINTS: usize = 33;
    let matches = |f: &dyn Fn(f64) -> f64| {
        (0..POINTS).all(|i| {
            let x = i as f64 / (POINTS - 1) as f64;
            (f(x) - srgb_eotf(x)).abs() <= 0.005
        })
    };

    match tag.get(0..4)? {
        b"curv" => {
            let n = usize::try_from(be32(tag, 8)?).ok()?;
            // A table with enough points. A single gamma value (also 2.2) is not the sRGB curve.
            if n < 64 {
                return Some(false);
            }
            let table = (0..n)
                .map(|i| be16(tag, 12 + 2 * i).map(|v| f64::from(v) / 65535.0))
                .collect::<Option<Vec<_>>>()?;
            Some(matches(&|x| {
                let pos = x * (n - 1) as f64;
                let i = (pos.floor() as usize).min(n - 1);
                let j = (i + 1).min(n - 1);
                table[i] + (table[j] - table[i]) * (pos - i as f64)
            }))
        }
        b"para" => {
            let kind = be16(tag, 8)?;
            let count = [1, 3, 4, 5, 7].get(usize::from(kind)).copied()?;
            let p = (0..count)
                .map(|i| s15(tag, 12 + 4 * i))
                .collect::<Option<Vec<_>>>()?;
            let (g, a, b) = (p[0], *p.get(1)?, *p.get(2)?);
            let (c, d, e, f) = (
                p.get(3).copied().unwrap_or(0.0),
                p.get(4).copied().unwrap_or(0.0),
                p.get(5).copied().unwrap_or(0.0),
                p.get(6).copied().unwrap_or(0.0),
            );
            Some(matches(&|x| match kind {
                1 if x >= -b / a => (a * x + b).max(0.0).powf(g),
                1 => 0.0,
                2 if x >= -b / a => (a * x + b).max(0.0).powf(g) + c,
                2 => c,
                3 if x >= d => (a * x + b).max(0.0).powf(g),
                3 => c * x,
                _ if x >= d => (a * x + b).max(0.0).powf(g) + e,
                _ => c * x + f,
            }))
        }
        _ => Some(false),
    }
}

struct JpegInfo {
    width: u32,
    height: u32,
    components: u8,
}

/// Read the frame header. Return `None` for anything a viewer might show differently.
fn scan(data: &[u8]) -> Option<JpegInfo> {
    if !data.starts_with(&[0xFF, 0xD8]) {
        return None;
    }
    let mut i = 2_usize;
    while i + 4 <= data.len() {
        if data[i] != 0xFF {
            return None;
        }
        let marker = data[i + 1];
        if marker == 0xFF {
            i += 1; // fill byte
            continue;
        }
        if marker == 0x01 || (0xD0..=0xD8).contains(&marker) {
            i += 2;
            continue;
        }
        if marker == 0xD9 || marker == 0xDA {
            return None; // end of image / start of scan before a frame header
        }
        let len = usize::from(u16::from_be_bytes([data[i + 2], data[i + 3]]));
        if len < 2 || i + 2 + len > data.len() {
            return None;
        }
        let seg = &data[i + 4..i + 2 + len];
        if (0xC0..=0xCF).contains(&marker) && !matches!(marker, 0xC4 | 0xC8 | 0xCC) {
            // SOF0 (baseline), SOF1 (extended sequential), SOF2 (progressive) only.
            if !matches!(marker, 0xC0..=0xC2) || seg.len() < 6 || seg[0] != 8 {
                return None;
            }
            let height = u32::from(u16::from_be_bytes([seg[1], seg[2]]));
            let width = u32::from(u16::from_be_bytes([seg[3], seg[4]]));
            let components = seg[5];
            if width == 0 || height == 0 || !matches!(components, 1 | 3) {
                return None;
            }
            return Some(JpegInfo {
                width,
                height,
                components,
            });
        }
        i += 2 + len;
    }
    None
}

#[cfg(test)]
mod tests {
    use super::{is_srgb_profile, scan};

    /// A minimal JPEG header: SOI, `SOFn` with the given parameters.
    fn header(sof: u8, precision: u8, w: u16, h: u16, comps: u8) -> Vec<u8> {
        let mut v = vec![0xFF, 0xD8, 0xFF, 0xE0, 0, 4, 0, 0];
        v.extend_from_slice(&[0xFF, sof]);
        let len = 8 + 3 * u16::from(comps);
        v.extend_from_slice(&len.to_be_bytes());
        v.push(precision);
        v.extend_from_slice(&h.to_be_bytes());
        v.extend_from_slice(&w.to_be_bytes());
        v.push(comps);
        v.extend(std::iter::repeat_n(0_u8, 3 * usize::from(comps)));
        v
    }

    #[test]
    fn accepts_baseline_progressive_gray_and_rgb() {
        for sof in [0xC0, 0xC1, 0xC2] {
            let i = scan(&header(sof, 8, 640, 480, 3)).unwrap();
            assert_eq!((i.width, i.height, i.components), (640, 480, 3));
        }
        assert_eq!(scan(&header(0xC0, 8, 10, 20, 1)).unwrap().components, 1);
    }

    #[test]
    fn rejects_what_a_viewer_could_show_differently() {
        assert!(scan(&header(0xC0, 8, 10, 10, 4)).is_none()); // CMYK / YCCK
        assert!(scan(&header(0xC0, 12, 10, 10, 3)).is_none()); // 12 bit
        assert!(scan(&header(0xC3, 8, 10, 10, 3)).is_none()); // lossless
        assert!(scan(&header(0xC9, 8, 10, 10, 3)).is_none()); // arithmetic
        assert!(scan(&header(0xC0, 8, 0, 10, 3)).is_none()); // empty
        assert!(scan(b"not a jpeg").is_none());
        assert!(scan(&[0xFF, 0xD8, 0xFF]).is_none());
    }

    fn s15_bytes(v: f64) -> [u8; 4] {
        ((v * 65536.0).round() as i32).to_be_bytes()
    }

    /// A matrix/TRC RGB profile with the given primaries (r, g, b) and curve tags.
    fn profile(primaries: [[f64; 3]; 3], curve: &[u8]) -> Vec<u8> {
        let mut tags: Vec<(&[u8; 4], Vec<u8>)> = Vec::new();
        for (sig, p) in [b"rXYZ", b"gXYZ", b"bXYZ"].into_iter().zip(primaries) {
            let mut t = b"XYZ \0\0\0\0".to_vec();
            for v in p {
                t.extend_from_slice(&s15_bytes(v));
            }
            tags.push((sig, t));
        }
        for sig in [b"rTRC", b"gTRC", b"bTRC"] {
            tags.push((sig, curve.to_vec()));
        }
        let mut icc = vec![0_u8; 128];
        icc[16..20].copy_from_slice(b"RGB ");
        icc[20..24].copy_from_slice(b"XYZ ");
        icc.extend_from_slice(&(tags.len() as u32).to_be_bytes());
        let mut offset = 128 + 4 + 12 * tags.len();
        let mut body = Vec::new();
        for (sig, t) in &tags {
            icc.extend_from_slice(*sig);
            icc.extend_from_slice(&(offset as u32).to_be_bytes());
            icc.extend_from_slice(&(t.len() as u32).to_be_bytes());
            offset += t.len();
            body.extend_from_slice(t);
        }
        icc.extend_from_slice(&body);
        icc
    }

    const SRGB: [[f64; 3]; 3] = [
        [0.4360, 0.2225, 0.0139],
        [0.3851, 0.7169, 0.0971],
        [0.1431, 0.0606, 0.7141],
    ];

    /// `para` type 3 (as in profiles made by Skia): the sRGB curve.
    fn para_srgb() -> Vec<u8> {
        let mut t = b"para\0\0\0\0".to_vec();
        t.extend_from_slice(&3_u16.to_be_bytes());
        t.extend_from_slice(&[0, 0]);
        for v in [2.4, 1.0 / 1.055, 0.055 / 1.055, 1.0 / 12.92, 0.04045] {
            t.extend_from_slice(&s15_bytes(v));
        }
        t
    }

    /// A `curv` table with `n` entries.
    fn curv(n: usize, f: impl Fn(f64) -> f64) -> Vec<u8> {
        let mut t = b"curv\0\0\0\0".to_vec();
        t.extend_from_slice(&(n as u32).to_be_bytes());
        for i in 0..n {
            let v = f(i as f64 / (n - 1) as f64).clamp(0.0, 1.0);
            t.extend_from_slice(&((v * 65535.0).round() as u16).to_be_bytes());
        }
        t
    }

    fn eotf(x: f64) -> f64 {
        if x <= 0.04045 {
            x / 12.92
        } else {
            ((x + 0.055) / 1.055).powf(2.4)
        }
    }

    #[test]
    fn recognizes_srgb_profiles_by_their_values() {
        assert!(is_srgb_profile(&profile(SRGB, &para_srgb())));
        assert!(is_srgb_profile(&profile(SRGB, &curv(1024, eotf))));
    }

    #[test]
    fn rejects_other_profiles() {
        // Adobe RGB (1998) primaries.
        let adobe = [
            [0.6097, 0.3111, 0.0195],
            [0.2053, 0.6257, 0.0609],
            [0.1492, 0.0632, 0.7446],
        ];
        assert!(!is_srgb_profile(&profile(adobe, &para_srgb())));
        // sRGB primaries with gamma 1.8, a single gamma value, and a linear curve.
        assert!(!is_srgb_profile(&profile(
            SRGB,
            &curv(1024, |x| x.powf(1.8))
        )));
        let mut gamma22 = b"curv\0\0\0\0".to_vec();
        gamma22.extend_from_slice(&1_u32.to_be_bytes());
        gamma22.extend_from_slice(&((2.2_f64 * 256.0) as u16).to_be_bytes());
        assert!(!is_srgb_profile(&profile(SRGB, &gamma22)));
        assert!(!is_srgb_profile(&profile(SRGB, &curv(1024, |x| x))));
        // Not a matrix profile / garbage.
        assert!(!is_srgb_profile(&[0_u8; 200]));
        assert!(!is_srgb_profile(b"sRGB"));
    }
}
