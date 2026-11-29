//! TOML-based theme parser for Kaijutsu.
//!
//! The theme arrives over RPC from `/config/kernel/theme.toml` (see
//! `connection/actor_plugin.rs`); this module only parses the TOML payload.
//! The app has no disk-load path of its own — it reads the file the kernel
//! reads, over the wire, never straight off the app's own host.
//!
//! One payload, two color lanes: [`parse_theme_data`] yields the raw
//! `ThemeData`, from which the caller derives both the UI `Theme` and the 3D
//! `ScenePalette` / `HeroicPalette` (`docs/newui.md`, "Color").
//!
//! Theme values are plain hex strings and numbers — no computed colors.

use kaijutsu_types::theme::ThemeData;

/// Parse a TOML string into `ThemeData` — the single parse both color lanes
/// derive from (`Theme::from` for the UI lane, `ScenePalette::from_scene_data`
/// for the scene lane).
pub fn parse_theme_data(content: &str) -> Result<ThemeData, String> {
    toml::from_str(content).map_err(|e| format!("TOML parse error: {e}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ui::theme::Theme;

    const DEFAULT_THEME_TOML: &str = include_str!("../../../../assets/defaults/theme.toml");

    #[test]
    fn test_default_theme_toml_parses() {
        let theme = Theme::from(parse_theme_data(DEFAULT_THEME_TOML).unwrap());
        // The shipped file must agree with ThemeData::default() (the
        // data-layer defaults; kaijutsu-types pins the full equality).
        // Compared through the data layer rather than ui::Theme::default()
        // so a deliberate compiled-fallback divergence can't hide a
        // file/data drift.
        let srgba = theme.bg.to_srgba();
        let expected = Theme::from(ThemeData::default()).bg.to_srgba();
        assert!((srgba.red - expected.red).abs() < 0.01);
    }

    /// The compiled fallback `Theme::default()` is what the app shows from
    /// boot until the theme RPC arrives; it must equal the shipped theme on
    /// every field, not just `bg`.
    #[test]
    fn compiled_theme_default_matches_the_shipped_theme() {
        use bevy::reflect::PartialReflect;
        let shipped = Theme::from(parse_theme_data(DEFAULT_THEME_TOML).unwrap());
        let compiled = Theme::default();
        let (shipped_dbg, compiled_dbg) = (
            format!("{:?}", shipped.as_partial_reflect()),
            format!("{:?}", compiled.as_partial_reflect()),
        );
        if shipped_dbg != compiled_dbg {
            let differing: Vec<_> = shipped_dbg
                .split(", ")
                .zip(compiled_dbg.split(", "))
                .filter(|(a, b)| a != b)
                .map(|(a, b)| format!("shipped `{a}` vs compiled `{b}`"))
                .collect();
            panic!("Theme::default() drifted from assets/defaults/theme.toml: {differing:#?}");
        }
    }

    #[test]
    fn test_font_rainbow_param() {
        // Plain user prose receives the flowing color effect.
        let td: ThemeData = parse_theme_data(DEFAULT_THEME_TOML).unwrap();
        assert!(td.font_rainbow);

        // Themes can disable the effect.
        let modified = DEFAULT_THEME_TOML.replace("font_rainbow = true", "font_rainbow = false");
        let theme = Theme::from(parse_theme_data(&modified).unwrap());
        assert!(!theme.font_rainbow);
    }

    #[test]
    fn assistant_foreground_is_loaded_independently() {
        let mut data: toml::Value = toml::from_str(DEFAULT_THEME_TOML).unwrap();
        data["assistant_fg"] = toml::Value::String("#336699".into());
        let theme = Theme::from(parse_theme_data(&toml::to_string(&data).unwrap()).unwrap());
        assert_eq!(theme.block_assistant, bevy::prelude::Color::srgb(0.2, 0.4, 0.6));
        assert_ne!(theme.block_assistant, theme.fg);
    }

    #[test]
    fn test_invalid_toml_returns_error() {
        let result = parse_theme_data("[invalid");
        assert!(result.is_err());
    }
}
