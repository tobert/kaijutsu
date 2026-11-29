//! Shared MSDF render plumbing (texture sizing and render-world draw pass)
//! used by the compose overlay, shell dock, editor, and diff viewer.
//!
//! Owns [`GpuTextureLimits`], [`resize_block_textures`], and the render-world
//! extract/draw systems for [`MsdfBlockGlyphs`] / [`MsdfBlockGeometry`].

use std::collections::HashMap;

use bevy::prelude::*;
use bevy::render::{
    Extract, ExtractSchedule, Render, RenderApp, RenderSystems,
    render_asset::RenderAssets,
    render_resource::{
        CommandEncoder, CommandEncoderDescriptor, Extent3d, PipelineCache, TextureDimension,
        TextureFormat, TextureUsages,
    },
    renderer::{RenderDevice, RenderQueue},
    texture::GpuImage,
};

use crate::shaders::BlockFxMaterial;
use crate::text::msdf::{
    BlockRenderMethod, GeometryVertex, MsdfBlockGeometry, MsdfBlockGlyphs,
    music_geometry_renderer::MusicGeometryRenderer,
    renderer::{ExtractedMsdfAtlas, MsdfBlockRenderer, MsdfBlockUniforms},
};
use crate::text::TextMetrics;
use crate::ui::theme::Theme;
use crate::view::ui_rtt::UiRttTexture;

/// Per-surface content version and text state for MSDF surfaces.
#[derive(Component)]
pub struct BlockScene {
    pub content_version: u64,
    pub last_built_version: u64,
    pub text: String,
    pub color: Color,
}

impl Default for BlockScene {
    fn default() -> Self {
        Self {
            content_version: 0,
            last_built_version: 0,
            text: String::new(),
            color: Color::WHITE,
        }
    }
}

/// Marker attached via [`msdf_surface_bundle`] so `resize_block_textures`
/// discovers every MSDF surface without a per-surface marker list.
#[derive(Component, Default)]
pub struct MsdfSurface;

/// Bundle of RTT, glyph, and material components for MSDF UI surfaces.
pub fn msdf_surface_bundle(material: Handle<BlockFxMaterial>) -> impl Bundle {
    (
        MsdfSurface,
        UiRttTexture::default(),
        MsdfBlockGlyphs::default(),
        BlockRenderMethod::Msdf,
        // Transparent ImageNode serves only as the handle slot for resize_rtt_texture;
        // BlockFxMaterial composites the premultiplied texture directly.
        ImageNode::default().with_color(Color::NONE),
        MaterialNode(material),
    )
}

/// Uploads a straight-alpha RGBA8 buffer as a static sampled `Rgba8UnormSrgb` image.
pub(crate) fn create_svg_raster_image(
    images: &mut Assets<Image>,
    width: u32,
    height: u32,
    rgba: Vec<u8>,
) -> Handle<Image> {
    let size = Extent3d {
        width: width.max(1),
        height: height.max(1),
        depth_or_array_layers: 1,
    };
    let mut image = Image::new(
        size,
        TextureDimension::D2,
        rgba,
        TextureFormat::Rgba8UnormSrgb,
        default(),
    );
    image.texture_descriptor.usage = TextureUsages::TEXTURE_BINDING | TextureUsages::COPY_DST;
    images.add(image)
}

pub(crate) const IMAGE_PLACEHOLDER_COLOR: Color = Color::srgb(0.2, 0.2, 0.25);

pub struct BlockRenderPlugin;

impl Plugin for BlockRenderPlugin {
    fn build(&self, app: &mut App) {
        app.insert_resource(GpuTextureLimits {
            max_texture_dim: FALLBACK_MAX_TEXTURE_DIM,
        });

        app.add_systems(Startup, init_msdf_atlas);

        app.add_systems(
            PostUpdate,
            resize_block_textures
                .after(bevy::ui::UiSystems::Layout)
                .after(crate::view::overlay::build_overlay_glyphs),
        );

        let Some(render_app) = app.get_sub_app_mut(RenderApp) else {
            return;
        };

        render_app
            .init_resource::<ExtractedMsdfAtlas>()
            .init_resource::<ExtractedMsdfBlockData>()
            .init_resource::<ExtractedMsdfRenderParams>()
            .add_systems(
                ExtractSchedule,
                (extract_msdf_atlas, extract_msdf_blocks, extract_msdf_render_params),
            )
            .add_systems(
                Render,
                render_msdf_block_textures
                    .in_set(RenderSystems::Render)
                    .run_if(|msdf: Res<ExtractedMsdfBlockData>| !msdf.items.is_empty()),
            );
    }

    fn finish(&self, app: &mut App) {
        let gpu_max = app
            .get_sub_app(RenderApp)
            .and_then(|render_app| {
                render_app
                    .world()
                    .get_resource::<RenderDevice>()
                    .map(|d| d.limits().max_texture_dimension_2d)
            })
            .unwrap_or(FALLBACK_MAX_TEXTURE_DIM);

        let max_dim = gpu_max.min(VELLO_MAX_TEXTURE_DIM);

        info!(
            "Block texture limit: {} (GPU: {}, Vello cap: {})",
            max_dim, gpu_max, VELLO_MAX_TEXTURE_DIM,
        );

        app.insert_resource(GpuTextureLimits {
            max_texture_dim: max_dim,
        });

        if let Some(render_app) = app.get_sub_app_mut(RenderApp) {
            let (renderer, geometry_renderer) = {
                let world = render_app.world();
                let device = world.resource::<RenderDevice>();
                let pipeline_cache = world.resource::<PipelineCache>();
                let asset_server = world.resource::<AssetServer>();
                (
                    MsdfBlockRenderer::init(device, pipeline_cache, asset_server),
                    MusicGeometryRenderer::init(pipeline_cache, asset_server),
                )
            };
            render_app.insert_resource(renderer);
            render_app.insert_resource(geometry_renderer);
            info!("Initialized MSDF block renderer in render world");
        }
    }
}

fn init_msdf_atlas(mut commands: Commands, mut images: ResMut<Assets<Image>>) {
    let dim = crate::text::msdf::MsdfAtlas::INITIAL_DIM;
    let atlas = crate::text::msdf::MsdfAtlas::new(&mut images, dim, dim);
    commands.insert_resource(atlas);
    info!("Initialized MSDF atlas ({dim}x{dim})");
}

const FALLBACK_MAX_TEXTURE_DIM: u32 = 8192;
const VELLO_MAX_TEXTURE_DIM: u32 = 8192;

#[derive(Resource, Clone, Copy)]
pub struct GpuTextureLimits {
    pub max_texture_dim: u32,
}

/// Rounds a logical dimension to a physical pixel boundary so `ui_rtt_texture_dims`'s
/// `ceil(logical * scale)` matches `built_width * scale` without aspect distortion.
pub(crate) fn round_to_physical_px(logical: f32, scale: f32) -> f32 {
    (logical * scale).round() / scale
}

/// Resizes RTT textures for all [`MsdfSurface`] entities after layout.
///
/// Note: Bevy prepares the `GpuImage` one frame after `Image` mutation, so
/// `render_msdf_block_textures` tolerates that one-frame gap.
pub fn resize_block_textures(
    mut block_query: Query<
        (&mut UiRttTexture, &MaterialNode<BlockFxMaterial>, &mut ImageNode),
        With<MsdfSurface>,
    >,
    text_metrics: Res<TextMetrics>,
    gpu_limits: Res<GpuTextureLimits>,
    mut images: ResMut<Assets<Image>>,
    mut fx_materials: ResMut<Assets<BlockFxMaterial>>,
) {
    let scale = text_metrics.scale_factor;
    let max_dim = gpu_limits.max_texture_dim;

    // Block cells: update material + ImageNode texture bindings.
    // Bevy prepares the GpuImage asynchronously: RenderAssetPlugin reacts to
    // AssetEvent::Modified/Created on the Image asset and (re)creates the
    // wgpu texture on its own schedule, one frame after this mutation lands
    // — there is no synchronous "ensure prepared" call here. Consumers that
    // read the GpuImage this same frame (e.g. render_msdf_block_textures)
    // must tolerate that one-frame gap.
    // MaterialNode's shader reads from the same texture for post-processing.
    for (mut texture, mat_node, mut image_node) in block_query.iter_mut() {
        let (built_width, built_height) = (texture.built_width, texture.built_height);
        let resized = crate::view::ui_rtt::resize_rtt_texture(
            &mut texture,
            &mut image_node,
            built_width,
            built_height,
            scale,
            max_dim,
            &mut images,
        );
        if resized && let Some(mut mat) = fx_materials.get_mut(&mat_node.0) {
            mat.texture = texture.image.clone();
        }
    }
}

/// Renders flat-colored geometry then MSDF glyphs into each surface's RTT texture.
/// Advances `last_rendered` only when all non-empty layers succeed.
pub fn render_msdf_block_textures(
    msdf_renderer: Option<Res<MsdfBlockRenderer>>,
    geometry_renderer: Option<Res<MusicGeometryRenderer>>,
    msdf_atlas: Res<ExtractedMsdfAtlas>,
    mut msdf_data: ResMut<ExtractedMsdfBlockData>,
    render_params: Res<ExtractedMsdfRenderParams>,
    device: Res<RenderDevice>,
    queue: Res<RenderQueue>,
    gpu_images: Res<RenderAssets<GpuImage>>,
    pipeline_cache: Res<PipelineCache>,
) {
    let (Some(msdf_renderer), Some(geometry_renderer)) = (msdf_renderer, geometry_renderer) else {
        return;
    };

    let items: Vec<_> = msdf_data.items.drain(..).collect();

    if items.is_empty() {
        return;
    }

    // One encoder for the whole frame's worth of dirty blocks — document-load
    // bursts can dirty dozens of blocks in a single frame, and each used to
    // create its own CommandEncoder and its own `queue.submit`. Encoding
    // every item into one encoder and submitting once collapses that to a
    // single submit per frame (zero submits if nothing actually encoded).
    let mut encoder: CommandEncoder = device.create_command_encoder(&CommandEncoderDescriptor {
        label: Some("msdf_block_batch_encoder"),
    });
    let mut encoded_any = false;

    for item in items {
        // Physical texture size (item.width/height) + the item's OWN
        // logical→physical scale, not the window scale: UI-node surfaces
        // size textures ceil(logical*window_scale) so the two agree, but
        // world-space MSDF panels (time well) allocate 1:1 textures whose
        // scale is 1.0 at any DPI (Fix 3 + per-surface scale — see
        // build_vertices' doc comment and msdf_item_scale).
        let geometry_vertices = MusicGeometryRenderer::build_vertices(
            &item.geometry,
            item.width as f32,
            item.height as f32,
            item.scale,
        );
        // Geometry has no atlas — unlike glyphs it never goes "pending",
        // so `geometry_vertices` is empty iff `item.geometry` was empty.
        let has_geometry = !geometry_vertices.is_empty();

        let glyph_vertices = if item.glyphs.is_empty() {
            Vec::new()
        } else {
            MsdfBlockRenderer::build_vertices(
                &item.glyphs,
                &msdf_atlas,
                item.width as f32,
                item.height as f32,
                item.scale,
                item.rainbow,
            )
        };
        // Unlike geometry, glyphs CAN be source-non-empty but
        // vertices-empty (every glyph is still atlas-pending) — that's a
        // "not ready yet", not a "nothing to draw", case.
        let has_glyphs = !glyph_vertices.is_empty();

        if !has_geometry && !has_glyphs {
            if item.glyphs.is_empty() {
                // Both layers are genuinely empty (not just pending) —
                // clear stale pixels.
                let cleared =
                    msdf_renderer.encode_clear(&mut encoder, &gpu_images, &item.image_handle);
                if cleared {
                    encoded_any = true;
                    msdf_data.last_rendered.insert(item.image_handle.id(), item.version);
                    msdf_data.skip_attempts.remove(&item.image_handle.id());
                } else {
                    // Same skip-tracking as the render path below: a one-frame
                    // GpuImage-not-ready is expected (asset prepare lag), but a
                    // clear that never lands must escalate, not spin silently.
                    let attempts = msdf_data
                        .skip_attempts
                        .entry(item.image_handle.id())
                        .or_insert(0);
                    *attempts += 1;
                    if *attempts > 2 {
                        warn!(
                            "MSDF clear skipped {} consecutive frames: {}x{} target_gpu not ready",
                            attempts, item.width, item.height,
                        );
                    }
                }
            }
            // Else: glyphs exist but are all still atlas-pending — skip
            // silently this frame, naturally retried next frame since
            // `last_rendered` stays behind `item.version`.
            continue;
        }

        // At least one layer has something to draw this frame. Each
        // non-empty layer must independently succeed before the item
        // counts as settled.
        let mut geometry_ok = !has_geometry;
        let mut glyph_ok = !has_glyphs;

        if has_geometry {
            // Geometry is always the first layer drawn to this texture
            // (nothing else precedes it), so it always clears.
            if geometry_renderer.encode_render(
                &device,
                &mut encoder,
                &pipeline_cache,
                &gpu_images,
                &item.image_handle,
                &geometry_vertices,
                true,
            ) {
                geometry_ok = true;
                encoded_any = true;
            }
        }

        if has_glyphs {
            let uniforms = MsdfBlockUniforms {
                resolution: [item.width as f32, item.height as f32],
                msdf_range: msdf_atlas.msdf_range,
                time: render_params.time,
                sdf_texel: [
                    1.0 / msdf_atlas.width as f32,
                    1.0 / msdf_atlas.height as f32,
                ],
                hint_amount: render_params.hint_amount,
                stem_darkening: render_params.stem_darkening,
                horz_scale: render_params.horz_scale,
                vert_scale: render_params.vert_scale,
                text_bias: render_params.text_bias,
                gamma_correction: render_params.gamma_correction,
            };

            // Clear only if a just-drawn geometry layer didn't already put
            // something in the texture first this frame.
            let clear = !(has_geometry && geometry_ok);
            if msdf_renderer.encode_render(
                &device,
                &mut encoder,
                &pipeline_cache,
                &gpu_images,
                &msdf_atlas.texture,
                &item.image_handle,
                &glyph_vertices,
                &uniforms,
                clear,
            ) {
                glyph_ok = true;
                encoded_any = true;
            }
        }

        if geometry_ok && glyph_ok {
            msdf_data
                .last_rendered
                .insert(item.image_handle.id(), item.version);
            msdf_data.skip_attempts.remove(&item.image_handle.id());
        } else {
            // A one-frame `target_gpu=false` here is the KNOWN-benign case:
            // Bevy prepares GpuImage from Image asset changes via
            // AssetEvent::Modified, which lands one frame after the Image
            // is created/resized (there's no synchronous "ensure prepared"
            // path — RenderAssetPlugin's prepare step runs on the render
            // schedule, not inline with the main-world mutation). At
            // document-load scale this fires ~100x/frame across newly
            // spawned blocks, so only escalate to `warn!` once it's
            // persisted past the expected one-frame delay; a single skip is
            // `debug!`.
            let attempts = msdf_data
                .skip_attempts
                .entry(item.image_handle.id())
                .or_insert(0);
            *attempts += 1;

            let geom_pipe_ok = pipeline_cache
                .get_render_pipeline(geometry_renderer.pipeline)
                .is_some();
            let glyph_pipe_ok = pipeline_cache
                .get_render_pipeline(msdf_renderer.pipeline)
                .is_some();
            let target_ok = gpu_images.get(&item.image_handle).is_some();
            let atlas_ok = gpu_images.get(&msdf_atlas.texture).is_some();

            let msg = format!(
                "MSDF render skipped (attempt {}): {}x{} \
                 geometry={}/{} (ok={}) glyphs={}/{} (ok={}) \
                 geom_pipeline={} glyph_pipeline={} target_gpu={} atlas_gpu={}",
                attempts,
                item.width, item.height,
                item.geometry.len(), geometry_vertices.len(), geometry_ok,
                item.glyphs.len(), glyph_vertices.len(), glyph_ok,
                geom_pipe_ok, glyph_pipe_ok, target_ok, atlas_ok,
            );
            if *attempts > 2 {
                warn!("{msg}");
            } else {
                debug!("{msg}");
            }
        }
    }

    if encoded_any {
        queue.submit([encoder.finish()]);
    }
}

struct ExtractedMsdfBlockItem {
    glyphs: Vec<crate::text::msdf::PositionedGlyph>,
    geometry: Vec<GeometryVertex>,
    image_handle: Handle<Image>,
    width: u32,
    height: u32,
    /// Per-surface `width / built_width` (window scale for UI nodes, 1.0 for world-space panels).
    scale: f32,
    version: u64,
    rainbow: bool,
}

fn msdf_item_scale(tex_width: u32, built_width: f32) -> f32 {
    if built_width > 0.0 {
        tex_width as f32 / built_width
    } else {
        1.0
    }
}

#[derive(Resource, Default)]
pub struct ExtractedMsdfBlockData {
    items: Vec<ExtractedMsdfBlockItem>,
    last_rendered: HashMap<AssetId<Image>, u64>,
    skip_attempts: HashMap<AssetId<Image>, u32>,
}

/// Extracted MSDF rendering parameters (from Theme + Time + TextMetrics).
#[derive(Resource, Clone)]
pub struct ExtractedMsdfRenderParams {
    pub hint_amount: f32,
    pub stem_darkening: f32,
    pub horz_scale: f32,
    pub vert_scale: f32,
    pub text_bias: f32,
    pub gamma_correction: f32,
    pub time: f32,
}

impl Default for ExtractedMsdfRenderParams {
    fn default() -> Self {
        Self {
            hint_amount: 0.0,
            stem_darkening: 0.0,
            horz_scale: 0.0,
            vert_scale: 0.0,
            text_bias: 0.0,
            gamma_correction: 0.0,
            time: 0.0,
        }
    }
}

/// Extract MSDF atlas data to the render world.
fn extract_msdf_atlas(
    mut extracted: ResMut<ExtractedMsdfAtlas>,
    atlas: Extract<Option<Res<crate::text::msdf::MsdfAtlas>>>,
) {
    let Some(atlas) = atlas.as_ref() else {
        return;
    };

    if extracted.version == atlas.version {
        return;
    }

    extracted.version = atlas.version;
    extracted.regions = atlas.regions.clone();
    extracted.texture = atlas.texture.clone();
    extracted.width = atlas.width;
    extracted.height = atlas.height;
    extracted.msdf_range = atlas.msdf_range;
}

/// Extract dirty MSDF blocks from the main world.
fn extract_msdf_blocks(
    mut extracted: ResMut<ExtractedMsdfBlockData>,
    query: Extract<
        Query<(
            &MsdfBlockGlyphs,
            Option<&MsdfBlockGeometry>,
            &UiRttTexture,
        )>,
    >,
) {
    extracted.items.clear();

    for (msdf_glyphs, msdf_geometry, texture) in query.iter() {
        let asset_id = texture.image.id();
        let last = extracted.last_rendered.get(&asset_id).copied().unwrap_or(0);
        if !should_extract_msdf_block(msdf_glyphs.version, msdf_glyphs.glyphs.is_empty(), last, texture) {
            continue;
        }

        // `MsdfBlockGeometry` is only ever populated for the block cells that
        // draw flat-colored shapes (ABC engraving, Diff bands) — every other
        // MSDF-glyph-bearing surface (role headers, the shell
        // dock/compose overlay/editor text, time-well cards) has no reason
        // to carry it, and mustn't be REQUIRED to just to satisfy this
        // query: that would silently drop them from extraction entirely
        // (a query mismatch, not a panic) the moment this component exists.
        let geometry_vertices = msdf_geometry.map(|g| g.vertices.clone()).unwrap_or_default();
        extracted.items.push(ExtractedMsdfBlockItem {
            glyphs: msdf_glyphs.glyphs.clone(),
            geometry: geometry_vertices,
            image_handle: texture.image.clone(),
            width: texture.width,
            height: texture.height,
            scale: msdf_item_scale(texture.width, texture.built_width),
            version: msdf_glyphs.version,
            rainbow: msdf_glyphs.rainbow,
        });
    }
}

/// Extract MSDF rendering params (theme + time) to the render world. The
/// logical→physical scale is per-surface (`ExtractedMsdfBlockItem::scale`),
/// not a global here — world-space panels and UI-node surfaces differ.
fn extract_msdf_render_params(
    mut extracted: ResMut<ExtractedMsdfRenderParams>,
    theme: Extract<Res<Theme>>,
    time: Extract<Res<Time>>,
) {
    extracted.hint_amount = theme.msdf_hint_amount;
    extracted.stem_darkening = theme.msdf_stem_darkening;
    extracted.horz_scale = theme.msdf_horz_scale;
    extracted.vert_scale = theme.msdf_vert_scale;
    extracted.text_bias = theme.msdf_text_bias;
    extracted.gamma_correction = theme.msdf_gamma_correction;
    extracted.time = time.elapsed_secs();
}

/// Returns true if an MSDF block should be extracted for rendering this frame.
///
/// A block needs extraction when its version has advanced past what was last rendered.
/// This includes blocks whose glyphs became empty — they still need a clear pass to
/// remove stale texture content. Version 0 means the block was never initialized.
fn should_extract_msdf_block(version: u64, _glyphs_empty: bool, last_rendered: u64, texture: &UiRttTexture) -> bool {
    if version == 0 || texture.width == 0 || texture.height == 0 {
        return false;
    }
    version > last_rendered
}

#[cfg(test)]
mod tests {
    use super::*;

    fn assert_surface_gets_renderable_texture(marker: impl Bundle) {
        use bevy::ecs::system::RunSystemOnce;

        let mut world = World::new();
        world.insert_resource(TextMetrics::default());
        world.insert_resource(GpuTextureLimits {
            max_texture_dim: FALLBACK_MAX_TEXTURE_DIM,
        });
        world.insert_resource(Assets::<Image>::default());
        let mut materials = Assets::<BlockFxMaterial>::default();
        let material = materials.add(BlockFxMaterial::default());
        world.insert_resource(materials);

        let surface = world.spawn((marker, msdf_surface_bundle(material))).id();
        // Simulate the post-layout state: a real build pass (sync_editor_text,
        // sync_block_content, ...) stamps a nonzero built size onto the
        // surface spawned above before resize ever runs.
        world.get_mut::<crate::view::ui_rtt::UiRttTexture>(surface).unwrap().built_width = 640.0;
        world.get_mut::<crate::view::ui_rtt::UiRttTexture>(surface).unwrap().built_height = 480.0;

        world
            .run_system_once(resize_block_textures)
            .expect("system runs");

        let rtt = world.get::<crate::view::ui_rtt::UiRttTexture>(surface).unwrap();
        assert!(
            rtt.width > 0 && rtt.height > 0,
            "surface not matched by resize_block_textures' MsdfSurface filter"
        );
        let image_node = world.get::<ImageNode>(surface).unwrap();
        let images = world.resource::<Assets<Image>>();
        let image = images
            .get(&image_node.image)
            .expect("ImageNode still points at the un-allocated placeholder");
        assert!(
            image
                .texture_descriptor
                .usage
                .contains(TextureUsages::RENDER_ATTACHMENT),
            "allocated texture is not renderable: {:?}",
            image.texture_descriptor.usage
        );
    }

    #[test]
    fn diff_surface_gets_renderable_texture() {
        assert_surface_gets_renderable_texture(crate::view::diff_view::render::DiffSurface);
    }

    #[test]
    fn editor_surface_gets_renderable_texture() {
        assert_surface_gets_renderable_texture(crate::view::editor::render::EditorSurface);
    }

    #[test]
    fn overlay_surface_gets_renderable_texture() {
        assert_surface_gets_renderable_texture(crate::view::components::MsdfOverlayText);
    }

    #[test]
    fn shell_dock_surface_gets_renderable_texture() {
        assert_surface_gets_renderable_texture(crate::view::shell_dock::MsdfShellDockText);
    }

    #[test]
    fn round_to_physical_px_is_exact_at_integer_scale() {
        assert_eq!(round_to_physical_px(100.0, 1.0), 100.0);
        assert_eq!(round_to_physical_px(100.4, 1.0), 100.0);
        assert_eq!(round_to_physical_px(100.6, 1.0), 101.0);
    }

    #[test]
    fn round_to_physical_px_lands_on_a_physical_pixel_at_fractional_scale() {
        for &(logical, scale) in &[
            (100.4_f32, 1.25_f32),
            (247.3, 1.5),
            (63.999, 2.0),
            (1.0, 1.3333334),
        ] {
            let rounded = round_to_physical_px(logical, scale);
            let physical = rounded * scale;
            assert!(
                (physical - physical.round()).abs() < 1e-3,
                "round_to_physical_px({logical}, {scale}) = {rounded} -> \
                 physical {physical} is not integer-pixel-aligned",
            );
        }
    }

    #[test]
    fn msdf_item_scale_is_window_scale_for_ui_surfaces() {
        assert_eq!(msdf_item_scale(512, 256.0), 2.0);
        assert_eq!(msdf_item_scale(384, 256.0), 1.5);
    }

    #[test]
    fn msdf_item_scale_is_one_for_world_space_panels() {
        assert_eq!(msdf_item_scale(256, 256.0), 1.0);
    }

    #[test]
    fn msdf_item_scale_survives_degenerate_build_width() {
        assert_eq!(msdf_item_scale(256, 0.0), 1.0);
    }

    #[test]
    fn unallocated_texture_waits_for_resize_before_extraction() {
        let texture = UiRttTexture::default();
        assert!(!should_extract_msdf_block(1, false, 0, &texture));
    }

    #[test]
    fn extract_normal_glyphs_with_advanced_version() {
        // Standard case: non-empty glyphs, version ahead of last render.
        assert!(should_extract_msdf_block(3, false, 2, &UiRttTexture { width: 1, height: 1, ..default() }));
    }

    #[test]
    fn skip_when_version_zero() {
        // Initial state — never had glyphs, nothing to render or clear.
        assert!(!should_extract_msdf_block(0, true, 0, &UiRttTexture { width: 1, height: 1, ..default() }));
        assert!(!should_extract_msdf_block(0, false, 0, &UiRttTexture { width: 1, height: 1, ..default() }));
    }

    #[test]
    fn skip_when_already_rendered() {
        // Version matches last_rendered — no work needed.
        assert!(!should_extract_msdf_block(5, false, 5, &UiRttTexture { width: 1, height: 1, ..default() }));
    }

    #[test]
    fn extract_empty_glyphs_when_version_advanced() {
        // THE BUG: text was "aaa", user backspaced to empty.
        // Version advanced (text changed) but glyphs are now empty.
        // Must still extract so the render pass can clear stale glyph pixels.
        assert!(should_extract_msdf_block(6, true, 3, &UiRttTexture { width: 1, height: 1, ..default() }));
    }

    #[test]
    fn skip_empty_glyphs_already_cleared() {
        // Empty glyphs at a version we already rendered (cleared).
        // No need to re-clear.
        assert!(!should_extract_msdf_block(6, true, 6, &UiRttTexture { width: 1, height: 1, ..default() }));
    }
}
