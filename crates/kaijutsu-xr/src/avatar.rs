//! Deterministic, character-seeded Spore-style SDF avatar parameters.
//!
//! Each character (`astra`, `banto`, `senpai`, or any agent active within the
//! last 2 hours) hashes to a stable set of creature proportions and linear-light
//! vinyl-toy colors. [`AvatarParams`] is `Serialize`/`Deserialize` so curated
//! character configs can later live beside a character's `rc` directory.

use serde::{Deserialize, Serialize};

/// Maximum concurrent SDF buddies drawn along the VR ensemble horizon.
pub const MAX_BUDDIES: usize = 8;

/// Recency window for showing non-pinned contexts along the horizon (2 hours).
pub const ACTIVE_WINDOW_MS: u64 = 2 * 60 * 60 * 1000;

/// Live state mapped to buddy posture, rim light, and thought-bubble rhythm.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BuddyActivity {
    Idle = 0,
    Running = 1,
    Waiting = 2,
}

/// Curated or hash-derived SDF creature traits (linear-light micro-OLED palette).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AvatarParams {
    pub seed: u64,
    pub body_color: [f32; 3],
    pub accent_color: [f32; 3],
    pub belly_scale: f32,
    pub head_scale: f32,
    pub snout_len: f32,
    pub tail_len: f32,
    pub spike_count: u8,
    pub eye_spacing: f32,
    pub eye_size: f32,
    pub has_tie: bool,
}

fn fnv1a(s: &str) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in s.trim().to_ascii_lowercase().bytes() {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x0100_0000_01b3);
    }
    h
}

fn splitmix64(x: &mut u64) -> f32 {
    *x = x.wrapping_add(0x9e37_79b9_7f4a_7c15);
    let mut z = *x;
    z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    z ^= z >> 31;
    ((z >> 40) as f32) / ((1u32 << 24) as f32)
}

fn hsl_to_linear_rgb(h: f32, s: f32, l: f32) -> [f32; 3] {
    let c = (1.0 - (2.0 * l - 1.0).abs()) * s;
    let hp = (h.rem_euclid(1.0)) * 6.0;
    let x = c * (1.0 - (hp.rem_euclid(2.0) - 1.0).abs());
    let (r1, g1, b1) = match hp as u32 {
        0 => (c, x, 0.0),
        1 => (x, c, 0.0),
        2 => (0.0, c, x),
        3 => (0.0, x, c),
        4 => (x, 0.0, c),
        _ => (c, 0.0, x),
    };
    let m = l - c * 0.5;
    // Approximate sRGB -> linear for comfortable micro-OLED luminance.
    let lin = |v: f32| (v + m).clamp(0.0, 1.0).powf(2.2);
    [lin(r1), lin(g1), lin(b1)]
}

impl AvatarParams {
    /// Generate stable, cute creature parameters from a character/context name.
    pub fn from_name(name: &str) -> Self {
        let lower = name.trim().to_ascii_lowercase();
        let seed = fnv1a(&lower);
        let mut rng = seed;
        let range = |r: &mut u64, lo: f32, hi: f32| lo + (hi - lo) * splitmix64(r);

        // Curated friendly silhouettes for core bandmates.
        if lower.contains("senpai") || lower.contains("kaibo") {
            return Self {
                seed,
                body_color: [0.04, 0.28, 0.26], // classic kaibo teal
                accent_color: [0.68, 0.60, 0.45],
                belly_scale: 1.0,
                head_scale: 1.0,
                snout_len: 1.0,
                tail_len: 1.0,
                spike_count: 3,
                eye_spacing: 0.115,
                eye_size: 1.0,
                has_tie: true,
            };
        }
        if lower.contains("astra") {
            return Self {
                seed,
                body_color: [0.16, 0.12, 0.34], // soft indigo-violet
                accent_color: [0.62, 0.58, 0.85],
                belly_scale: 0.92,
                head_scale: 1.08,
                snout_len: 0.92,
                tail_len: 1.15,
                spike_count: 4,
                eye_spacing: 0.125,
                eye_size: 1.14,
                has_tie: false,
            };
        }
        if lower.contains("banto") {
            return Self {
                seed,
                body_color: [0.34, 0.22, 0.06], // warm amber-ochre
                accent_color: [0.18, 0.46, 0.42],
                belly_scale: 1.12,
                head_scale: 0.96,
                snout_len: 1.04,
                tail_len: 0.88,
                spike_count: 2,
                eye_spacing: 0.110,
                eye_size: 0.96,
                has_tie: true,
            };
        }

        let hue = splitmix64(&mut rng);
        let accent_hue = (hue + 0.42 + splitmix64(&mut rng) * 0.16).rem_euclid(1.0);
        Self {
            seed,
            body_color: hsl_to_linear_rgb(hue, range(&mut rng, 0.45, 0.68), range(&mut rng, 0.42, 0.58)),
            accent_color: hsl_to_linear_rgb(accent_hue, 0.45, 0.72),
            belly_scale: range(&mut rng, 0.86, 1.16),
            head_scale: range(&mut rng, 0.90, 1.14),
            snout_len: range(&mut rng, 0.80, 1.24),
            tail_len: range(&mut rng, 0.62, 1.30),
            spike_count: (splitmix64(&mut rng) * 4.99) as u8,
            eye_spacing: range(&mut rng, 0.095, 0.138),
            eye_size: range(&mut rng, 0.86, 1.18),
            has_tie: splitmix64(&mut rng) > 0.65,
        }
    }
}

/// One placed buddy on the horizontal azimuth horizon outside the front score cone.
#[derive(Debug, Clone, PartialEq)]
pub struct PlacedBuddy {
    pub label: String,
    pub activity: BuddyActivity,
    pub azimuth_rad: f32,
    pub params: AvatarParams,
}

/// Input summary for building the ensemble horizon without coupling to RPC types.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EnsembleCandidate {
    pub label: String,
    pub activity: BuddyActivity,
    pub last_activity_ms: u64,
}

fn is_pinned(label: &str) -> bool {
    matches!(
        label.trim().to_ascii_lowercase().as_str(),
        "astra" | "banto" | "senpai"
    )
}

fn is_helper_context(label: &str) -> bool {
    let l = label.trim().to_ascii_lowercase();
    l.starts_with("handoff/") || l.ends_with("-watch")
}

/// Select up to [`MAX_BUDDIES`] unique live buddies (always keeping `astra`,
/// `banto`, `senpai` plus others active within the last 2 hours) and lay them
/// out along a symmetric horizontal azimuth arc outside the front score cone.
pub fn build_horizon_roster(candidates: &[EnsembleCandidate], now_ms: u64) -> Vec<PlacedBuddy> {
    let cutoff = now_ms.saturating_sub(ACTIVE_WINDOW_MS);
    let mut picked: Vec<&EnsembleCandidate> = candidates
        .iter()
        .filter(|c| {
            is_pinned(&c.label)
                || (!is_helper_context(&c.label) && c.last_activity_ms >= cutoff)
        })
        .collect();

    // Sort pinned + running + newest first.
    picked.sort_by_key(|c| {
        (
            !is_pinned(&c.label),
            c.activity != BuddyActivity::Running,
            std::cmp::Reverse(c.last_activity_ms),
        )
    });

    let mut seen = Vec::<String>::new();
    let mut unique = Vec::new();
    for c in picked {
        let key = c.label.trim().to_ascii_lowercase();
        if key.is_empty() || seen.contains(&key) {
            continue;
        }
        seen.push(key);
        unique.push(c);
        if unique.len() >= MAX_BUDDIES {
            break;
        }
    }

    // Place symmetrically outside the front score stand (`±36°` .. `±86°`).
    let mut out = Vec::with_capacity(unique.len());
    for (i, c) in unique.into_iter().enumerate() {
        let side = if i % 2 == 0 { 1.0_f32 } else { -1.0_f32 };
        let ring_idx = (i / 2) as f32;
        let deg = 36.0 + ring_idx * 16.0;
        out.push(PlacedBuddy {
            label: c.label.clone(),
            activity: c.activity,
            azimuth_rad: side * deg.to_radians(),
            params: AvatarParams::from_name(&c.label),
        });
    }
    out
}

/// GPU SSBO layout matching `room.frag` (`std430`, 64 bytes per buddy).
#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
pub struct GpuBuddy {
    pub body_rgb_act: [f32; 4],    // xyz: linear body color, w: activity (0/1/2)
    pub accent_rgb_az: [f32; 4],   // xyz: accent color, w: azimuth rad (0 = straight -z)
    pub shape: [f32; 4],           // x: belly, y: head, z: snout, w: tail
    pub face: [f32; 4],            // x: spike_count, y: eye_spacing, z: eye_size, w: has_tie (0/1)
}

const _: () = assert!(std::mem::size_of::<GpuBuddy>() == 64);

/// Packed SSBO uploaded to `binding = 1` in `room.frag`.
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct GpuRoster {
    pub meta: [u32; 4], // x: active buddy count
    pub buddies: [GpuBuddy; MAX_BUDDIES],
}

impl GpuRoster {
    pub fn from_placed(placed: &[PlacedBuddy]) -> Self {
        let mut buddies = [GpuBuddy::default(); MAX_BUDDIES];
        let count = placed.len().min(MAX_BUDDIES);
        for (dst, src) in buddies[..count].iter_mut().zip(&placed[..count]) {
            let p = &src.params;
            *dst = GpuBuddy {
                body_rgb_act: [
                    p.body_color[0],
                    p.body_color[1],
                    p.body_color[2],
                    src.activity as u8 as f32,
                ],
                accent_rgb_az: [
                    p.accent_color[0],
                    p.accent_color[1],
                    p.accent_color[2],
                    src.azimuth_rad,
                ],
                shape: [p.belly_scale, p.head_scale, p.snout_len, p.tail_len],
                face: [
                    p.spike_count as f32,
                    p.eye_spacing,
                    p.eye_size,
                    if p.has_tie { 1.0 } else { 0.0 },
                ],
            };
        }
        Self {
            meta: [count as u32, 0, 0, 0],
            buddies,
        }
    }

    pub fn as_bytes(&self) -> &[u8] {
        // SAFETY: `GpuRoster` is `#[repr(C)]` containing only `u32`/`f32` with no padding.
        unsafe { std::slice::from_raw_parts(self as *const Self as *const u8, std::mem::size_of::<Self>()) }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn avatar_params_are_deterministic_and_distinct() {
        let a1 = AvatarParams::from_name("astra");
        let a2 = AvatarParams::from_name("ASTRA");
        assert_eq!(a1, a2);
        let b = AvatarParams::from_name("banto");
        let s = AvatarParams::from_name("senpai");
        assert_ne!(a1.body_color, b.body_color);
        assert_ne!(a1.body_color, s.body_color);
        assert!(s.has_tie);
    }

    #[test]
    fn horizon_roster_filters_2h_window_pins_core_and_clears_front_cone() {
        let now = 10_000_000_000u64;
        let candidates = vec![
            EnsembleCandidate {
                label: "old-agent".into(),
                activity: BuddyActivity::Idle,
                last_activity_ms: now - ACTIVE_WINDOW_MS - 1_000,
            },
            EnsembleCandidate {
                label: "handoff/banto".into(),
                activity: BuddyActivity::Idle,
                last_activity_ms: now - 1_000,
            },
            EnsembleCandidate {
                label: "score-astra-watch".into(),
                activity: BuddyActivity::Idle,
                last_activity_ms: now - 1_000,
            },
            EnsembleCandidate {
                label: "fresh-agent".into(),
                activity: BuddyActivity::Running,
                last_activity_ms: now - 60_000,
            },
            EnsembleCandidate {
                label: "astra".into(),
                activity: BuddyActivity::Running,
                last_activity_ms: now - 5_000,
            },
            EnsembleCandidate {
                label: "senpai".into(),
                activity: BuddyActivity::Idle,
                last_activity_ms: 0,
            },
        ];
        let roster = build_horizon_roster(&candidates, now);
        assert_eq!(roster.len(), 3, "old-agent excluded, senpai pinned");
        for b in &roster {
            assert!(b.azimuth_rad.abs() >= 35.0_f32.to_radians(), "must clear front score stand");
        }
        let gpu = GpuRoster::from_placed(&roster);
        assert_eq!(gpu.meta[0], 3);
    }
}
