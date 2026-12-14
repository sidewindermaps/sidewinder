//! Google Encoded Polyline Algorithm Format encoder for `/v1/route` geometry.
//!
//! Coordinates are encoded in standard `(lat, lon)` order using `i64` zigzag
//! arithmetic so antimeridian jumps near ±180° at `1e6` precision never overflow.

/// Encodes a sequence of `[lng, lat]` coordinates in Google Encoded Polyline
/// format at `precision` decimal places (5 for `"polyline"`, 6 for `"polyline6"`).
pub(crate) fn encode<I>(points: I, precision: u8) -> String
where
    I: IntoIterator<Item = [f64; 2]>,
    I::IntoIter: ExactSizeIterator,
{
    let iter = points.into_iter();
    let scale = match precision {
        6 => 1_000_000.0_f64,
        5 => 100_000.0_f64,
        p => 10_f64.powi(i32::from(p)),
    };
    let mut out = Vec::with_capacity(iter.len() * 10);
    let (mut prev_lat, mut prev_lon) = (0_i64, 0_i64);
    for [lon, lat] in iter {
        debug_assert!(lat.is_finite() && lon.is_finite(), "polyline coordinates must be finite");
        if !lat.is_finite() || !lon.is_finite() {
            continue;
        }
        let lat_i = (lat * scale).round() as i64;
        let lon_i = (lon * scale).round() as i64;
        encode_signed(lat_i.saturating_sub(prev_lat), &mut out);
        encode_signed(lon_i.saturating_sub(prev_lon), &mut out);
        prev_lat = lat_i;
        prev_lon = lon_i;
    }
    // Every emitted byte is in 0x3f..=0x7e (ASCII).
    debug_assert!(out.is_ascii());
    // SAFETY: `encode_signed` only pushes bytes in 63..=126 (`?`..=`~`), valid ASCII/UTF-8.
    String::from_utf8(out).expect("encoded polyline is ASCII")
}

#[inline]
fn encode_signed(v: i64, out: &mut Vec<u8>) {
    let mut u = ((v << 1) ^ (v >> 63)) as u64;
    while u >= 0x20 {
        out.push(((u & 0x1f) | 0x20) as u8 + 63);
        u >>= 5;
    }
    out.push(u as u8 + 63);
}

#[cfg(test)]
pub(crate) fn decode(encoded: &str, precision: u8) -> Vec<[f64; 2]> {
    let scale = match precision {
        6 => 1_000_000.0_f64,
        5 => 100_000.0_f64,
        p => 10_f64.powi(i32::from(p)),
    };
    let bytes = encoded.as_bytes();
    let mut i = 0;
    let (mut lat, mut lon) = (0_i64, 0_i64);
    let mut pts = Vec::new();
    while i < bytes.len() {
        lat += decode_signed(bytes, &mut i);
        lon += decode_signed(bytes, &mut i);
        pts.push([lon as f64 / scale, lat as f64 / scale]);
    }
    pts
}

#[cfg(test)]
fn decode_signed(bytes: &[u8], i: &mut usize) -> i64 {
    let (mut result, mut shift) = (0_u64, 0_u32);
    loop {
        let b = (bytes[*i] - 63) as u64;
        *i += 1;
        result |= (b & 0x1f) << shift;
        shift += 5;
        if b < 0x20 {
            break;
        }
    }
    if result & 1 != 0 { !((result >> 1) as i64) } else { (result >> 1) as i64 }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn matches_google_reference_vector() {
        // Google's reference points: (38.5, -120.2), (40.7, -120.95), (43.252, -126.453).
        let pts = [[-120.2, 38.5], [-120.95, 40.7], [-126.453, 43.252]];
        let encoded = encode(pts, 5);
        assert_eq!(encoded, "_p~iF~ps|U_ulLnnqC_mqNvxq`@");
        let decoded = decode(&encoded, 5);
        assert_eq!(decoded, pts);
    }

    #[test]
    fn round_trips_precision_5_and_6_with_negatives_and_zero_deltas() {
        let pts = [
            [-90.324514, 38.612754],
            [-90.324514, 38.612754], // zero delta
            [0.0, 0.0],
            [139.767125, -33.868820],
            [-0.127758, 51.507351],
        ];
        for (prec, tol) in [(5, 0.51e-5), (6, 0.51e-6)] {
            let enc = encode(pts, prec);
            let dec = decode(&enc, prec);
            assert_eq!(dec.len(), pts.len());
            for (got, want) in dec.iter().zip(pts.iter()) {
                assert!((got[0] - want[0]).abs() <= tol, "prec={prec} lon {got:?} vs {want:?}");
                assert!((got[1] - want[1]).abs() <= tol, "prec={prec} lat {got:?} vs {want:?}");
            }
        }
    }

    #[test]
    fn antimeridian_at_precision_6_never_overflows() {
        let pts = [[-179.999999, -89.999999], [179.999999, 89.999999], [-180.0, 0.0], [180.0, -0.000001]];
        let enc = encode(pts, 6);
        let dec = decode(&enc, 6);
        assert_eq!(dec.len(), pts.len());
        for (got, want) in dec.iter().zip(pts.iter()) {
            assert!((got[0] - want[0]).abs() <= 1e-6, "lon {got:?} vs {want:?}");
            assert!((got[1] - want[1]).abs() <= 1e-6, "lat {got:?} vs {want:?}");
        }
    }

    #[test]
    fn empty_and_single_point() {
        assert_eq!(encode(std::iter::empty::<[f64; 2]>(), 5), "");
        assert_eq!(encode(std::iter::empty::<[f64; 2]>(), 6), "");
        let single = [[-90.25, 38.6]];
        assert_eq!(decode(&encode(single, 5), 5), single);
        assert_eq!(decode(&encode(single, 6), 6), single);
    }

    #[test]
    fn backslash_escapes_cleanly_through_json_round_trip() {
        // Delta -15 -> zigzag u = 29 -> 29 + 63 = 92 = ASCII '\\'.
        let pts = [[0.0, 0.0], [-0.00015, -0.00015]];
        let enc = encode(pts, 5);
        assert!(enc.contains('\\'), "expected backslash in encoded polyline: {enc:?}");
        let raw_json = serde_json::to_vec(&serde_json::json!({"geometry": enc})).unwrap();
        let raw_str = std::str::from_utf8(&raw_json).unwrap();
        assert!(raw_str.contains("\\\\"), "JSON must escape backslash: {raw_str}");
        let parsed: serde_json::Value = serde_json::from_slice(&raw_json).unwrap();
        let round_tripped = parsed["geometry"].as_str().unwrap();
        assert_eq!(round_tripped, enc);
        assert_eq!(decode(round_tripped, 5), pts);
    }
}
