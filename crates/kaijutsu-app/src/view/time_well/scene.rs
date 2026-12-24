//! Time-well 3D scene: camera, root, screen toggle, billboarding, and card
//! motion. Owns everything that is *not* the keyed-join sync (which lives in
//! [`super::sync`]) and not the pure model (which lives in [`super::card`]).

use std::collections::{HashMap, HashSet};
use std::sync::LazyLock;

use bevy::prelude::*;
use kaijutsu_types::ContextId;
use kaijutsu_viz::layout::Band;

use super::card::CardData;
use crate::ui::screen::Screen;
use crate::view::scene_palette::ScenePalette;
use super::panel::create_msdf_panel;

// ============================================================================
// COMPONENTS
// ============================================================================

/// A context card entity in the well. All fields feed text layout, so
/// `Changed<Card>` triggers MSDF glyph re-layout. Shader-uniform-only state
/// lives on [`CardParams`].
#[derive(Component)]
pub struct Card {
    pub context_id: ContextId,
    pub data: CardData,
    /// Base render scale from this card's position on the vortex spiral.
    pub base_scale: f32,
    /// Live-tail lines for the selected card (`None` for unselected cards),
    /// written only on change to avoid extra glyph rebuilds.
    pub tail: Option<String>,
}

/// Shader-uniform-only card state, separated from [`Card`] so flipping flags
/// updates `WellCardMaterial.params` without triggering MSDF glyph re-layout.
#[derive(Component, Default)]
pub struct CardParams {
    pub status: Option<kaijutsu_types::Status>,
    pub selected: bool,
    /// Fork-ancestor of the current selection.
    pub in_lineage: bool,
    /// Endpoint (source or target) of a staged drift; drives the drift shimmer.
    pub drifting: bool,
}

/// Root placement entity for the time well subtree inside `RoomRoot`.
/// Does not own the camera (`RoomCamera` is shared).
/// `Default + Clone` are required by `bsn!`.
#[derive(Component, Default, Clone)]
pub struct TimeWellRoot;

/// Center-bottom reading slot rendering the current selection at readable size.
#[derive(Component, Default, Clone)]
pub struct ReadingCard;

/// Flat accretion disc lying on the room floor below the table plinth.
#[derive(Component, Default, Clone)]
pub struct EventHorizonDeck;

/// Magic-circle ring for one band (`0` = `Active` .. `N_BANDS-1` = `Recent`).
/// `Default` exists only for `bsn!`; spawns patch the ring index.
#[derive(Component, Default, Clone)]
pub struct TerraceRing(pub usize);

/// Event-horizon "+N" overflow count label lying on the horizon disc.
#[derive(Component, Default, Clone)]
pub struct HorizonLabel;

/// Target position eased toward by [`move_cards_toward_target`].
#[derive(Component)]
pub struct CardTarget(pub Vec3);

/// Discrete seat on a band ring; [`spin_rings`] derives [`CardTarget`] from it.
#[derive(Component)]
pub struct RingSeat {
    pub band: kaijutsu_viz::layout::Band,
    pub within_index: usize,
    pub ring_len: usize,
}

// ============================================================================
// RESOURCE
// ============================================================================

/// Persistent time-well state across frames.
#[derive(Resource)]
pub struct TimeWellState {
    pub join: kaijutsu_viz::join::Join<ContextId, kaijutsu_client::ContextInfo>,
    pub entities: HashMap<ContextId, Entity>,
    /// Shared quad mesh for every card (built lazily on first enter).
    pub card_mesh: Option<Handle<Mesh>>,
    /// Seated cards per ring indexed by [`kaijutsu_viz::layout::Band::index`].
    pub ring_cards: [Vec<ContextId>; super::card::N_BANDS],
    /// Count of contexts past the event horizon (demoted, concluded, or overflow).
    pub horizon_count: usize,
    /// Last seen non-archived context count; compared against `visible.len()`
    /// since horizon contexts do not enter `join`.
    pub last_seen_visible_count: usize,
    pub focused_ring: usize,
    pub ring_pos: usize,
    pub ring_rotation: [f32; super::card::N_BANDS],
    pub ring_rotation_target: [f32; super::card::N_BANDS],
    pub selected: Option<ContextId>,
    /// Whether the camera is dollied into the reading card.
    pub focused: bool,
    /// Per-context semantic cluster assignment from `get_clusters`.
    pub cluster_of: HashMap<ContextId, super::card::ClusterAssignment>,
    /// Contexts with an in-flight placement verb; prevents double-stepping before
    /// the next `DriftState` poll arrives.
    pub placement_pending: HashSet<ContextId>,
    /// Elevated looking-down shot of the well from above the mouth ring.
    pub hero: bool,
    /// Forces [`super::text::build_card_scenes`] to rebuild all rim cards on dive.
    pub card_text_dirty: bool,
    pub lineage_drape_material: Option<Handle<crate::shaders::TraceGlowMaterial>>,
}

impl TimeWellState {
    /// Marks `id` as having a placement verb in flight; returns `false` if one is already pending.
    pub fn begin_placement(&mut self, id: ContextId) -> bool {
        self.placement_pending.insert(id)
    }
}

impl Default for TimeWellState {
    fn default() -> Self {
        Self {
            join: kaijutsu_viz::join::Join::new(),
            entities: HashMap::new(),
            card_mesh: None,
            ring_cards: std::array::from_fn(|_| Vec::new()),
            horizon_count: 0,
            last_seen_visible_count: 0,
            focused_ring: 0,
            ring_pos: 0,
            ring_rotation: [0.0; super::card::N_BANDS],
            ring_rotation_target: [0.0; super::card::N_BANDS],
            selected: None,
            focused: false,
            cluster_of: HashMap::new(),
            placement_pending: HashSet::new(),
            hero: false,
            card_text_dirty: true,
            lineage_drape_material: None,
        }
    }
}

/// Rim-card geometry size in well units (1.6 aspect matching card texture).
pub const CARD_WIDTH: f32 = 120.0;
pub const CARD_HEIGHT: f32 = 75.0;

/// Rim-card block thickness along local Z so rear-facing cards show their back face.
pub const CARD_THICKNESS: f32 = 8.0;

pub const CARD_TEX_W: f32 = 256.0;
pub const CARD_TEX_H: f32 = 160.0;

pub const READING_TEX_W: f32 = 512.0;
pub const READING_TEX_H: f32 = 320.0;

pub const FOCUS_QUAD_W: f32 = 380.0;
pub const FOCUS_QUAD_H: f32 = 237.5;

/// Funnel-local position of the focus card (local +Z maps to world +Y under the placement).
pub const FOCUS_CARD_POS: Vec3 = Vec3::new(0.0, -40.0, 260.0);

const LABEL_QUAD_W: f32 = 120.0;
const LABEL_QUAD_H: f32 = 38.0;

pub const LABEL_TEX_W: f32 = 220.0;
pub const LABEL_TEX_H: f32 = 70.0;

/// Passive LDR brightness multiplier for the horizon count label.
const LABEL_DIM: f32 = 0.85;

/// Ring-deck quad side in funnel-local units (275 world-unit radius at 0.5 scale).
pub(super) const RING_DECK_SIZE: f32 = 1100.0;

/// Room floor (world y = 0) in funnel-local depth.
const HORIZON_FLOOR_DEPTH: f32 = -320.0;

/// Funnel-local depth of the event horizon disc, layered strictly between the
/// floor (`y = 0`) and the room's trace layer (`room::TRACE_Y`).
pub(super) const RING_DECK_DEPTH: f32 =
    HORIZON_FLOOR_DEPTH + (crate::view::room::TRACE_Y * 0.5) / STATION_CENTER_SCALE;

/// Terrace-ring quad side length as a multiple of ring radius.
const TERRACE_RING_QUAD_SCALE: f32 = 2.8;

const TERRACE_RING_BAND_HALF_WIDTH: f32 = 0.09;

const TERRACE_RING_SPIN_BASE: f32 = 0.13;
const TERRACE_RING_SPIN_STEP: f32 = 0.04;

const TERRACE_RING_ALPHA: f32 = 0.55;

const DIM_NONFOCUSED: f32 = 0.25;
const DIM_EASE_RATE: f32 = 6.0;

fn card_tilt(band: Band) -> f32 {
    match band {
        Band::Active => 0.0,
        Band::Recent => 0.0,
    }
}

const CARD_EASE_RATE: f32 = 8.0;

/// Snap-and-hold threshold so settled transforms/materials stop dirties each frame.
const SETTLE_EPS: f32 = 1e-4;

const CARD_SETTLE_DIST_SQ: f32 = 0.01;

const RING_SPIN_EASE_RATE: f32 = 6.0;

/// Rim-card orientation blend: `0.0` = camera billboard, `1.0` = ring-aligned.
const RING_ALIGN: f32 = 1.0;

/// Room-space similarity transform placing the well at the room center.
pub struct StationCenterPlacement {
    pub translation: Vec3,
    pub scale: f32,
    pub rotation: Quat,
}

#[cfg(test)]
pub const IDENTITY_PLACEMENT: StationCenterPlacement = StationCenterPlacement {
    translation: Vec3::ZERO,
    scale: 1.0,
    rotation: Quat::IDENTITY,
};

pub(super) const STATION_CENTER_SCALE: f32 = 0.5;

/// Lift above [`crate::view::room::TABLE_TOP_Y`] for the `Active` ring.
const STATION_CENTER_LIFT: f32 = 90.0;

/// Production placement seating the ring-carousel over the room's center table,
/// countering `WELL_TILT` so the net rotation lands at `-FRAC_PI_2` (rings parallel to floor).
pub static STATION_CENTER_PLACEMENT: LazyLock<StationCenterPlacement> = LazyLock::new(|| StationCenterPlacement {
    translation: Vec3::new(0.0, crate::view::room::TABLE_TOP_Y + STATION_CENTER_LIFT, 0.0),
    scale: STATION_CENTER_SCALE,
    rotation: Quat::from_rotation_x(-std::f32::consts::FRAC_PI_2 - super::card::WELL_TILT),
});

/// Maps a funnel-local `depth` through the real tilt + placement chain to world Y.
#[cfg(test)]
pub(super) fn world_y_at_depth(depth: f32) -> f32 {
    let local = super::card::well_tilt_quat() * Vec3::new(0.0, 0.0, depth);
    placement_to_room(&STATION_CENTER_PLACEMENT, local).y
}

/// Transform for [`TimeWellRoot`] placing the well subtree into room space.
pub fn placement_transform(p: &StationCenterPlacement) -> Transform {
    Transform::from_translation(p.translation)
        .with_rotation(p.rotation)
        .with_scale(Vec3::splat(p.scale))
}

/// Maps a well-local point to room space through `p`.
pub(crate) fn placement_to_room(p: &StationCenterPlacement, local: Vec3) -> Vec3 {
    p.translation + p.rotation * (local * p.scale)
}

/// Spawns the well's furniture (root placement, horizon disc, terrace rings,
/// focus card, and horizon label) under `parent`.
///
/// Static quad meshes use `meshes.add(...)` rather than `asset_value(...)` so
/// furniture is visible on the first frame instead of waiting for `PreUpdate`.
pub(crate) fn spawn_well_furniture(
    commands: &mut Commands,
    parent: Option<Entity>,
    state: &mut TimeWellState,
    palette: &ScenePalette,
    meshes: &mut Assets<Mesh>,
    materials: &mut Assets<crate::shaders::WellCardMaterial>,
    ring_materials: &mut Assets<crate::shaders::WellRingsMaterial>,
    terrace_ring_materials: &mut Assets<crate::shaders::TerraceRingMaterial>,
    images: &mut Assets<Image>,
) -> Entity {
    state.focused = false;

    if state.card_mesh.is_none() {
        state.card_mesh = Some(meshes.add(card_block_mesh()));
    }

    let deck_material = ring_materials.add(crate::shaders::WellRingsMaterial::new(
        ScenePalette::vec3(palette.gold).extend(1.0),
        ScenePalette::vec3(palette.neon).extend(1.0),
    ));
    let tilt = super::card::well_tilt_quat();
    let deck_pos = tilt * Vec3::new(0.0, 0.0, RING_DECK_DEPTH);

    let ring_geometry = super::card::terrace_ring_geometry();
    let ring_count = ring_geometry.len();
    let rings: Vec<_> = ring_geometry
        .into_iter()
        .enumerate()
        .map(|(k, (radius, depth))| {
            let side = TERRACE_RING_QUAD_SCALE * radius;
            let center_frac = radius / (side * 0.5);
            let inner_frac = center_frac - TERRACE_RING_BAND_HALF_WIDTH;
            let outer_frac = center_frac + TERRACE_RING_BAND_HALF_WIDTH;
            let spin_dir = if k % 2 == 0 { 1.0 } else { -1.0 };
            let spin_rate = TERRACE_RING_SPIN_BASE + TERRACE_RING_SPIN_STEP * k as f32;
            let ring_material = terrace_ring_materials.add(crate::shaders::TerraceRingMaterial::new(
                inner_frac,
                outer_frac,
                spin_rate,
                spin_dir,
                ScenePalette::vec3(palette.terrace),
                TERRACE_RING_ALPHA,
                k,
                ring_count,
                ScenePalette::vec3(palette.gold),
            ));
            let ring_mesh = meshes.add(Rectangle::new(side, side));
            terrace_ring_scene(k, ring_mesh, tilt * Vec3::new(0.0, 0.0, depth), tilt, ring_material)
        })
        .collect();

    let root_transform = placement_transform(&STATION_CENTER_PLACEMENT);
    let deck_mesh = meshes.add(Rectangle::new(RING_DECK_SIZE, RING_DECK_SIZE));
    let mut root_entity = commands.spawn_scene(bsn! {
        #TimeWellPlacement
        TimeWellRoot
        root_transform
        Visibility::Inherited
        Children [
            #EventHorizonDeck
            EventHorizonDeck
            Mesh3d({deck_mesh})
            MeshMaterial3d<crate::shaders::WellRingsMaterial>({deck_material})
            Transform { translation: {deck_pos}, rotation: {tilt} }
            Visibility::Inherited
            --
            {rings}
        ]
    });
    if let Some(p) = parent {
        root_entity.insert(ChildOf(p));
    }
    let root = root_entity.id();

    let (focus_image, panel) =
        create_msdf_panel(images, READING_TEX_W as u32, READING_TEX_H as u32);
    let focus_material = materials.add(crate::shaders::WellCardMaterial {
        texture: focus_image,
        accent: Vec4::ZERO,
        params: Vec4::ZERO,
        shape: card_shape(),
        border: Vec4::ZERO,
        dim: Vec4::new(1.0, 0.0, 0.0, 0.0),
    });
    // MSDF panel is an opaque bundle, so insert it onto the spawned scene entity.
    let focus_mesh = meshes.add(Rectangle::new(FOCUS_QUAD_W, FOCUS_QUAD_H));
    commands
        .spawn_scene(bsn! {
            #ReadingCard
            ReadingCard
            Mesh3d({focus_mesh})
            MeshMaterial3d<crate::shaders::WellCardMaterial>({focus_material})
            Transform { translation: {FOCUS_CARD_POS} }
            Visibility::Inherited
        })
        .insert((panel, ChildOf(root)));

    let (horizon_image, horizon_panel) =
        create_msdf_panel(images, LABEL_TEX_W as u32, LABEL_TEX_H as u32);
    let horizon_material = materials.add(crate::shaders::WellCardMaterial {
        texture: horizon_image,
        accent: Vec4::ZERO,
        params: Vec4::ZERO,
        shape: label_shape(),
        border: Vec4::ZERO,
        dim: Vec4::new(LABEL_DIM, 0.0, 0.0, 0.0),
    });
    let label_mesh = meshes.add(Rectangle::new(LABEL_QUAD_W, LABEL_QUAD_H));
    commands
        .spawn_scene(bsn! {
            #HorizonLabel
            HorizonLabel
            Mesh3d({label_mesh})
            MeshMaterial3d<crate::shaders::WellCardMaterial>({horizon_material})
            Transform { translation: {super::card::horizon_label_pos()} }
            Visibility::Inherited
        })
        .insert((horizon_panel, ChildOf(root)));

    info!("time-well: furniture spawned (room-center placement)");
    root
}

fn terrace_ring_scene(
    k: usize,
    mesh: Handle<Mesh>,
    translation: Vec3,
    rotation: Quat,
    material: Handle<crate::shaders::TerraceRingMaterial>,
) -> impl Scene {
    bsn! {
        TerraceRing({k})
        Mesh3d({mesh})
        MeshMaterial3d<crate::shaders::TerraceRingMaterial>({material})
        Transform { translation: {translation}, rotation: {rotation} }
        Visibility::Inherited
        Name({format!("TerraceRing{k}")})
    }
}

/// Clears stale entity maps on room entry while preserving ring navigation state.
pub fn arm_well(state: &mut TimeWellState, tracks: &mut super::rays::WellTracks) {
    state.entities.clear();
    state.join = kaijutsu_viz::join::Join::new();
    state.last_seen_visible_count = 0;
    // Prevents sync_track_rays's count fallback from matching stale entity IDs.
    tracks.clear_ray_entities();
}

/// Resets per-dive state on zoom-in while keeping ring focus/rotation intact.
pub fn arm_dive(state: &mut TimeWellState) {
    state.focused = false;
    state.placement_pending.clear();
    state.card_text_dirty = true;
    state.hero = false;
}

pub fn well_zoomed(room: &crate::view::room::RoomState) -> bool {
    room.zoomed == Some(crate::view::room::nav::Station::TimeWell)
}

/// Jumps directly to the zoomed time well from any screen (`Ctrl+A w` / gamepad Start).
pub fn handle_go_to_well(
    mut actions: MessageReader<crate::input::ActionFired>,
    screen: Res<State<Screen>>,
    mut next: ResMut<NextState<Screen>>,
    mut room: ResMut<crate::view::room::RoomState>,
    mut state: ResMut<TimeWellState>,
) {
    for crate::input::ActionFired { action, .. } in actions.read() {
        if !matches!(action, crate::input::Action::GoToWell) {
            continue;
        }

        let already_there = *screen.get() == Screen::Room
            && room.zoomed == Some(crate::view::room::nav::Station::TimeWell);
        if already_there {
            continue;
        }

        room.carousel = crate::view::room::nav::StationCarousel::new(
            crate::view::room::nav::Station::TimeWell,
        );
        room.zoomed = Some(crate::view::room::nav::Station::TimeWell);
        arm_dive(&mut state);
        if *screen.get() != Screen::Room {
            next.set(Screen::Room);
        }
    }
}

/// Ring-centric keyboard navigation for the zoomed time well (`WellZoomed`).
pub fn well_keyboard(
    mut actions: MessageReader<crate::input::ActionFired>,
    mut state: ResMut<TimeWellState>,
    mut switch: MessageWriter<crate::view::components::ContextSwitchRequested>,
    mut next: ResMut<NextState<Screen>>,
    drift: Res<crate::connection::drift::DriftState>,
    mut room: ResMut<crate::view::room::RoomState>,
    mut placements: MessageWriter<crate::commands::placement::PlacementRequested>,
) {
    use crate::input::Action;

    for crate::input::ActionFired { action, context } in actions.read() {
        if *context != crate::input::InputContext::WellZoomed {
            continue;
        }
        if state.hero {
            match action {
                Action::LevelDown => state.hero = false,
                Action::PopLevel => room.zoomed = None,
                _ => {}
            }
            continue;
        }

        match action {
            Action::JumpSeat(n) => {
                if let Some(&id) = state.ring_cards[state.focused_ring].get(*n) {
                    switch
                        .write(crate::view::components::ContextSwitchRequested { context_id: id });
                    next.set(Screen::Conversation);
                    return;
                }
            }

            Action::StepNext | Action::StepPrev => {
                let dir = if matches!(action, Action::StepNext) { 1 } else { -1 };
                let fr = state.focused_ring;
                let len = state.ring_cards.get(fr).map(|v| v.len()).unwrap_or(0);
                if len > 0 {
                    let pos = super::card::step_ring_pos(state.ring_pos, len, dir);
                    state.ring_pos = pos;
                    let cur = state.ring_rotation_target[fr];
                    state.ring_rotation_target[fr] =
                        super::card::spin_target_to_gate(cur, pos, len);
                    state.selected = state.ring_cards.get(fr).and_then(|v| v.get(pos)).copied();
                }
            }

            Action::LevelUp | Action::LevelDown => {
                let ud = if matches!(action, Action::LevelUp) { -1 } else { 1 };
                let fr = state.focused_ring as i32;
                let new_ring = (fr + ud).clamp(0, super::card::N_BANDS as i32 - 1) as usize;
                if new_ring != state.focused_ring {
                    let new_len = state.ring_cards.get(new_ring).map(|v| v.len()).unwrap_or(0);
                    let pos = super::card::carry_ring_pos(state.ring_pos, new_len);
                    state.focused_ring = new_ring;
                    state.ring_pos = pos;
                    let cur = state.ring_rotation_target[new_ring];
                    state.ring_rotation_target[new_ring] =
                        super::card::spin_target_to_gate(cur, pos, new_len.max(1));
                    state.selected = state
                        .ring_cards
                        .get(new_ring)
                        .and_then(|v| v.get(pos))
                        .copied();
                } else if ud == -1 && state.focused_ring == 0 {
                    state.hero = true;
                }
            }

            // First Activate focuses the reading card; second switches to the context.
            Action::Activate => {
                if state.focused {
                    if let Some(id) = state.selected {
                        switch.write(crate::view::components::ContextSwitchRequested {
                            context_id: id,
                        });
                        next.set(Screen::Conversation);
                    }
                } else if state.selected.is_some() {
                    state.focused = true;
                }
            }

            Action::PopLevel => {
                if state.focused {
                    state.focused = false;
                } else {
                    room.zoomed = None;
                }
            }

            Action::Promote | Action::Demote | Action::Conclude | Action::PauseToggle | Action::Archive => {
                use crate::commands::placement::PlacementKey;
                let Some(id) = state.selected else { continue };
                let key = match action {
                    Action::Promote => PlacementKey::Promote,
                    Action::Demote => PlacementKey::Demote,
                    Action::Conclude => PlacementKey::Conclude,
                    Action::Archive => PlacementKey::Archive,
                    _ if drift.contexts.iter().any(|c| c.id == id && c.paused_at.is_some()) => PlacementKey::Resume,
                    _ => PlacementKey::Pause,
                };
                if key != PlacementKey::Conclude && !state.begin_placement(id) {
                    info!("well: {} {} ignored — placement already in flight", key.verb(), id.short());
                    continue;
                }
                placements.write(crate::commands::placement::PlacementRequested { context_id: id, key });
                info!("well: {} {}", key.verb(), id.short());
            }

            Action::ActivateHorizon => {
                info!("horizon dive: not yet built (see docs/horizon-dive.md)");
            }

            _ => {}
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    #[test]
    fn reloading_the_scene_palette_recolors_existing_well_materials() {
        use crate::shaders::{TerraceRingMaterial, WellRingsMaterial};
        let mut app = App::new();
        app.init_resource::<ScenePalette>()
            .init_resource::<Assets<WellRingsMaterial>>()
            .init_resource::<Assets<TerraceRingMaterial>>()
            .add_systems(Update, sync_well_palette);
        let deck = app.world_mut().resource_mut::<Assets<WellRingsMaterial>>()
            .add(WellRingsMaterial::new(Vec4::ZERO, Vec4::ZERO));
        let terrace = app.world_mut().resource_mut::<Assets<TerraceRingMaterial>>()
            .add(TerraceRingMaterial::new(0.7, 0.9, 1.0, -1.0, Vec3::ZERO, 0.37, 1, 2, Vec3::ZERO));
        app.update();

        {
            let mut palette = app.world_mut().resource_mut::<ScenePalette>();
            palette.gold = LinearRgba::rgb(0.7, 0.9, 0.3);
            palette.neon = LinearRgba::rgb(0.2, 0.4, 0.8);
            palette.terrace = LinearRgba::rgb(0.4, 0.1, 0.2);
        }
        app.update();
        let deck_material = app.world().resource::<Assets<WellRingsMaterial>>().get(&deck).unwrap();
        let terrace_material = app.world().resource::<Assets<TerraceRingMaterial>>().get(&terrace).unwrap();
        assert_eq!(deck_material.core_color, Vec4::new(0.7, 0.9, 0.3, 1.0));
        assert_eq!(deck_material.ring_color, Vec4::new(0.2, 0.4, 0.8, 1.0));
        assert_eq!(terrace_material.color, Vec4::new(0.4, 0.1, 0.2, 0.37));
        assert_eq!(terrace_material.accent, Vec4::new(0.7, 0.9, 0.3, 0.0));
    }

    #[test]
    fn deck_ripple_starts_at_the_plinth_then_fades_toward_the_rim() {
        use crate::shaders::WellRingsMaterial;
        use super::super::activity::{RingActivity, MAX_RIPPLES, RIPPLE_LIFETIME};
        use super::super::live::WellBeatsRes;

        let mut app = App::new();
        app.init_resource::<RingActivity>()
            .init_resource::<WellBeatsRes>()
            .init_resource::<Assets<WellRingsMaterial>>()
            .add_systems(Update, sync_deck_material);
        let material = app.world_mut().resource_mut::<Assets<WellRingsMaterial>>()
            .add(WellRingsMaterial::new(Vec4::ONE, Vec4::ONE));
        app.world_mut().spawn((EventHorizonDeck, MeshMaterial3d(material.clone())));
        app.world_mut().resource_mut::<RingActivity>().ripple(std::f32::consts::FRAC_PI_2, 0.8);

        let packed = |app: &App| {
            app.world().resource::<Assets<WellRingsMaterial>>().get(&material).unwrap().ripples
        };
        let start = crate::view::room::TABLE_PLINTH_RADIUS / (RING_DECK_SIZE * STATION_CENTER_SCALE * 0.5);
        app.update();
        let first = packed(&app)[0];
        assert!(first.abs_diff_eq(Vec4::new(0.0, 1.0, start, 0.8), 1e-5), "{first:?}");

        app.world_mut().resource_mut::<RingActivity>().tick(RIPPLE_LIFETIME * 0.5);
        app.update();
        let middle = packed(&app)[0];
        assert!(middle.abs_diff_eq(Vec4::new(0.0, 1.0, (start + 1.0) * 0.5, 0.4), 1e-5), "{middle:?}");

        app.world_mut().resource_mut::<RingActivity>().tick(RIPPLE_LIFETIME);
        app.update();
        assert_eq!(packed(&app), [Vec4::ZERO; MAX_RIPPLES]);
    }

    #[test]
    fn a_finished_seated_turn_sends_one_ripple_toward_its_card() {
        use crate::connection::actor_plugin::ServerEventMessage;
        use kaijutsu_client::{ServerEvent, TurnCompletedStopReason, TurnOrigin};
        use super::super::activity::RingActivity;
        let seated = ContextId::new();
        let other = ContextId::new();
        let mut app = App::new();
        app.init_resource::<TimeWellState>().init_resource::<RingActivity>()
            .add_message::<ServerEventMessage>().add_systems(Update, ripple_on_finished_turn);
        let source = super::super::card::well_tilt_quat() * Vec3::new(0.0, 2.0, -3.0);
        let entity = app.world_mut().spawn((
            RingSeat { band: Band::Active, within_index: 1, ring_len: 4 },
            Transform::from_translation(source),
        )).id();
        app.world_mut().resource_mut::<TimeWellState>().entities.insert(seated, entity);
        for (context_id, stop_reason) in [
            (other, TurnCompletedStopReason::EndTurn),
            (seated, TurnCompletedStopReason::CancelledSoft),
            (seated, TurnCompletedStopReason::MaxTokens),
            (seated, TurnCompletedStopReason::EndTurn),
        ] {
            app.world_mut().write_message(ServerEventMessage(ServerEvent::TurnCompleted {
                turn_id: kaijutsu_types::TurnId::new(), context_id, principal_id: kaijutsu_types::PrincipalId::new(),
                output_block_id: None, stop_reason, origin: TurnOrigin::Autonomous,
            }));
        }
        app.update();
        let activity = app.world().resource::<RingActivity>();
        assert_eq!(activity.ripples.len(), 1);
        assert!((activity.ripples[0].angle - std::f32::consts::FRAC_PI_2).abs() < 1e-5);
    }

    /// Helper: the card mesh's positions, before worrying about which face.
    fn card_mesh_positions() -> Vec<[f32; 3]> {
        use bevy::mesh::VertexAttributeValues;
        match card_block_mesh().attribute(Mesh::ATTRIBUTE_POSITION) {
            Some(VertexAttributeValues::Float32x3(p)) => p.clone(),
            _ => panic!("card mesh must carry Float32x3 positions"),
        }
    }

    #[test]
    fn card_mesh_keeps_cuboid_bounds_and_stands_on_its_bottom_edge() {
        let pos = card_mesh_positions();
        assert!(!pos.is_empty(), "mesh must have vertices");

        let (mut max_x, mut min_y, mut max_y, mut max_z) =
            (f32::MIN, f32::MAX, f32::MIN, f32::MIN);
        for p in &pos {
            max_x = max_x.max(p[0].abs());
            min_y = min_y.min(p[1]);
            max_y = max_y.max(p[1]);
            max_z = max_z.max(p[2].abs());
        }

        assert!(
            (max_x - CARD_WIDTH * 0.5).abs() < 1e-3,
            "half-width should be {}, got {max_x}",
            CARD_WIDTH * 0.5
        );
        assert!(
            (max_z - CARD_THICKNESS * 0.5).abs() < 1e-3,
            "half-thickness should be {}, got {max_z}",
            CARD_THICKNESS * 0.5
        );
        // Origin at the bottom edge: y spans 0..CARD_HEIGHT after the shift.
        assert!(min_y.abs() < 1e-3, "bottom edge should sit at y=0, got {min_y}");
        assert!(
            (max_y - CARD_HEIGHT).abs() < 1e-3,
            "top edge should sit at y={CARD_HEIGHT}, got {max_y}"
        );
    }

    #[test]
    fn card_mesh_corners_are_rounded_not_square() {
        let shape = card_shape();
        let radius = (shape.y + shape.w) * CARD_HEIGHT;
        assert!(radius > 1.0, "test is vacuous unless the radius is real");

        let (hw, hh) = (CARD_WIDTH * 0.5, CARD_HEIGHT * 0.5);
        // Corners in the mesh's own (bottom-edge-origin) space.
        let corners = [
            Vec2::new(hw, 0.0),
            Vec2::new(-hw, 0.0),
            Vec2::new(hw, CARD_HEIGHT),
            Vec2::new(-hw, CARD_HEIGHT),
        ];
        // A vertex may come no closer to a square corner than the arc does.
        // The arc's nearest approach is radius * (1 - 1/sqrt(2)).
        let min_gap = radius * (1.0 - std::f32::consts::FRAC_1_SQRT_2) * 0.9;

        for p in card_mesh_positions() {
            let v = Vec2::new(p[0], p[1]);
            for c in corners {
                assert!(
                    v.distance(c) > min_gap,
                    "vertex {v:?} sits in the square corner {c:?} — silhouette is not rounded"
                );
            }
        }

        // Every rim vertex must lie *on* that rounded rect's boundary — the same
        // SDF `well_card.wesl` evaluates, so mesh and shader describe one shape.
        // (The two fan centres are the only interior vertices.)
        let sd_round_box = |p: Vec2, b: Vec2, r: f32| {
            let q = p.abs() - b + Vec2::splat(r);
            q.max(Vec2::ZERO).length() + q.x.max(q.y).min(0.0) - r
        };
        let b = Vec2::new(hw, hh);
        let mut rim = 0;
        for p in card_mesh_positions() {
            // Back to centred coords: the mesh stands on its bottom edge.
            let v = Vec2::new(p[0], p[1] - hh);
            if v.length() < 1e-3 {
                continue; // fan centre
            }
            rim += 1;
            let d = sd_round_box(v, b, radius);
            assert!(
                d.abs() < 1e-2,
                "vertex {v:?} is {d} off the rounded-rect boundary the shader draws"
            );
        }
        assert!(rim > 8, "expected a real rim, got {rim} vertices");
    }

    #[test]
    fn card_mesh_triangles_all_face_outward() {
        use bevy::mesh::{Indices, VertexAttributeValues};
        let mesh = card_block_mesh();

        let Some(VertexAttributeValues::Float32x3(pos)) = mesh.attribute(Mesh::ATTRIBUTE_POSITION)
        else {
            panic!("positions");
        };
        let Some(VertexAttributeValues::Float32x3(nrm)) = mesh.attribute(Mesh::ATTRIBUTE_NORMAL)
        else {
            panic!("normals");
        };
        let Some(Indices::U32(idx)) = mesh.indices() else {
            panic!("u32 indices");
        };
        assert_eq!(idx.len() % 3, 0, "triangle list must be whole triangles");

        let mut checked = 0;
        for tri in idx.chunks_exact(3) {
            let (a, b, c) = (
                Vec3::from_array(pos[tri[0] as usize]),
                Vec3::from_array(pos[tri[1] as usize]),
                Vec3::from_array(pos[tri[2] as usize]),
            );
            let geometric = (b - a).cross(c - a);
            // Degenerate slivers carry no winding information; skip them.
            if geometric.length() < 1e-6 {
                continue;
            }
            // Authored outward direction for this triangle.
            let authored = (Vec3::from_array(nrm[tri[0] as usize])
                + Vec3::from_array(nrm[tri[1] as usize])
                + Vec3::from_array(nrm[tri[2] as usize]))
                / 3.0;
            assert!(
                geometric.normalize().dot(authored.normalize()) > 0.0,
                "triangle {tri:?} winds inward — back-face culling would hide it"
            );
            checked += 1;
        }
        assert!(checked > 20, "expected a real mesh, checked {checked} triangles");
    }

    #[test]
    fn card_mesh_tags_edges_with_sentinel_uvs_and_faces_with_real_ones() {
        use bevy::mesh::VertexAttributeValues;
        let mesh = card_block_mesh();
        let Some(VertexAttributeValues::Float32x2(uvs)) = mesh.attribute(Mesh::ATTRIBUTE_UV_0)
        else {
            panic!("card mesh must carry Float32x2 uvs");
        };

        let sentinels = uvs.iter().filter(|uv| uv[0] < -0.5).count();
        let faces = uvs.len() - sentinels;
        assert!(sentinels > 0, "the slab edge must be tagged for the shader");
        assert!(faces > 0, "the card faces must carry real uvs");

        for uv in uvs {
            if uv[0] < -0.5 {
                assert_eq!(*uv, [-1.0, -1.0], "sentinel must be the exact tag");
            } else {
                assert!(
                    (0.0..=1.0).contains(&uv[0]) && (0.0..=1.0).contains(&uv[1]),
                    "face uv {uv:?} escapes the panel texture"
                );
            }
        }
    }

    #[test]
    fn begin_placement_guards_per_context_until_cleared() {
        let mut state = TimeWellState::default();
        let a = ContextId::new();
        let b = ContextId::new();

        assert!(state.begin_placement(a), "first verb on a context fires");
        assert!(!state.begin_placement(a), "repeat before the poll is refused");
        assert!(state.begin_placement(b), "another context is unaffected");

        state.placement_pending.clear();
        assert!(state.begin_placement(a));
    }

    #[test]
    fn identity_placement_transform_is_the_identity() {
        let tf = placement_transform(&IDENTITY_PLACEMENT);
        assert_eq!(tf.translation, Vec3::ZERO);
        assert_eq!(tf.rotation, Quat::IDENTITY);
        assert_eq!(tf.scale, Vec3::ONE);
    }

    #[test]
    fn identity_placement_to_room_is_a_no_op() {
        let p = Vec3::new(12.0, -34.0, 56.0);
        assert_eq!(placement_to_room(&IDENTITY_PLACEMENT, p), p);
    }

    #[test]
    fn station_center_placement_scale_shrinks_the_mouth_not_grows_it() {
        assert!(STATION_CENTER_PLACEMENT.scale > 0.0, "scale must be positive");
        assert!(STATION_CENTER_PLACEMENT.scale < 1.0, "scale should shrink the well, not grow it");
    }

    #[test]
    fn station_center_placement_seats_above_the_room_table() {
        let net_x_angle = STATION_CENTER_PLACEMENT.rotation.to_euler(EulerRot::XYZ).0
            + super::super::card::WELL_TILT;
        assert!(
            (net_x_angle - (-std::f32::consts::FRAC_PI_2)).abs() < 1e-5,
            "net rotation (placement + the well's own tilt) should land the deck flat: {net_x_angle}"
        );
        assert_eq!(STATION_CENTER_PLACEMENT.translation.x, 0.0);
        assert_eq!(STATION_CENTER_PLACEMENT.translation.z, 0.0);
        assert!(
            STATION_CENTER_PLACEMENT.translation.y > crate::view::room::TABLE_TOP_Y,
            "the placement must lift the well above the table's own top face, not just to it"
        );
    }

    #[test]
    fn every_band_ring_hangs_above_the_room_floor_and_its_table() {
        for band in kaijutsu_viz::layout::ALL_BANDS {
            let (_radius, depth) = super::super::card::band_ring(band);
            let y = world_y_at_depth(depth);
            assert!(
                y > crate::view::room::TABLE_TOP_Y,
                "{band:?}'s ring sits at world y={y}, at or below the tabletop \
                 ({}) — a card ring must hang over the table, never inside it",
                crate::view::room::TABLE_TOP_Y
            );
        }
    }

    #[test]
    fn the_horizon_floor_depth_is_the_room_floor() {
        let y = world_y_at_depth(HORIZON_FLOOR_DEPTH);
        assert!(y.abs() < 1e-3, "HORIZON_FLOOR_DEPTH must map to world y=0, got {y}");
    }

    #[test]
    fn the_event_horizon_deck_lies_between_the_floor_and_the_rooms_trace_layer() {
        let deck_y = world_y_at_depth(RING_DECK_DEPTH);
        assert!(
            deck_y > 0.0,
            "the deck must clear the room floor, not sink into or below it: {deck_y}"
        );
        assert!(
            deck_y < crate::view::room::TRACE_Y,
            "…and stay under the room's trace layer ({}), or it lands in that \
             plane / buries the gold inlay: {deck_y}",
            crate::view::room::TRACE_Y
        );
        for band in kaijutsu_viz::layout::ALL_BANDS {
            let (_radius, depth) = super::super::card::band_ring(band);
            assert!(
                deck_y < world_y_at_depth(depth),
                "the horizon must lie below {band:?}'s ring"
            );
        }
    }

    #[test]
    fn well_zoomed_true_only_when_the_room_is_zoomed_onto_the_well() {
        let mut room = crate::view::room::RoomState::default();
        assert!(!well_zoomed(&room), "unzoomed room is not well-zoomed");
        room.zoomed = Some(crate::view::room::nav::Station::TimeWell);
        assert!(well_zoomed(&room), "zoomed on TimeWell IS well-zoomed");
    }

    pub(crate) fn minimal_ctx(id: ContextId) -> kaijutsu_client::ContextInfo {
        kaijutsu_client::ContextInfo {
            id,
            label: "x".into(),
            forked_from: None,
            provider: String::new(),
            model: String::new(),
            created_at: 0,
            trace_id: [0u8; 16],
            fork_kind: None,
            archived: false,
            concluded_at: None,
            keywords: Vec::new(),
            top_block_preview: None,
            live_status: kaijutsu_types::Status::Pending,
            last_activity_at: None,
            track_id: None,
            promoted_at: None,
            demoted_at: None,
            paused_at: None,
            context_window: None,
            context_used_tokens: None,
            context_used_pct: None,
            background_running_count: 0,
            background_oldest_running_started_at: None,
            background_last_finished_at: None,
            background_last_finished_status: None,
            background_last_exit_code: None,
            origin_host: None,
            cwd: None,
            last_call_at: None,
            cache_read_tokens: None,
            cache_write_tokens: None,
            cache_ttl_secs: None,
            input_tokens: None,
            cost: None,
            side_costs: Vec::new(),
            performer: None,
            performed_by_person: false,
            is_root_console: false,
            is_console: false,
            is_mcp_session: false,
            hud: Default::default(),
        }
    }

    fn persisted_after_a_room_visit() -> (TimeWellState, super::super::rays::WellTracks) {
        let mut state = TimeWellState::default();
        let id = ContextId::new();
        state.entities.insert(id, Entity::PLACEHOLDER);
        state.join.reconcile(std::iter::once((id, minimal_ctx(id))));
        state.last_seen_visible_count = 3;
        (state, super::super::rays::WellTracks::default())
    }

    #[test]
    fn arm_well_clears_the_dangling_entity_map_and_join() {
        let (mut state, mut tracks) = persisted_after_a_room_visit();
        assert!(!state.entities.is_empty());
        assert_eq!(state.join.len(), 1);

        arm_well(&mut state, &mut tracks);

        assert!(state.entities.is_empty(), "the stale entity map must clear");
        assert_eq!(state.join.len(), 0, "the join resets so sync_time_well rebuilds from scratch");
        assert_eq!(
            state.last_seen_visible_count, 0,
            "forces sync_time_well to re-run even if the visible count hasn't changed"
        );
    }

    #[test]
    fn arm_well_leaves_ring_centric_nav_state_untouched() {
        let (mut state, mut tracks) = persisted_after_a_room_visit();
        state.focused_ring = super::super::card::N_BANDS - 1;
        state.ring_pos = 5;
        let before = (state.focused_ring, state.ring_pos);

        arm_well(&mut state, &mut tracks);

        assert_eq!((state.focused_ring, state.ring_pos), before);
    }

    #[test]
    fn arm_dive_resets_focus_and_placement_pending_but_not_ring_rotation() {
        let mut state = TimeWellState {
            focused: true,
            ..Default::default()
        };
        state.placement_pending.insert(ContextId::new());
        state.ring_rotation[0] = 1.23;
        state.ring_rotation_target[0] = 4.56;
        state.card_text_dirty = false;

        arm_dive(&mut state);

        assert!(!state.focused, "a fresh dive starts at the ring overview, not mid-focus");
        assert!(state.placement_pending.is_empty(), "a stale in-flight guard must not block this dive");
        assert_eq!(state.ring_rotation[0], 1.23, "ring position persists across zoom out/in");
        assert_eq!(
            state.ring_rotation_target[0], 4.56,
            "the target must NOT be reset alone — an unpaired reset would spin the ring on every dive"
        );
        assert!(state.card_text_dirty, "arm_dive must arm a card-text rebuild for the dived-only text system");
    }

    #[test]
    fn arm_dive_resets_hero_so_a_re_dive_never_starts_stuck_in_the_hero_pose() {
        let mut state = TimeWellState {
            hero: true,
            ..Default::default()
        };

        arm_dive(&mut state);

        assert!(!state.hero, "a fresh dive must never start parked in the hero pose");
    }

    #[test]
    fn ring_dim_factor_is_full_bright_everywhere_at_room_scale() {
        for band in 0..super::super::card::N_BANDS {
            assert_eq!(
                ring_dim_factor(false, 2, band),
                1.0,
                "band {band} must be full-bright when unzoomed"
            );
        }
    }

    #[test]
    fn ring_dim_factor_dims_only_the_unfocused_bands_when_zoomed() {
        let focused = 1;
        assert_eq!(ring_dim_factor(true, focused, focused), 1.0, "the focused band stays full-bright");
        assert_eq!(ring_dim_factor(true, focused, 0), DIM_NONFOCUSED, "a different band dims");
    }

    #[test]
    fn horizon_label_shows_at_room_scale_by_default_and_always_in_the_dive() {
        assert!(horizon_label_visible(true), "the dive always shows the count");
        assert_eq!(
            horizon_label_visible(false),
            HORIZON_LABEL_AT_ROOM_SCALE,
        );
    }

    #[test]
    fn effective_selection_passes_through_while_zoomed() {
        let id = ContextId::new();
        assert_eq!(effective_selection(true, Some(id)), Some(id), "zoomed: the real selection shows");
        assert_eq!(effective_selection(true, None), None, "zoomed with nothing selected stays None");
    }

    #[test]
    fn effective_selection_is_none_at_room_scale_even_with_a_persisted_selection() {
        let id = ContextId::new();
        assert_eq!(
            effective_selection(false, Some(id)),
            None,
            "a persisted selection must not leak into room-scale overlays"
        );
    }

    #[test]
    fn selection_scale_target_pops_only_when_selected() {
        assert_eq!(selection_scale_target(2.0, true), 2.0 * 1.35, "selected pops by 1.35x its base");
        assert_eq!(selection_scale_target(2.0, false), 2.0, "unselected settles at its own base scale");
    }

    /// Requires `AssetPlugin` + `ScenePlugin` since `spawn_scene` resolves via `AssetServer`.
    #[test]
    fn spawn_well_furniture_builds_the_whole_scene_under_one_root() {
        use bevy::asset::AssetPlugin;
        use bevy::ecs::system::RunSystemOnce;
        use bevy::scene::ScenePlugin;
        use crate::shaders::{TerraceRingMaterial, WellCardMaterial, WellRingsMaterial};

        let mut app = App::new();
        app.add_plugins((bevy::app::TaskPoolPlugin::default(), AssetPlugin::default(), ScenePlugin))
            .init_asset::<Mesh>()
            .init_asset::<Image>()
            .init_resource::<TimeWellState>()
            .init_resource::<ScenePalette>()
            .insert_resource(Assets::<WellCardMaterial>::default())
            .insert_resource(Assets::<WellRingsMaterial>::default())
            .insert_resource(Assets::<TerraceRingMaterial>::default());

        #[allow(clippy::too_many_arguments)]
        fn spawn(
            mut commands: Commands,
            mut state: ResMut<TimeWellState>,
            palette: Res<ScenePalette>,
            mut meshes: ResMut<Assets<Mesh>>,
            mut card_mats: ResMut<Assets<WellCardMaterial>>,
            mut ring_mats: ResMut<Assets<WellRingsMaterial>>,
            mut terrace_mats: ResMut<Assets<TerraceRingMaterial>>,
            mut images: ResMut<Assets<Image>>,
        ) {
            spawn_well_furniture(
                &mut commands,
                None,
                &mut state,
                &palette,
                &mut meshes,
                &mut card_mats,
                &mut ring_mats,
                &mut terrace_mats,
                &mut images,
            );
        }
        app.world_mut().run_system_once(spawn).unwrap();

        /// Every entity carrying marker `T`, in spawn order.
        fn tagged<T: Component>(app: &mut App) -> Vec<Entity> {
            let mut q = app.world_mut().query_filtered::<Entity, With<T>>();
            q.iter(app.world()).collect()
        }
        /// The one entity carrying marker `T`.
        fn only<T: Component>(app: &mut App) -> Entity {
            let found = tagged::<T>(app);
            assert_eq!(found.len(), 1, "expected exactly one {}", core::any::type_name::<T>());
            found[0]
        }
        /// Name / parent / mesh / visibility, the four things every piece of
        /// furniture must come out of the scene with.
        fn check(world: &World, name: &str, root: Entity, entity: Entity) {
            let e = world.entity(entity);
            assert_eq!(e.get::<Name>().map(|n| n.to_string()), Some(name.to_string()));
            assert_eq!(
                e.get::<ChildOf>().map(|c| c.parent()),
                Some(root),
                "{name} must hang off the placement root"
            );
            assert!(e.contains::<Mesh3d>(), "{name} must carry its quad mesh");
            assert_eq!(
                e.get::<Visibility>().copied(),
                Some(Visibility::Inherited),
                "{name} must inherit the root's visibility"
            );
        }

        let root = only::<TimeWellRoot>(&mut app);
        let deck = only::<EventHorizonDeck>(&mut app);
        let card = only::<ReadingCard>(&mut app);
        let label = only::<HorizonLabel>(&mut app);
        let rings = tagged::<TerraceRing>(&mut app);
        let ring_count = super::super::card::terrace_ring_geometry().len();

        let world = app.world();
        assert_eq!(
            world.entity(root).get::<Name>().map(|n| n.to_string()),
            Some("TimeWellPlacement".to_string()),
            "the root keeps the name the debugger and patch bay convention expect"
        );
        assert_eq!(
            world.entity(root).get::<Transform>().copied(),
            Some(placement_transform(&STATION_CENTER_PLACEMENT)),
            "the room-center placement survives the bsn! rewrite"
        );

        // Every piece of furniture hangs off the root — that ONE recursive
        // despawn is the whole teardown.
        let children = world.entity(root).get::<Children>().expect("root has children");
        assert_eq!(children.len(), 3 + ring_count, "deck + rings + reading card + label");

        check(world, "EventHorizonDeck", root, deck);
        check(world, "ReadingCard", root, card);
        check(world, "HorizonLabel", root, label);
        assert_eq!(
            world.entity(card).get::<Transform>().map(|t| t.translation),
            Some(FOCUS_CARD_POS),
            "the reading card sits at the well's mouth"
        );
        assert_eq!(
            world.entity(label).get::<Transform>().map(|t| t.translation),
            Some(super::super::card::horizon_label_pos()),
            "the horizon label lies on the disc"
        );

        // The MSDF panel bundle is the piece `bsn!` could not express — assert
        // it really did get inserted on top of the two scenes that need it.
        for (what, e) in [("reading card", card), ("horizon label", label)] {
            assert!(
                world.entity(e).contains::<crate::view::ui_rtt::UiRttTexture>(),
                "{what} must still carry its MSDF panel bundle"
            );
        }

        // One ring per band-geometry entry, each carrying ITS index — the field
        // `dim_nonfocused_rings` reads, and the one thing `bsn!`'s `Default` for
        // `TerraceRing` would silently zero if the patch were ever dropped.
        let mut bands: Vec<usize> =
            rings.iter().map(|e| world.entity(*e).get::<TerraceRing>().unwrap().0).collect();
        bands.sort_unstable();
        assert_eq!(
            bands,
            (0..ring_count).collect::<Vec<_>>(),
            "every band ring spawns exactly once, with its own index"
        );
        for entity in rings {
            let k = world.entity(entity).get::<TerraceRing>().unwrap().0;
            check(world, &format!("TerraceRing{k}"), root, entity);
        }
    }
}

// ============================================================================
// PER-FRAME SYSTEMS
// ============================================================================

/// Active selection when zoomed into the well (`None` at room scale so overlays
/// clear on zoom-out while preserving `state.selected`).
pub(super) fn effective_selection(zoomed: bool, selected: Option<ContextId>) -> Option<ContextId> {
    if zoomed { selected } else { None }
}

fn selection_scale_target(base: f32, is_selected: bool) -> f32 {
    if is_selected { base * 1.35 } else { base }
}

/// Scales each rim card toward its spiral base size, popping the selected one.
/// Runs ambiently so cards ease back to base scale on zoom-out.
pub fn highlight_selection(
    room: Res<crate::view::room::RoomState>,
    state: Res<TimeWellState>,
    mut cards: Query<(&Card, &mut CardParams, &mut Transform)>,
) {
    let selected = effective_selection(well_zoomed(&room), state.selected);
    for (card, mut params, mut tf) in cards.iter_mut() {
        let is_sel = Some(card.context_id) == selected;

        if params.selected != is_sel {
            params.selected = is_sel;
        }

        let target = selection_scale_target(card.base_scale, is_sel);
        let s = tf.scale.x;
        if (s - target).abs() > SETTLE_EPS {
            let eased = s + (target - s) * 0.25;
            let next = if (eased - target).abs() <= SETTLE_EPS { target } else { eased };
            tf.scale = Vec3::splat(next);
        } else if s != target {
            tf.scale = Vec3::splat(target);
        }
    }
}

/// Flags fork-ancestors of the active selection for the lineage ring overlay.
pub fn highlight_lineage(
    room: Res<crate::view::room::RoomState>,
    state: Res<TimeWellState>,
    mut cards: Query<(&Card, &mut CardParams)>,
) {
    use std::collections::HashSet;
    let lineage: HashSet<ContextId> = match effective_selection(well_zoomed(&room), state.selected) {
        Some(sel) => super::card::ancestors(sel, |id| {
            state.join.get(&id).and_then(|c| c.forked_from)
        }),
        None => HashSet::new(),
    };
    for (card, mut params) in cards.iter_mut() {
        let in_lin = lineage.contains(&card.context_id);
        if params.in_lineage != in_lin {
            params.in_lineage = in_lin;
        }
    }
}

/// Flags cards that are endpoints of a staged drift to drive the shimmer uniform.
pub fn highlight_drift(
    drift: Res<crate::connection::drift::DriftState>,
    mut cards: Query<(&Card, &mut CardParams)>,
) {
    let drifting = super::card::drift_endpoints(&drift.staged);
    for (card, mut params) in cards.iter_mut() {
        let is_drifting = drifting.contains(&card.context_id);
        if params.drifting != is_drifting {
            params.drifting = is_drifting;
        }
    }
}

/// Shows the reading card only while zoomed into the well and focused on a card.
pub fn sync_focus_card_visibility(
    room: Res<crate::view::room::RoomState>,
    state: Res<TimeWellState>,
    mut card: Query<&mut Visibility, With<ReadingCard>>,
) {
    let want = if well_zoomed(&room) && state.focused {
        Visibility::Inherited
    } else {
        Visibility::Hidden
    };
    if let Ok(mut vis) = card.single_mut()
        && *vis != want
    {
        *vis = want;
    }
}

const HORIZON_LABEL_AT_ROOM_SCALE: bool = true;

fn horizon_label_visible(zoomed: bool) -> bool {
    zoomed || HORIZON_LABEL_AT_ROOM_SCALE
}

pub fn apply_horizon_label_lod(
    room: Res<crate::view::room::RoomState>,
    mut label: Query<&mut Visibility, With<HorizonLabel>>,
) {
    let want = if horizon_label_visible(well_zoomed(&room)) {
        Visibility::Inherited
    } else {
        Visibility::Hidden
    };
    if let Ok(mut vis) = label.single_mut()
        && *vis != want
    {
        *vis = want;
    }
}

/// A natural turn ending sends a single wave toward the card's current bearing.
pub fn ripple_on_finished_turn(
    mut events: MessageReader<crate::connection::actor_plugin::ServerEventMessage>,
    state: Res<TimeWellState>,
    seats: Query<&Transform, With<RingSeat>>,
    mut activity: ResMut<super::activity::RingActivity>,
) {
    use kaijutsu_client::{ServerEvent, TurnCompletedStopReason};
    for event in events.read() {
        match &event.0 {
            ServerEvent::TurnCompleted { context_id, stop_reason: TurnCompletedStopReason::EndTurn, .. } => {
                if let Some(entity) = state.entities.get(context_id)
                    && let Ok(seat) = seats.get(*entity)
                {
                    let pos = super::card::well_tilt_quat().inverse() * seat.translation;
                    activity.ripple(pos.y.atan2(pos.x), 1.0);
                }
            }
            ServerEvent::Reconnected => activity.ripples.clear(),
            _ => {}
        }
    }
}

pub fn sync_well_palette(
    palette: Res<ScenePalette>,
    mut decks: ResMut<Assets<crate::shaders::WellRingsMaterial>>,
    mut terraces: ResMut<Assets<crate::shaders::TerraceRingMaterial>>,
) {
    if !palette.is_changed() { return; }
    let gold = ScenePalette::vec3(palette.gold);
    for (_, deck) in decks.iter_mut() {
        deck.core_color = gold.extend(1.0);
        deck.ring_color = ScenePalette::vec3(palette.neon).extend(1.0);
    }
    for (_, terrace) in terraces.iter_mut() {
        terrace.color = ScenePalette::vec3(palette.terrace).extend(terrace.color.w);
        terrace.accent = gold.extend(0.0);
    }
}

/// Age ripples even when the room is closed so old turns fade before re-entry.
pub fn tick_ring_activity(time: Res<Time>, mut activity: ResMut<super::activity::RingActivity>) {
    if !activity.ripples.is_empty() {
        activity.tick(time.delta_secs());
    }
}

/// Update the deck's beat envelope and ripples while it is visible.
pub fn sync_deck_material(
    activity: Res<super::activity::RingActivity>,
    beats: Res<super::live::WellBeatsRes>,
    mut ring_materials: ResMut<Assets<crate::shaders::WellRingsMaterial>>,
    deck: Query<&MeshMaterial3d<crate::shaders::WellRingsMaterial>, With<EventHorizonDeck>>,
) {
    let Ok(handle) = deck.single() else {
        return;
    };
    let Some(mat) = ring_materials.get(&handle.0) else {
        return;
    };
    let beat = beats.global_envelope(std::time::Instant::now());
    let mut ripples = [Vec4::ZERO; super::activity::MAX_RIPPLES];
    let deck_radius = RING_DECK_SIZE * STATION_CENTER_SCALE * 0.5;
    let plinth_edge = crate::view::room::TABLE_PLINTH_RADIUS / deck_radius;
    for (slot, ripple) in ripples.iter_mut().zip(&activity.ripples) {
        let progress = (ripple.age / super::activity::RIPPLE_LIFETIME).clamp(0.0, 1.0);
        let front = plinth_edge + (1.0 - plinth_edge) * progress;
        let amplitude = ripple.intensity * (1.0 - progress);
        *slot = Vec4::new(ripple.angle.cos(), ripple.angle.sin(), front, amplitude);
    }

    if (mat.beat != beat || mat.ripples != ripples)
        && let Some(mut mat) = ring_materials.get_mut(&handle.0)
    {
        mat.beat = beat;
        mat.ripples = ripples;
    }
}

/// Billboards `ReadingCard` and `HorizonLabel` toward `RoomCamera`, and
/// orients rim cards around their ring blended by `RING_ALIGN`.
pub fn billboard_cards(
    camera: Query<&GlobalTransform, With<crate::view::room::RoomCamera>>,
    mut cards: Query<
        (&mut Transform, &GlobalTransform, Option<&Card>),
        Or<(With<Card>, With<ReadingCard>, With<HorizonLabel>)>,
    >,
) {
    let Ok(cam) = camera.single() else {
        return;
    };
    let cam_pos = cam.translation();
    for (mut tf, global, card) in cards.iter_mut() {
        // Use world position against world camera position since cards sit under TimeWellRoot.
        let world_pos = global.translation();
        let away = world_pos * 2.0 - cam_pos;
        let billboard_rot = Transform::from_translation(world_pos)
            .looking_at(away, Vec3::Y)
            .rotation;

        let Some(card) = card else {
            tf.rotation = billboard_rot;
            continue;
        };

        // Resolve local position in funnel space for ring-tangent alignment.
        let tilt = super::card::well_tilt_quat();
        let local = tilt.inverse() * tf.translation;
        let radial_local = Vec3::new(local.x, local.y, 0.0).normalize_or_zero();
        if radial_local == Vec3::ZERO {
            tf.rotation = billboard_rot;
            continue;
        }
        let axis = tilt * Vec3::Z;
        // Slide-tray orientation: broad face along the ring tangent, width radial.
        let tangent_local = Vec3::new(-radial_local.y, radial_local.x, 0.0);
        let tangent = tilt * tangent_local;
        let ring_rot = Transform::from_translation(tf.translation)
            .looking_to(-tangent, axis)
            .rotation;
        let mut rot = billboard_rot.slerp(ring_rot, RING_ALIGN);
        if RING_ALIGN < 1.0 {
            rot *= Quat::from_rotation_x(-card_tilt(card.data.band) * (1.0 - RING_ALIGN));
        }
        tf.rotation = rot;
    }
}

/// Eases each ring's rotation toward its gate target and updates [`CardTarget`]s.
pub fn spin_rings(
    time: Res<Time>,
    mut state: ResMut<TimeWellState>,
    mut cards: Query<(&RingSeat, &mut CardTarget)>,
) {
    let alpha = 1.0 - (-RING_SPIN_EASE_RATE * time.delta_secs()).exp();
    let mut active = [false; super::card::N_BANDS];
    #[allow(clippy::needless_range_loop)]
    for i in 0..super::card::N_BANDS {
        let flen = state.ring_cards[i].len();
        if flen == 0 {
            continue;
        }
        let cur = state.ring_rotation[i];
        let tgt = state.ring_rotation_target[i];
        if cur != tgt {
            let eased = cur + (tgt - cur) * alpha;
            state.ring_rotation[i] = if (eased - tgt).abs() <= SETTLE_EPS { tgt } else { eased };
            active[i] = true;
        }
    }
    let rot = state.ring_rotation;
    for (seat, mut target) in cards.iter_mut() {
        let b = seat.band.index();
        if active[b] {
            let r = rot[b];
            target.0 =
                super::card::ring_seat_rotated(seat.band, seat.within_index, seat.ring_len, r);
        }
    }
}

fn ring_dim_factor(zoomed: bool, focused_ring: usize, band: usize) -> f32 {
    if !zoomed || band == focused_ring { 1.0 } else { DIM_NONFOCUSED }
}

/// Dims non-focused rings and rim cards while zoomed into the well.
pub fn dim_nonfocused_rings(
    time: Res<Time>,
    room: Res<crate::view::room::RoomState>,
    state: Res<TimeWellState>,
    mut ring_materials: ResMut<Assets<crate::shaders::TerraceRingMaterial>>,
    rings: Query<(&TerraceRing, &MeshMaterial3d<crate::shaders::TerraceRingMaterial>)>,
    mut card_materials: ResMut<Assets<crate::shaders::WellCardMaterial>>,
    cards: Query<(&Card, &MeshMaterial3d<crate::shaders::WellCardMaterial>)>,
) {
    let zoomed = well_zoomed(&room);
    let focused = state.focused_ring;
    let alpha = 1.0 - (-DIM_EASE_RATE * time.delta_secs()).exp();

    // Check with immutable `get` before calling `get_mut` to avoid unnecessary re-extraction.
    for (ring, handle) in rings.iter() {
        let factor = ring_dim_factor(zoomed, focused, ring.0);
        let target = TERRACE_RING_ALPHA * factor;
        let Some(cur) = ring_materials.get(&handle.0).map(|m| m.color.w) else {
            continue;
        };
        if cur != target {
            let eased = cur + (target - cur) * alpha;
            let next = if (eased - target).abs() <= SETTLE_EPS { target } else { eased };
            if let Some(mut mat) = ring_materials.get_mut(&handle.0) {
                mat.color.w = next;
            }
        }
    }

    for (card, handle) in cards.iter() {
        let target = ring_dim_factor(zoomed, focused, card.data.band.index());
        let Some(cur) = card_materials.get(&handle.0).map(|m| m.dim.x) else {
            continue;
        };
        if cur != target {
            let eased = cur + (target - cur) * alpha;
            let next = if (eased - target).abs() <= SETTLE_EPS { target } else { eased };
            if let Some(mut mat) = card_materials.get_mut(&handle.0) {
                mat.dim.x = next;
            }
        }
    }
}

pub fn move_cards_toward_target(time: Res<Time>, mut cards: Query<(&mut Transform, &CardTarget)>) {
    let alpha = 1.0 - (-CARD_EASE_RATE * time.delta_secs()).exp();
    for (mut tf, target) in cards.iter_mut() {
        if tf.translation.distance_squared(target.0) <= CARD_SETTLE_DIST_SQ {
            if tf.translation != target.0 {
                tf.translation = target.0;
            }
            continue;
        }
        tf.translation = tf.translation.lerp(target.0, alpha);
    }
}

/// Deterministic linear-RGBA accent color derived from an accent bucket string.
pub fn accent_vec4(accent: &str) -> Vec4 {
    let c = crate::view::scene_palette::identity_color_linear(
        accent,
        ACCENT_SATURATION,
        ACCENT_LIGHTNESS,
    );
    Vec4::new(c.red, c.green, c.blue, 0.94)
}

/// `WellCardMaterial.shape`: `[aspect, corner_radius, ring_width, inset]`.
pub fn card_shape() -> Vec4 {
    Vec4::new(1.6, 0.06, 0.045, 0.008)
}

fn label_shape() -> Vec4 {
    Vec4::new(LABEL_TEX_W / LABEL_TEX_H, 0.0, 0.0, 0.0)
}

const CARD_CORNER_SEGMENTS: usize = 6;

/// Shared rim-card mesh: rounded-rect prism with front/back face UVs and
/// sentinel UVs (`-1.0`) on the side edges so the shader paints the cut edge.
/// Origin is at the bottom edge so cards stand on their ring and pop upward.
fn card_block_mesh() -> Mesh {
    use bevy::asset::RenderAssetUsages;
    use bevy::mesh::{Indices, PrimitiveTopology};
    use std::f32::consts::{FRAC_PI_2, PI};

    let hw = CARD_WIDTH * 0.5;
    let hh = CARD_HEIGHT * 0.5;
    let hz = CARD_THICKNESS * 0.5;

    // Concentric with the shader's rounded body — see the doc comment.
    let shape = card_shape();
    let radius = ((shape.y + shape.w) * CARD_HEIGHT).min(hw).min(hh);

    // Outline, counter-clockwise viewed from +Z (Bevy/wgpu front faces are CCW),
    // walking the four corner arcs. Consecutive arcs are joined by the straight
    // edges implicitly: an arc's last point and the next arc's first point share
    // an outward normal, so those quads stay flat.
    let corners = [
        (Vec2::new(hw - radius, -(hh - radius)), -FRAC_PI_2),
        (Vec2::new(hw - radius, hh - radius), 0.0),
        (Vec2::new(-(hw - radius), hh - radius), FRAC_PI_2),
        (Vec2::new(-(hw - radius), -(hh - radius)), PI),
    ];
    let mut outline: Vec<Vec2> = Vec::with_capacity(4 * (CARD_CORNER_SEGMENTS + 1));
    let mut radial: Vec<Vec2> = Vec::with_capacity(outline.capacity());
    for (center, start) in corners {
        for i in 0..=CARD_CORNER_SEGMENTS {
            let a = start + FRAC_PI_2 * (i as f32 / CARD_CORNER_SEGMENTS as f32);
            let dir = Vec2::new(a.cos(), a.sin());
            outline.push(center + dir * radius);
            radial.push(dir);
        }
    }
    let n = outline.len();

    let mut positions: Vec<[f32; 3]> = Vec::with_capacity(n * 4 + 2);
    let mut normals: Vec<[f32; 3]> = Vec::with_capacity(n * 4 + 2);
    let mut uvs: Vec<[f32; 2]> = Vec::with_capacity(n * 4 + 2);
    let mut indices: Vec<u32> = Vec::with_capacity(n * 12);

    // Rectangle convention: uv (0,0) at the top-left of the *full* card quad.
    let front_uv = |p: Vec2| [(p.x + hw) / CARD_WIDTH, (hh - p.y) / CARD_HEIGHT];
    let back_uv = |p: Vec2| [(hw - p.x) / CARD_WIDTH, (hh - p.y) / CARD_HEIGHT];

    // --- Front face (+Z): triangle fan, CCW from +Z ---
    let front_center = positions.len() as u32;
    positions.push([0.0, 0.0, hz]);
    normals.push([0.0, 0.0, 1.0]);
    uvs.push(front_uv(Vec2::ZERO));
    let front_ring = positions.len() as u32;
    for p in &outline {
        positions.push([p.x, p.y, hz]);
        normals.push([0.0, 0.0, 1.0]);
        uvs.push(front_uv(*p));
    }
    for i in 0..n {
        let j = (i + 1) % n;
        indices.extend_from_slice(&[front_center, front_ring + i as u32, front_ring + j as u32]);
    }

    // --- Back face (−Z): same fan wound the other way so it is CCW from −Z ---
    let back_center = positions.len() as u32;
    positions.push([0.0, 0.0, -hz]);
    normals.push([0.0, 0.0, -1.0]);
    uvs.push(back_uv(Vec2::ZERO));
    let back_ring = positions.len() as u32;
    for p in &outline {
        positions.push([p.x, p.y, -hz]);
        normals.push([0.0, 0.0, -1.0]);
        uvs.push(back_uv(*p));
    }
    for i in 0..n {
        let j = (i + 1) % n;
        indices.extend_from_slice(&[back_center, back_ring + j as u32, back_ring + i as u32]);
    }

    // --- Side wall: sentinel UVs, outward radial normals, CCW from outside ---
    let side = positions.len() as u32;
    for (p, dir) in outline.iter().zip(radial.iter()) {
        positions.push([p.x, p.y, hz]);
        normals.push([dir.x, dir.y, 0.0]);
        uvs.push([-1.0, -1.0]);
        positions.push([p.x, p.y, -hz]);
        normals.push([dir.x, dir.y, 0.0]);
        uvs.push([-1.0, -1.0]);
    }
    for i in 0..n {
        let j = (i + 1) % n;
        let (fi, bi) = (side + (i as u32) * 2, side + (i as u32) * 2 + 1);
        let (fj, bj) = (side + (j as u32) * 2, side + (j as u32) * 2 + 1);
        indices.extend_from_slice(&[fi, bi, bj, fi, bj, fj]);
    }

    Mesh::new(PrimitiveTopology::TriangleList, RenderAssetUsages::default())
        .with_inserted_attribute(Mesh::ATTRIBUTE_POSITION, positions)
        .with_inserted_attribute(Mesh::ATTRIBUTE_NORMAL, normals)
        .with_inserted_attribute(Mesh::ATTRIBUTE_UV_0, uvs)
        .with_inserted_indices(Indices::U32(indices))
        .translated_by(Vec3::Y * (CARD_HEIGHT * 0.5))
}

pub(super) const ACCENT_SATURATION: f32 = 0.42;
pub(super) const ACCENT_LIGHTNESS: f32 = 0.45;
