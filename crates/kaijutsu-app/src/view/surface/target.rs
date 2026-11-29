//! Viewport-sized RTT render target for [`ConversationSurface`].
//!
//! Each surface clears to linear `Theme::bg` with alpha 1.0 (avoiding dark
//! halos or linear/sRGB mismatch against the camera clear when composited via
//! a plain `ImageNode`). The composite node covers the pane's padding box, so
//! `SurfaceUniforms::origin_logical` carries the pane's padding to align
//! document coordinates from the content box without mutating layout padding.

use bevy::prelude::*;

use crate::cell::ConversationContainer;
use crate::text::TextMetrics;
use crate::view::block_render::{GpuTextureLimits, round_to_physical_px};
use crate::view::ui_rtt::{UiRttTexture, logical_size, resize_rtt_texture};

use super::ConversationSurface;

/// Marker for the UI node compositing a surface's RTT.
///
/// Must NOT carry `MsdfSurface` or `MsdfBlockGlyphs` so the per-block MSDF pass
/// (`resize_block_textures` / `extract_msdf_blocks`) skips it.
#[derive(Component, Debug, Default)]
pub struct ConversationSurfaceTarget;

/// Give every [`ConversationSurface`] its RTT + composite node, parented to
/// the pane it draws for.
///
/// Runs after `window::ensure_conversation_surfaces` (which spawns the bare
/// surface entities); a surface whose pane vanished is left alone here and
/// reaped there.
pub fn attach_surface_targets(
    mut commands: Commands,
    surfaces: Query<(Entity, &ConversationSurface), Without<ConversationSurfaceTarget>>,
    panes: Query<Entity, With<ConversationContainer>>,
) {
    for (entity, surface) in &surfaces {
        if panes.get(surface.pane).is_err() {
            continue;
        }
        commands.entity(entity).insert((
            ConversationSurfaceTarget,
            UiRttTexture::default(),
            Node {
                position_type: PositionType::Absolute,
                left: Val::Px(0.0),
                right: Val::Px(0.0),
                top: Val::Px(0.0),
                bottom: Val::Px(0.0),
                ..default()
            },
            // Transparent until the first resize allocates a real texture:
            // the default handle points at nothing, and drawing it would
            // flash a white rect for a frame. `resize_surface_targets` turns
            // the tint on at the same moment it hands over a real image.
            ImageNode::default().with_color(Color::NONE),
            Name::new("ConversationSurfaceTarget"),
        ));
        commands.entity(surface.pane).add_child(entity);
    }
}

/// Keep each surface texture matched to its composite node's physical size.
///
/// Every frame, from live layout — the dock's approach, and for the same
/// reason: there is no separate "build" pass whose cached size could be
/// trusted instead. `round_to_physical_px` keeps `ceil()` inside
/// `ui_rtt_texture_dims` a no-op, so the physical texture is exactly
/// `logical * scale` and the extractor's `width / built_width` recovers the
/// scale factor exactly.
pub fn resize_surface_targets(
    mut targets: Query<
        (&ComputedNode, &mut UiRttTexture, &mut ImageNode),
        With<ConversationSurfaceTarget>,
    >,
    text_metrics: Res<TextMetrics>,
    gpu_limits: Res<GpuTextureLimits>,
    mut images: ResMut<Assets<Image>>,
) {
    let scale = text_metrics.scale_factor;
    let max_dim = gpu_limits.max_texture_dim;

    for (computed, mut texture, mut image_node) in targets.iter_mut() {
        // ComputedNode is physical px; resize_rtt_texture takes logical.
        let size = logical_size(computed);
        let logical_w = round_to_physical_px(size.x, scale);
        let logical_h = round_to_physical_px(size.y, scale);
        if logical_w <= 0.0 || logical_h <= 0.0 {
            continue;
        }
        texture.built_width = logical_w;
        texture.built_height = logical_h;
        if resize_rtt_texture(
            &mut texture,
            &mut image_node,
            logical_w,
            logical_h,
            scale,
            max_dim,
            &mut images,
        ) {
            // A real texture exists now — let the UI actually draw it.
            image_node.color = Color::WHITE;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::text::msdf::MsdfBlockGlyphs;
    use crate::view::block_render::MsdfSurface;

    fn app() -> App {
        let mut app = App::new();
        app.add_systems(Update, attach_surface_targets);
        app
    }

    #[test]
    fn a_surface_gets_a_target_parented_to_its_pane() {
        let mut app = app();
        let pane = app.world_mut().spawn(ConversationContainer).id();
        let surface = app.world_mut().spawn(ConversationSurface::new(pane)).id();
        app.update();

        assert!(app.world().get::<ConversationSurfaceTarget>(surface).is_some());
        assert!(app.world().get::<UiRttTexture>(surface).is_some());
        assert!(app.world().get::<ImageNode>(surface).is_some());
        assert_eq!(
            app.world().get::<ChildOf>(surface).map(|c| c.parent()),
            Some(pane),
        );
    }

    #[test]
    fn attaching_is_idempotent() {
        let mut app = app();
        let pane = app.world_mut().spawn(ConversationContainer).id();
        let surface = app.world_mut().spawn(ConversationSurface::new(pane)).id();
        app.update();
        let handle = app.world().get::<UiRttTexture>(surface).unwrap().image.clone();
        app.update();
        // Re-inserting the bundle would reset the texture handle the resize
        // system just allocated — and re-parent every frame.
        assert_eq!(app.world().get::<UiRttTexture>(surface).unwrap().image, handle);
        assert_eq!(app.world().entity(pane).get::<Children>().map(|c| c.len()), Some(1));
    }

    #[test]
    fn a_surface_target_is_invisible_to_the_per_block_msdf_pass() {
        let mut app = app();
        let pane = app.world_mut().spawn(ConversationContainer).id();
        app.world_mut().spawn(ConversationSurface::new(pane));
        app.update();

        let world = app.world_mut();
        let mut extract_query = world.query::<(&MsdfBlockGlyphs, &UiRttTexture)>();
        assert_eq!(
            extract_query.iter(world).count(),
            0,
            "the surface target would be extracted a second time by extract_msdf_blocks",
        );
        let mut resize_query = world.query_filtered::<&UiRttTexture, With<MsdfSurface>>();
        assert_eq!(
            resize_query.iter(world).count(),
            0,
            "the surface target would be resized by resize_block_textures",
        );
    }

    #[test]
    fn a_surface_whose_pane_is_not_a_container_gets_no_target() {
        let mut app = app();
        let stray = app.world_mut().spawn_empty().id();
        let surface = app.world_mut().spawn(ConversationSurface::new(stray)).id();
        app.update();
        assert!(app.world().get::<ConversationSurfaceTarget>(surface).is_none());
    }
}
