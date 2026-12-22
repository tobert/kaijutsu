//! Minimal 3DoF quaternion math and recenter modes (adapted from `beyondsky`).
//!
//! `recenter_yaw` resets horizontal heading while keeping gravity level (for
//! seated music stands and rooms). `recenter_gaze` aligns to the full head
//! orientation (for lying back under a canopy).

/// Unit quaternion `(x, y, z, w)`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Quat {
    pub x: f32,
    pub y: f32,
    pub z: f32,
    pub w: f32,
}

impl Default for Quat {
    fn default() -> Self {
        Self::IDENTITY
    }
}

impl Quat {
    pub const IDENTITY: Self = Self {
        x: 0.0,
        y: 0.0,
        z: 0.0,
        w: 1.0,
    };

    pub fn from_xyzw(x: f32, y: f32, z: f32, w: f32) -> Self {
        Self { x, y, z, w }.normalize()
    }

    pub fn normalize(self) -> Self {
        let len = (self.x * self.x + self.y * self.y + self.z * self.z + self.w * self.w).sqrt();
        if len < 1e-8 {
            return Self::IDENTITY;
        }
        Self {
            x: self.x / len,
            y: self.y / len,
            z: self.z / len,
            w: self.w / len,
        }
    }

    pub fn conjugate(self) -> Self {
        Self {
            x: -self.x,
            y: -self.y,
            z: -self.z,
            w: self.w,
        }
    }

    pub fn mul(self, rhs: Self) -> Self {
        Self {
            x: self.w * rhs.x + self.x * rhs.w + self.y * rhs.z - self.z * rhs.y,
            y: self.w * rhs.y - self.x * rhs.z + self.y * rhs.w + self.z * rhs.x,
            z: self.w * rhs.z + self.x * rhs.y - self.y * rhs.x + self.z * rhs.w,
            w: self.w * rhs.w - self.x * rhs.x - self.y * rhs.y - self.z * rhs.z,
        }
        .normalize()
    }

    pub fn rotate(self, v: [f32; 3]) -> [f32; 3] {
        let [vx, vy, vz] = v;
        let uvx = self.y * vz - self.z * vy;
        let uvy = self.z * vx - self.x * vz;
        let uvz = self.x * vy - self.y * vx;
        let uuvx = self.y * uvz - self.z * uvy;
        let uuvy = self.z * uvx - self.x * uvz;
        let uuvz = self.x * uvy - self.y * uvx;
        let s = 2.0 * self.w;
        [
            vx + uvx * s + uuvx * 2.0,
            vy + uvy * s + uuvy * 2.0,
            vz + uvz * s + uuvz * 2.0,
        ]
    }

    pub fn to_array(self) -> [f32; 4] {
        [self.x, self.y, self.z, self.w]
    }
}

/// Yaw-only recenter: turns horizontal forward `(0, 0, -1)` to the wearer's
/// current heading while keeping gravity level.
pub fn recenter_yaw(head: Quat) -> Quat {
    let fwd = head.rotate([0.0, 0.0, -1.0]);
    let yaw = (-fwd[0]).atan2(-fwd[2]);
    let half = -yaw * 0.5;
    Quat::from_xyzw(0.0, half.sin(), 0.0, half.cos())
}

/// Full gaze recenter: aligns straight ahead to the head's full orientation
/// (useful when lying back under a canopy).
pub fn recenter_gaze(head: Quat) -> Quat {
    head.conjugate()
}

/// Four unnormalized world-space pinhole ray directions `[TL, TR, BL, BR]`
/// on the `z = -1` plane for an OpenXR view FOV.
///
/// Leaving these unnormalized is essential for asymmetric stereo HMDs (like
/// BSB2): bilinear interpolation is projectively linear on the `z = -1` plane
/// and must only be normalized per pixel in the fragment shader, otherwise
/// center rays shift horizontally in opposite directions per eye.
pub fn corner_rays(
    view_orient: Quat,
    angle_left: f32,
    angle_right: f32,
    angle_up: f32,
    angle_down: f32,
) -> [[f32; 4]; 4] {
    let l = angle_left.tan();
    let r = angle_right.tan();
    let u = angle_up.tan();
    let d = angle_down.tan();
    let ray = |x: f32, y: f32| {
        let v = view_orient.rotate([x, y, -1.0]);
        [v[0], v[1], v[2], 0.0]
    };
    [ray(l, u), ray(r, u), ray(l, d), ray(r, d)]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn yaw_recenter_flattens_heading_and_preserves_up() {
        let half = 40.0_f32.to_radians() * 0.5;
        let head = Quat::from_xyzw(0.0, half.sin(), 0.0, half.cos());
        let rec = recenter_yaw(head);
        let fwd = rec.mul(head).rotate([0.0, 0.0, -1.0]);
        assert!(fwd[0].abs() < 1e-4 && (fwd[2] + 1.0).abs() < 1e-4, "{fwd:?}");
        let up = rec.rotate([0.0, 1.0, 0.0]);
        assert!((up[1] - 1.0).abs() < 1e-5, "{up:?}");
    }

    #[test]
    fn gaze_recenter_cancels_pitch_and_yaw() {
        let head = Quat::from_xyzw(0.3, 0.2, -0.1, 0.9);
        let fwd = recenter_gaze(head).mul(head).rotate([0.0, 0.0, -1.0]);
        assert!(fwd[0].abs() < 1e-4 && fwd[1].abs() < 1e-4 && (fwd[2] + 1.0).abs() < 1e-4);
    }

    #[test]
    fn corner_rays_stay_on_pinhole_plane_for_asymmetric_fov() {
        // Asymmetric eye: wider temporal left (-50 deg) than nasal right (+35 deg).
        let rays = corner_rays(
            Quat::IDENTITY,
            (-50.0_f32).to_radians(),
            35.0_f32.to_radians(),
            40.0_f32.to_radians(),
            (-40.0_f32).to_radians(),
        );
        for r in rays {
            assert!((r[2] + 1.0).abs() < 1e-5, "must stay on z = -1 plane: {r:?}");
        }
        assert!(rays[0][0].abs() > rays[1][0].abs());
    }
}
