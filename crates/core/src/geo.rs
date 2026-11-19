//! Distances and directions on the earth, at city scale.

pub fn to_deg(v: i32) -> f64 {
    v as f64 * 1e-7
}

/// A longitude or angular difference in (-180, 180], with east positive.
pub fn wrap_longitude(lon: f64) -> f64 {
    // Leave ordinary coordinates/differences untouched, including their bits.
    if lon > -180.0 && lon <= 180.0 {
        lon
    } else {
        180.0 - (180.0 - lon).rem_euclid(360.0)
    }
}

/// The short longitude step from `from` to `to`, degrees east in (-180, 180].
pub fn longitude_delta(from: f64, to: f64) -> f64 {
    wrap_longitude(to - from)
}

/// Express `lon` within a short longitude step of a local projection's origin.
pub fn unwrap_longitude(origin: f64, lon: f64) -> f64 {
    let d = lon - origin;
    if d > -180.0 && d <= 180.0 { lon } else { origin + wrap_longitude(d) }
}

/// Interpolate a local line segment, taking the short arc across the date line.
pub fn interpolate(a: [f64; 2], b: [f64; 2], fraction: f64) -> [f64; 2] {
    [wrap_longitude(a[0] + longitude_delta(a[0], b[0]) * fraction), a[1] + (b[1] - a[1]) * fraction]
}

pub fn haversine(a: [f64; 2], b: [f64; 2]) -> f64 {
    let r = 6371008.8;
    let (la1, la2) = (a[1].to_radians(), b[1].to_radians());
    let dla = la2 - la1;
    let dlo = longitude_delta(a[0], b[0]).to_radians();
    let h = (dla / 2.0).sin().powi(2) + la1.cos() * la2.cos() * (dlo / 2.0).sin().powi(2);
    2.0 * r * h.sqrt().asin()
}

/// A length no shorter than `haversine(a, b)` as computed, without its
/// trigonometry: along `a`'s meridian to `b`'s latitude, then along `b`'s
/// parallel, whose cosine the caller works out once (`cos_b`, of `b`'s
/// latitude in radians). A way between the two points is never shorter than
/// the great circle, and an unwrapped difference of longitudes only
/// lengthens it.
///
/// The margin covers both sides' rounding: a part in a million and half a
/// metre, where the two differ by parts in 10^14 and, near the antipode
/// (where the arcsine is steepest), under 0.1 m.
#[inline]
pub fn line_at_most(a: [f64; 2], b: [f64; 2], cos_b: f64) -> f64 {
    let r = 6371008.8;
    let way = r * ((a[1] - b[1]).abs().to_radians() + cos_b.abs() * (a[0] - b[0]).abs().to_radians());
    way * (1.0 + 1e-6) + 0.5
}

/// Compass bearing from a to b, degrees (0 north, 90 east).
pub fn bearing(a: [f64; 2], b: [f64; 2]) -> f64 {
    let (la1, la2) = (a[1].to_radians(), b[1].to_radians());
    let dlo = longitude_delta(a[0], b[0]).to_radians();
    let y = dlo.sin() * la2.cos();
    let x = la1.cos() * la2.sin() - la1.sin() * la2.cos() * dlo.cos();
    (y.atan2(x).to_degrees() + 360.0) % 360.0
}

/// The point `m` metres along a line (or its end).
pub fn point_along(pts: &[[f64; 2]], m: f64) -> [f64; 2] {
    let mut left = m;
    for w in pts.windows(2) {
        let d = haversine(w[0], w[1]);
        if d >= left && d > 0.0 {
            let f = left / d;
            return interpolate(w[0], w[1], f);
        }
        left -= d;
    }
    *pts.last().unwrap()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn close(a: f64, b: f64) {
        assert!((a - b).abs() < 1e-8, "{a} vs {b}");
    }

    #[test]
    fn the_cheap_line_is_never_shorter_than_the_great_circle() {
        let check = |a: [f64; 2], b: [f64; 2]| {
            let (line, most) = (haversine(a, b), line_at_most(a, b, b[1].to_radians().cos()));
            assert!(most >= line, "{a:?} to {b:?}: {most} under {line}");
        };
        // Along a meridian and a parallel the two nearly meet; then the
        // poles, the date line, the antipode and the same point.
        for (a, b) in [
            ([-90.2, 38.6], [-90.2, 38.7]),
            ([-90.2, 38.6], [-90.1, 38.6]),
            ([-90.2, 0.0], [-90.1, 0.0]),
            ([0.0, 90.0], [137.0, -90.0]),
            ([179.99, 10.0], [-179.99, 10.0]),
            ([10.0, 45.0], [-170.0, -45.0]),
            ([10.0, 0.0], [-170.0, 0.0]),
            ([-90.2, 38.6], [-90.2, 38.6]),
            ([-90.2, 38.6], [-90.2000001, 38.6000001]),
        ] {
            check(a, b);
            check(b, a);
        }
        // A million pairs from a fixed sequence, over the globe and within
        // a few kilometres of each other.
        let mut state = 0x9e37_79b9_7f4a_7c15u64;
        let mut next = || {
            state = state.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            (state >> 11) as f64 / (1u64 << 53) as f64
        };
        for i in 0..1_000_000 {
            let a = [next() * 360.0 - 180.0, next() * 180.0 - 90.0];
            let b = if i % 2 == 0 {
                [next() * 360.0 - 180.0, next() * 180.0 - 90.0]
            } else {
                [a[0] + (next() - 0.5) * 0.1, (a[1] + (next() - 0.5) * 0.1).clamp(-90.0, 90.0)]
            };
            check(a, b);
        }
    }

    #[test]
    fn longitude_steps_take_the_short_arc() {
        close(longitude_delta(179.9, -179.9), 0.2);
        close(longitude_delta(-179.9, 179.9), -0.2);
        for lon in [-900.0, -540.0, -180.0, 180.0, 540.0, 900.0] {
            assert_eq!(wrap_longitude(lon), 180.0);
        }
        assert_eq!(longitude_delta(-180.0, 180.0), 0.0);
        assert_eq!(longitude_delta(180.0, -180.0), 0.0);
        assert_eq!(longitude_delta(0.0, -180.0), 180.0);
        assert_eq!(longitude_delta(0.0, 180.0), 180.0);
        let d = -90.25123_f64 - -90.25678_f64;
        assert_eq!(wrap_longitude(d).to_bits(), d.to_bits());
        close(unwrap_longitude(179.9, -179.9), 180.1);
        close(unwrap_longitude(-179.9, 179.9), -180.1);
        assert_eq!(unwrap_longitude(-90.25, -90.2).to_bits(), (-90.2_f64).to_bits());
    }

    #[test]
    fn distances_and_bearings_cross_the_seam_both_ways() {
        let (a, b) = ([179.9, 0.0], [-179.9, 0.0]);
        close(bearing(a, b), 90.0);
        close(bearing(b, a), 270.0);
        close(haversine(a, b), haversine([0.0, 0.0], [0.2, 0.0]));
        close(haversine(b, a), haversine(a, b));
        assert_eq!(haversine([-180.0, 0.0], [180.0, 0.0]), 0.0);
    }

    #[test]
    fn interpolation_and_samples_stay_at_the_seam() {
        let line = [[179.9, 1.0], [-179.9, 1.2], [-179.8, 1.2]];
        let d = haversine(line[0], line[1]);
        for f in [0.0, 0.25, 0.5, 0.75, 1.0] {
            let p = interpolate(line[0], line[1], f);
            close(longitude_delta(line[0][0], p[0]), 0.2 * f);
            close(p[1], 1.0 + 0.2 * f);
            assert_eq!(point_along(&line, d * f), p);
            let reverse = interpolate(line[1], line[0], 1.0 - f);
            close(longitude_delta(p[0], reverse[0]), 0.0);
        }
        let sample = point_along(&line, d + haversine(line[1], line[2]) / 2.0);
        close(sample[0], -179.85);
        assert_eq!(point_along(&line, 1e6), line[2]);
    }
}
