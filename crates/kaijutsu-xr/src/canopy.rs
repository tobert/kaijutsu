//! Equal-area golden-angle panel placement over a spherical cap (adapted from
//! `beyondsky`'s canopy layout for lying back or surrounding the wearer with
//! score panels and terminal panes).

use serde::{Deserialize, Serialize};

use crate::distance;

const GOLDEN_ANGLE: f32 = 2.399_963_2; // pi * (3 - sqrt(5))

/// Unit-direction + distance pose for one spatial panel in the wearer's frame.
/// Negative `z` is straight ahead (OpenXR right-handed frame), positive `x` is
/// right, positive `y` is up.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct CanopyPose {
    pub index: usize,
    pub position_m: [f32; 3],
    /// Opacity taper near the outer rim of the cone (`0.0..=1.0`).
    pub rim_fade: f32,
}

/// Distribute `count` panels over a spherical cap of half-angle `cone_deg`
/// around straight-ahead (`-z`) at `dist` on the shared 1..=9 scale.
pub fn layout_canopy(count: usize, cone_deg: f32, dist: f32) -> Result<Vec<CanopyPose>, String> {
    distance::check("dist", dist)?;
    if !cone_deg.is_finite() || !(5.0..=120.0).contains(&cone_deg) {
        return Err(format!(
            "cone_deg = {cone_deg} is outside 5..=120 degrees; e.g. cone_deg=45"
        ));
    }
    if count == 0 {
        return Ok(Vec::new());
    }
    let radius_m = distance::metres(dist);
    let max_cos = cone_deg.to_radians().cos();
    let mut poses = Vec::with_capacity(count);
    for i in 0..count {
        let t = (i as f32 + 0.5) / count as f32;
        // Linear in cos(theta) keeps solid angle area per panel equal.
        let cos_theta = 1.0 - t * (1.0 - max_cos);
        let sin_theta = (1.0 - cos_theta * cos_theta).max(0.0).sqrt();
        let phi = i as f32 * GOLDEN_ANGLE;
        let x = sin_theta * phi.cos() * radius_m;
        let y = sin_theta * phi.sin() * radius_m;
        let z = -cos_theta * radius_m;
        let rim_fade = ((1.0 - t) / 0.2).clamp(0.0, 1.0);
        poses.push(CanopyPose {
            index: i,
            position_m: [x, y, z],
            rim_fade,
        });
    }
    Ok(poses)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn panels_sit_on_the_requested_distance_sphere() {
        let poses = layout_canopy(12, 60.0, 5.0).unwrap();
        assert_eq!(poses.len(), 12);
        for p in poses {
            let [x, y, z] = p.position_m;
            let r = (x * x + y * y + z * z).sqrt();
            assert!((r - 4.0).abs() < 1e-3, "expected 4.0 m, got {r}");
            assert!(z < 0.0, "OpenXR forward is -z, got z={z}");
        }
    }

    #[test]
    fn rejects_invalid_cone_or_distance() {
        assert!(layout_canopy(4, 2.0, 5.0).is_err());
        assert!(layout_canopy(4, 45.0, 0.0).is_err());
    }
}
