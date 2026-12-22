//! How far panels hang from the wearer, on one shared 1..=9 scale.
//!
//! Adapted from `beyondsky`'s `distance.rs`: 1 is overwhelmingly close (0.6 m),
//! 5 is comfortable (4.0 m), most content hangs between 3 and 8, and 9 is far
//! and small (42 m). Zero is rejected because it sits inside the lenses.

/// Metres at whole steps 1, 2, ... 9.
const METRES: [f32; 9] = [0.6, 0.94, 1.5, 2.4, 4.0, 6.8, 12.0, 22.0, 42.0];

pub const MIN: f32 = 1.0;
pub const MAX: f32 = 9.0;
pub const COMFORTABLE: f32 = 5.0;

/// Metres from the head centre for a distance on the 1..=9 scale, log-interpolated
/// between steps. Panics outside the range; validate untrusted input with [`check`].
pub fn metres(d: f32) -> f32 {
    assert!((MIN..=MAX).contains(&d), "distance {d} is outside {MIN}..{MAX}");
    let i = (d.floor() as usize - 1).min(8);
    if i == 8 {
        return METRES[8];
    }
    let t = d - d.floor();
    (METRES[i].ln() * (1.0 - t) + METRES[i + 1].ln() * t).exp()
}

/// Validate a distance value with an actionable error message.
pub fn check(name: &str, d: f32) -> Result<(), String> {
    if d.is_finite() && (MIN..=MAX).contains(&d) {
        return Ok(());
    }
    Err(format!(
        "{name} = {d} is not on the distance scale 1 to 9 (1 close, 5 comfortable, 9 far; 0 is not allowed); e.g. {name}=5"
    ))
}

/// World-space width in metres for a flat panel subtending `width_deg` at `dist`.
pub fn panel_width_m(dist: f32, width_deg: f32) -> f32 {
    let m = metres(dist);
    2.0 * m * (width_deg.to_radians() * 0.5).tan()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn whole_steps_match_and_grow_strictly() {
        for (i, expected) in METRES.iter().enumerate() {
            assert!((metres(i as f32 + 1.0) - expected).abs() < 1e-4);
        }
        assert_eq!(metres(COMFORTABLE), 4.0);
        let mut last = 0.0;
        for step in 0..=80 {
            let m = metres(1.0 + step as f32 * 0.1);
            assert!(m > last, "non-monotonic at step {step}: {m} <= {last}");
            last = m;
        }
    }

    #[test]
    fn invalid_distances_fail_with_guidance() {
        for bad in [0.0, 0.5, 9.5, f32::NAN, f32::INFINITY] {
            let err = check("dist", bad).unwrap_err();
            assert!(err.contains("dist") && err.contains("1 to 9") && err.contains("e.g. dist=5"));
        }
        assert!(check("dist", MIN).is_ok());
        assert!(check("dist", MAX).is_ok());
    }

    #[test]
    fn panel_width_scales_with_distance_and_angle() {
        let w = panel_width_m(5.0, 50.0);
        assert!((w - 2.0 * 4.0 * 25.0_f32.to_radians().tan()).abs() < 1e-4);
        assert!(panel_width_m(7.0, 50.0) > w);
    }
}
