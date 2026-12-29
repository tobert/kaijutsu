//! Real OpenXR `PRIMARY_STEREO` + Vulkan 1.3 dynamic-rendering session for BSB2.
//!
//! Renders the real engraved `kaijutsu-abc` `ScorePanel` onto a distance-scaled
//! stand quad using `resvg` + `tiny-skia` (warm parchment ink on deep obsidian
//! for micro-OLED comfort), with a real-time GPU beat cursor positioned from
//! `lay_out`, live `gilrs` gamepad polling, and stdin/FIFO keyboard controls.

use std::io::{BufRead, Cursor};
use std::sync::{Arc, mpsc};
use std::time::Instant;

use anyhow::{Context, Result, ensure};
use ash::{
    util::read_spv,
    vk::{self, Handle},
};
use gilrs::{Button, EventType, Gilrs};
use kaijutsu_abc::engrave::EngravingOptions;
use kaijutsu_audio::{BeatRef, LocalBeat};
use openxr as xr;

use crate::avatar::{BuddyActivity, EnsembleCandidate, GpuRoster, PlacedBuddy, build_horizon_roster};
use crate::bubbles::{BubbleCard, render_bubble_svg};
use crate::distance;
use crate::input::{PadButton, XrAction, map_gamepad_button, parse_control_line};
use crate::live::{self, LiveConfig, LiveEvent};
use crate::pose::{Quat, corner_rays, recenter_gaze, recenter_yaw};
use crate::record::{DEFAULT_RECORD_FPS, DEFAULT_RECORD_HEIGHT, DEFAULT_RECORD_WIDTH, Y4mRecorder};
use crate::score_panel::ScorePanel;
use crate::voice::{VoiceBackend, XrVoice};

const VIEW_TYPE: xr::ViewConfigurationType = xr::ViewConfigurationType::PRIMARY_STEREO;
const EYES: usize = 2;
const SCORE_TEX_WIDTH_PX: u32 = 1600;
const SCORE_ENGRAVE_WIDTH: f64 = 680.0;
const SCORE_INK_HEX: &str = "#e6dec8";
const SCORE_BG_HEX: &str = "#0e1015";

const VERT_SPV: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/fullscreen.vert.spv"));
const FRAG_SPV: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/room.frag.spv"));

#[repr(C)]
#[derive(Clone, Copy)]
struct Push {
    /// `corner[i].xyz` = ray direction; `.w` packs `[aspect, react_code, width_scale, y_offset]`.
    corner: [[f32; 4]; 4],
    origin: [f32; 4], // xyz: eye offset (m), w: beat phase (0..1)
    state: [f32; 4],  // x: time (s), y: dist_m, z: calm (0..1), w: mic_open (0..1)
    head: [f32; 4],   // head orientation in recentered frame
    cursor: [f32; 4], // x: u, y: v_top, z: v_bottom, w: active (0 or 1)
}

// Vulkan guarantees at least 128 bytes of push constant space on every driver.
const _: () = assert!(std::mem::size_of::<Push>() == 128);

#[derive(Clone, Copy)]
enum ReactKind {
    Good = 0,
    Neutral = 1,
    Bad = 2,
}

fn encode_react(kind: ReactKind, flash: f32) -> f32 {
    if flash <= 0.001 {
        0.0
    } else {
        kind as u8 as f32 + flash.clamp(0.01, 1.0)
    }
}

/// Step to the start of the previous or next engraved bar (meter- and pickup-aware).
fn step_bar_beat(panel: &ScorePanel, beat: f64, delta: isize) -> f64 {
    let bars = panel.bars();
    if bars.is_empty() {
        return beat;
    }
    let idx = bars
        .iter()
        .rposition(|b| b.start <= beat + 1e-6)
        .unwrap_or(0);
    let target = (idx as isize + delta).rem_euclid(bars.len() as isize) as usize;
    bars[target].start
}

fn push_bytes(p: &Push) -> &[u8] {
    // SAFETY: `Push` is `#[repr(C)]`, contains only `f32`, and has no padding.
    unsafe { std::slice::from_raw_parts(p as *const Push as *const u8, std::mem::size_of::<Push>()) }
}

fn map_gilrs_button(button: Button) -> Option<PadButton> {
    match button {
        Button::South => Some(PadButton::South),
        Button::East => Some(PadButton::East),
        Button::West => Some(PadButton::West),
        Button::North => Some(PadButton::North),
        Button::LeftTrigger => Some(PadButton::LeftBumper),
        Button::RightTrigger => Some(PadButton::RightBumper),
        Button::DPadLeft => Some(PadButton::DPadLeft),
        Button::DPadRight => Some(PadButton::DPadRight),
        Button::DPadUp => Some(PadButton::DPadUp),
        Button::DPadDown => Some(PadButton::DPadDown),
        Button::Select => Some(PadButton::Select),
        Button::Start => Some(PadButton::Start),
        _ => None,
    }
}

fn xr_quat(q: xr::Quaternionf) -> Quat {
    Quat::from_xyzw(q.x, q.y, q.z, q.w)
}

fn score_options() -> EngravingOptions {
    EngravingOptions {
        color: SCORE_INK_HEX.to_string(),
        ..EngravingOptions::default()
    }
}

struct RasterizedScore {
    width: u32,
    height: u32,
    rgba: Vec<u8>,
}

fn rasterize_score(
    panel: &ScorePanel,
    fontdb: &Arc<resvg::usvg::fontdb::Database>,
    target_width_px: u32,
) -> Result<RasterizedScore> {
    let svg = panel.to_svg(SCORE_BG_HEX, None);
    let opts = resvg::usvg::Options {
        fontdb: Arc::clone(fontdb),
        font_family: "Liberation Serif".to_string(),
        ..resvg::usvg::Options::default()
    };
    let tree = resvg::usvg::Tree::from_str(&svg, &opts)
        .context("parsing engraved ABC SVG for Vulkan upload")?;
    let size = tree.size();
    // Fit both width and height within 4096 px before rounding so tall scores
    // never clip bottom systems and desync `cursor_uv`.
    let scale = (target_width_px as f32 / size.width().max(1.0))
        .min(4096.0 / size.height().max(1.0))
        .max(0.1);
    let width = ((size.width() * scale).round() as u32).clamp(1, 4096);
    let height = ((size.height() * scale).round() as u32).clamp(1, 4096);
    let mut pixmap = tiny_skia::Pixmap::new(width, height)
        .context("allocating tiny-skia pixmap for score texture")?;
    pixmap.fill(tiny_skia::Color::from_rgba8(0x0e, 0x10, 0x15, 0xff));
    let transform = tiny_skia::Transform::from_scale(scale, scale);
    resvg::render(&tree, transform, &mut pixmap.as_mut());
    Ok(RasterizedScore {
        width,
        height,
        rgba: pixmap.take(),
    })
}

struct GpuScoreTexture {
    image: vk::Image,
    memory: vk::DeviceMemory,
    view: vk::ImageView,
    aspect: f32,
}

impl GpuScoreTexture {
    unsafe fn upload(
        vk_instance: &ash::Instance,
        phys: vk::PhysicalDevice,
        device: &ash::Device,
        queue: vk::Queue,
        pool: vk::CommandPool,
        raster: &RasterizedScore,
    ) -> Result<Self> {
        let mem_props = unsafe { vk_instance.get_physical_device_memory_properties(phys) };
        let find_mem = |bits: u32, flags: vk::MemoryPropertyFlags| -> Result<u32> {
            (0..mem_props.memory_type_count)
                .find(|&i| {
                    (bits & (1 << i)) != 0
                        && mem_props.memory_types[i as usize]
                            .property_flags
                            .contains(flags)
                })
                .context("no suitable Vulkan memory type")
        };

        let size_bytes = raster.rgba.len() as vk::DeviceSize;
        let staging_buf = unsafe {
            device.create_buffer(
                &vk::BufferCreateInfo::default()
                    .size(size_bytes)
                    .usage(vk::BufferUsageFlags::TRANSFER_SRC)
                    .sharing_mode(vk::SharingMode::EXCLUSIVE),
                None,
            )?
        };
        let staging_req = unsafe { device.get_buffer_memory_requirements(staging_buf) };
        let staging_mem_ty = find_mem(
            staging_req.memory_type_bits,
            vk::MemoryPropertyFlags::HOST_VISIBLE | vk::MemoryPropertyFlags::HOST_COHERENT,
        )?;
        let staging_mem = unsafe {
            device.allocate_memory(
                &vk::MemoryAllocateInfo::default()
                    .allocation_size(staging_req.size)
                    .memory_type_index(staging_mem_ty),
                None,
            )?
        };
        unsafe {
            device.bind_buffer_memory(staging_buf, staging_mem, 0)?;
            let ptr = device.map_memory(staging_mem, 0, size_bytes, vk::MemoryMapFlags::empty())?
                as *mut u8;
            std::ptr::copy_nonoverlapping(raster.rgba.as_ptr(), ptr, raster.rgba.len());
            device.unmap_memory(staging_mem);
        }

        let image = unsafe {
            device.create_image(
                &vk::ImageCreateInfo::default()
                    .image_type(vk::ImageType::TYPE_2D)
                    .format(vk::Format::R8G8B8A8_SRGB)
                    .extent(vk::Extent3D {
                        width: raster.width,
                        height: raster.height,
                        depth: 1,
                    })
                    .mip_levels(1)
                    .array_layers(1)
                    .samples(vk::SampleCountFlags::TYPE_1)
                    .tiling(vk::ImageTiling::OPTIMAL)
                    .usage(vk::ImageUsageFlags::TRANSFER_DST | vk::ImageUsageFlags::SAMPLED)
                    .initial_layout(vk::ImageLayout::UNDEFINED),
                None,
            )?
        };
        let img_req = unsafe { device.get_image_memory_requirements(image) };
        let img_mem_ty = find_mem(img_req.memory_type_bits, vk::MemoryPropertyFlags::DEVICE_LOCAL)?;
        let memory = unsafe {
            device.allocate_memory(
                &vk::MemoryAllocateInfo::default()
                    .allocation_size(img_req.size)
                    .memory_type_index(img_mem_ty),
                None,
            )?
        };
        unsafe {
            device.bind_image_memory(image, memory, 0)?;
        }

        let upload_cmd = unsafe {
            device.allocate_command_buffers(
                &vk::CommandBufferAllocateInfo::default()
                    .command_pool(pool)
                    .level(vk::CommandBufferLevel::PRIMARY)
                    .command_buffer_count(1),
            )?[0]
        };
        let subresource = vk::ImageSubresourceRange {
            aspect_mask: vk::ImageAspectFlags::COLOR,
            base_mip_level: 0,
            level_count: 1,
            base_array_layer: 0,
            layer_count: 1,
        };
        unsafe {
            device.begin_command_buffer(
                upload_cmd,
                &vk::CommandBufferBeginInfo::default()
                    .flags(vk::CommandBufferUsageFlags::ONE_TIME_SUBMIT),
            )?;
            let to_dst = [vk::ImageMemoryBarrier::default()
                .old_layout(vk::ImageLayout::UNDEFINED)
                .new_layout(vk::ImageLayout::TRANSFER_DST_OPTIMAL)
                .src_access_mask(vk::AccessFlags::empty())
                .dst_access_mask(vk::AccessFlags::TRANSFER_WRITE)
                .image(image)
                .subresource_range(subresource)];
            device.cmd_pipeline_barrier(
                upload_cmd,
                vk::PipelineStageFlags::TOP_OF_PIPE,
                vk::PipelineStageFlags::TRANSFER,
                vk::DependencyFlags::empty(),
                &[],
                &[],
                &to_dst,
            );
            let copy = [vk::BufferImageCopy::default()
                .image_subresource(vk::ImageSubresourceLayers {
                    aspect_mask: vk::ImageAspectFlags::COLOR,
                    mip_level: 0,
                    base_array_layer: 0,
                    layer_count: 1,
                })
                .image_extent(vk::Extent3D {
                    width: raster.width,
                    height: raster.height,
                    depth: 1,
                })];
            device.cmd_copy_buffer_to_image(
                upload_cmd,
                staging_buf,
                image,
                vk::ImageLayout::TRANSFER_DST_OPTIMAL,
                &copy,
            );
            let to_read = [vk::ImageMemoryBarrier::default()
                .old_layout(vk::ImageLayout::TRANSFER_DST_OPTIMAL)
                .new_layout(vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL)
                .src_access_mask(vk::AccessFlags::TRANSFER_WRITE)
                .dst_access_mask(vk::AccessFlags::SHADER_READ)
                .image(image)
                .subresource_range(subresource)];
            device.cmd_pipeline_barrier(
                upload_cmd,
                vk::PipelineStageFlags::TRANSFER,
                vk::PipelineStageFlags::FRAGMENT_SHADER,
                vk::DependencyFlags::empty(),
                &[],
                &[],
                &to_read,
            );
            device.end_command_buffer(upload_cmd)?;
            let upload_fence = device.create_fence(&vk::FenceCreateInfo::default(), None)?;
            device.queue_submit(
                queue,
                &[vk::SubmitInfo::default().command_buffers(&[upload_cmd])],
                upload_fence,
            )?;
            device.wait_for_fences(&[upload_fence], true, u64::MAX)?;
            device.destroy_fence(upload_fence, None);
            device.free_command_buffers(pool, &[upload_cmd]);
            device.destroy_buffer(staging_buf, None);
            device.free_memory(staging_mem, None);
        }

        let view = unsafe {
            device.create_image_view(
                &vk::ImageViewCreateInfo::default()
                    .image(image)
                    .view_type(vk::ImageViewType::TYPE_2D)
                    .format(vk::Format::R8G8B8A8_SRGB)
                    .subresource_range(subresource),
                None,
            )?
        };
        Ok(Self {
            image,
            memory,
            view,
            aspect: raster.width as f32 / raster.height.max(1) as f32,
        })
    }

    unsafe fn destroy(self, device: &ash::Device) {
        unsafe {
            device.destroy_image_view(self.view, None);
            device.destroy_image(self.image, None);
            device.free_memory(self.memory, None);
        }
    }
}

fn rasterize_bubble(
    card: &BubbleCard,
    fontdb: &Arc<resvg::usvg::fontdb::Database>,
) -> Result<RasterizedScore> {
    let svg = render_bubble_svg(card);
    let opts = resvg::usvg::Options {
        fontdb: Arc::clone(fontdb),
        font_family: "Liberation Sans".to_string(),
        ..resvg::usvg::Options::default()
    };
    let tree = resvg::usvg::Tree::from_str(&svg, &opts)
        .context("parsing thought-bubble SVG for Vulkan upload")?;
    let size = tree.size();
    let scale = 2.0_f32; // crisp 1120 px wide card
    let width = ((size.width() * scale).round() as u32).clamp(1, 2048);
    let height = ((size.height() * scale).round() as u32).clamp(1, 2048);
    let mut pixmap = tiny_skia::Pixmap::new(width, height)
        .context("allocating tiny-skia pixmap for bubble texture")?;
    pixmap.fill(tiny_skia::Color::TRANSPARENT);
    resvg::render(
        &tree,
        tiny_skia::Transform::from_scale(scale, scale),
        &mut pixmap.as_mut(),
    );
    Ok(RasterizedScore {
        width,
        height,
        rgba: pixmap.take(),
    })
}

fn write_roster_header(
    roster_ptr: *mut u8,
    placed: &[PlacedBuddy],
    bubble_active: bool,
    bubble_aspect: f32,
) {
    let mut gpu = GpuRoster::from_placed(placed);
    gpu.meta[1] = if bubble_active { 1 } else { 0 };
    gpu.meta[2] = bubble_aspect.to_bits();
    unsafe {
        std::ptr::copy_nonoverlapping(
            gpu.as_bytes().as_ptr(),
            roster_ptr,
            std::mem::size_of::<GpuRoster>(),
        );
    }
}

unsafe fn write_descriptor(
    device: &ash::Device,
    set: vk::DescriptorSet,
    score_view: vk::ImageView,
    bubble_view: vk::ImageView,
    sampler: vk::Sampler,
    roster_buf: vk::Buffer,
    roster_size: vk::DeviceSize,
) {
    let score_info = [vk::DescriptorImageInfo::default()
        .image_layout(vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL)
        .image_view(score_view)
        .sampler(sampler)];
    let bubble_info = [vk::DescriptorImageInfo::default()
        .image_layout(vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL)
        .image_view(bubble_view)
        .sampler(sampler)];
    let buf_info = [vk::DescriptorBufferInfo::default()
        .buffer(roster_buf)
        .offset(0)
        .range(roster_size)];
    let write = [
        vk::WriteDescriptorSet::default()
            .dst_set(set)
            .dst_binding(0)
            .descriptor_type(vk::DescriptorType::COMBINED_IMAGE_SAMPLER)
            .image_info(&score_info),
        vk::WriteDescriptorSet::default()
            .dst_set(set)
            .dst_binding(1)
            .descriptor_type(vk::DescriptorType::STORAGE_BUFFER)
            .buffer_info(&buf_info),
        vk::WriteDescriptorSet::default()
            .dst_set(set)
            .dst_binding(2)
            .descriptor_type(vk::DescriptorType::COMBINED_IMAGE_SAMPLER)
            .image_info(&bubble_info),
    ];
    unsafe {
        device.update_descriptor_sets(&write, &[]);
    }
}

fn default_roster() -> GpuRoster {
    let candidates = [
        EnsembleCandidate {
            label: "senpai".into(),
            activity: BuddyActivity::Idle,
            last_activity_ms: 0,
        },
        EnsembleCandidate {
            label: "astra".into(),
            activity: BuddyActivity::Idle,
            last_activity_ms: 0,
        },
        EnsembleCandidate {
            label: "banto".into(),
            activity: BuddyActivity::Idle,
            last_activity_ms: 0,
        },
    ];
    GpuRoster::from_placed(&build_horizon_roster(&candidates, 0))
}

struct RasterRequest {
    abc_source: String,
    voice_filter: Option<String>,
    label: String,
}

struct ReadyScore {
    panel: ScorePanel,
    raster: RasterizedScore,
    label: String,
}

fn spawn_raster_worker(
    fontdb: Arc<resvg::usvg::fontdb::Database>,
) -> (mpsc::Sender<RasterRequest>, mpsc::Receiver<ReadyScore>) {
    let (req_tx, req_rx) = mpsc::channel::<RasterRequest>();
    let (res_tx, res_rx) = mpsc::channel::<ReadyScore>();
    let opts = score_options();
    std::thread::Builder::new()
        .name("kaijutsu-xr-raster".into())
        .spawn(move || {
            while let Ok(first) = req_rx.recv() {
                // Coalesce queued requests so rapid part switching only rasterizes the latest.
                let mut latest = first;
                while let Ok(newer) = req_rx.try_recv() {
                    latest = newer;
                }
                match ScorePanel::from_abc(
                    &latest.abc_source,
                    SCORE_ENGRAVE_WIDTH,
                    &opts,
                    latest.voice_filter.as_deref(),
                ) {
                    Ok(panel) => match rasterize_score(&panel, &fontdb, SCORE_TEX_WIDTH_PX) {
                        Ok(raster) => {
                            if res_tx
                                .send(ReadyScore {
                                    panel,
                                    raster,
                                    label: latest.label,
                                })
                                .is_err()
                            {
                                return;
                            }
                        }
                        Err(e) => eprintln!("score raster failed: {e:#}"),
                    },
                    Err(e) => eprintln!("voice filter failed: {e}"),
                }
            }
        })
        .expect("spawning raster worker");
    (req_tx, res_rx)
}

/// Offscreen 16:9 mono render target + host-visible readback buffer for `.y4m` clips.
struct CaptureTarget {
    image: vk::Image,
    image_mem: vk::DeviceMemory,
    view: vk::ImageView,
    staging_buf: vk::Buffer,
    staging_mem: vk::DeviceMemory,
    staging_ptr: *mut u8,
    width: u32,
    height: u32,
    byte_len: usize,
    is_bgra: bool,
    pending: bool,
}

impl CaptureTarget {
    unsafe fn new(
        vk_instance: &ash::Instance,
        phys: vk::PhysicalDevice,
        device: &ash::Device,
        color_format: vk::Format,
        width: u32,
        height: u32,
    ) -> Result<Self> {
        let mem_props = unsafe { vk_instance.get_physical_device_memory_properties(phys) };
        let find_mem = |bits: u32, flags: vk::MemoryPropertyFlags| -> Result<u32> {
            (0..mem_props.memory_type_count)
                .find(|&i| {
                    (bits & (1 << i)) != 0
                        && mem_props.memory_types[i as usize]
                            .property_flags
                            .contains(flags)
                })
                .context("no suitable Vulkan memory type for capture target")
        };
        let image = unsafe {
            device.create_image(
                &vk::ImageCreateInfo::default()
                    .image_type(vk::ImageType::TYPE_2D)
                    .format(color_format)
                    .extent(vk::Extent3D {
                        width,
                        height,
                        depth: 1,
                    })
                    .mip_levels(1)
                    .array_layers(1)
                    .samples(vk::SampleCountFlags::TYPE_1)
                    .tiling(vk::ImageTiling::OPTIMAL)
                    .usage(vk::ImageUsageFlags::COLOR_ATTACHMENT | vk::ImageUsageFlags::TRANSFER_SRC)
                    .initial_layout(vk::ImageLayout::UNDEFINED),
                None,
            )?
        };
        let img_req = unsafe { device.get_image_memory_requirements(image) };
        let img_mem_ty = find_mem(img_req.memory_type_bits, vk::MemoryPropertyFlags::DEVICE_LOCAL)?;
        let image_mem = unsafe {
            device.allocate_memory(
                &vk::MemoryAllocateInfo::default()
                    .allocation_size(img_req.size)
                    .memory_type_index(img_mem_ty),
                None,
            )?
        };
        unsafe { device.bind_image_memory(image, image_mem, 0)? };
        let view = unsafe {
            device.create_image_view(
                &vk::ImageViewCreateInfo::default()
                    .image(image)
                    .view_type(vk::ImageViewType::TYPE_2D)
                    .format(color_format)
                    .subresource_range(vk::ImageSubresourceRange {
                        aspect_mask: vk::ImageAspectFlags::COLOR,
                        base_mip_level: 0,
                        level_count: 1,
                        base_array_layer: 0,
                        layer_count: 1,
                    }),
                None,
            )?
        };

        let byte_len = (width as usize) * (height as usize) * 4;
        let staging_buf = unsafe {
            device.create_buffer(
                &vk::BufferCreateInfo::default()
                    .size(byte_len as vk::DeviceSize)
                    .usage(vk::BufferUsageFlags::TRANSFER_DST)
                    .sharing_mode(vk::SharingMode::EXCLUSIVE),
                None,
            )?
        };
        let buf_req = unsafe { device.get_buffer_memory_requirements(staging_buf) };
        let buf_mem_ty = find_mem(
            buf_req.memory_type_bits,
            vk::MemoryPropertyFlags::HOST_VISIBLE | vk::MemoryPropertyFlags::HOST_COHERENT,
        )?;
        let staging_mem = unsafe {
            device.allocate_memory(
                &vk::MemoryAllocateInfo::default()
                    .allocation_size(buf_req.size)
                    .memory_type_index(buf_mem_ty),
                None,
            )?
        };
        let staging_ptr = unsafe {
            device.bind_buffer_memory(staging_buf, staging_mem, 0)?;
            device.map_memory(
                staging_mem,
                0,
                byte_len as vk::DeviceSize,
                vk::MemoryMapFlags::empty(),
            )? as *mut u8
        };

        Ok(Self {
            image,
            image_mem,
            view,
            staging_buf,
            staging_mem,
            staging_ptr,
            width,
            height,
            byte_len,
            is_bgra: color_format == vk::Format::B8G8R8A8_SRGB,
            pending: false,
        })
    }

    unsafe fn read_rgba(&mut self) -> Vec<u8> {
        let mut frame = vec![0u8; self.byte_len];
        unsafe {
            std::ptr::copy_nonoverlapping(self.staging_ptr, frame.as_mut_ptr(), self.byte_len);
        }
        if self.is_bgra {
            for px in frame.chunks_exact_mut(4) {
                px.swap(0, 2);
            }
        }
        self.pending = false;
        frame
    }

    unsafe fn destroy(self, device: &ash::Device) {
        unsafe {
            device.unmap_memory(self.staging_mem);
            device.destroy_buffer(self.staging_buf, None);
            device.free_memory(self.staging_mem, None);
            device.destroy_image_view(self.view, None);
            device.destroy_image(self.image, None);
            device.free_memory(self.image_mem, None);
        }
    }
}

fn nlerp_quat(a: Quat, b: Quat, t: f32) -> Quat {
    let a = a.to_array();
    let mut b = b.to_array();
    let dot = a[0] * b[0] + a[1] * b[1] + a[2] * b[2] + a[3] * b[3];
    if dot < 0.0 {
        for v in &mut b {
            *v = -*v;
        }
    }
    let x = a[0] + (b[0] - a[0]) * t;
    let y = a[1] + (b[1] - a[1]) * t;
    let z = a[2] + (b[2] - a[2]) * t;
    let w = a[3] + (b[3] - a[3]) * t;
    let len = (x * x + y * y + z * z + w * w).sqrt().max(1e-6);
    Quat::from_xyzw(x / len, y / len, z / len, w / len)
}

/// Options passed into the live OpenXR session.
pub struct RunOptions {
    pub abc_source: String,
    pub initial_voice: Option<String>,
    pub bpm: f64,
    pub initial_dist: u8,
    pub voice_backend: VoiceBackend,
    pub record_dir: std::path::PathBuf,
    pub live: Option<LiveConfig>,
}

/// Run the OpenXR + Vulkan headset session until `quit` / `Start` / runtime exit.
pub fn run(opts: RunOptions) -> Result<()> {
    let mut fontdb_inner = resvg::usvg::fontdb::Database::new();
    fontdb_inner.load_system_fonts();
    // Explicitly pin Latin generic families so resvg never falls back to a symbol/Greek face.
    fontdb_inner.set_serif_family("Liberation Serif");
    fontdb_inner.set_sans_serif_family("Liberation Sans");
    fontdb_inner.set_monospace_family("Liberation Mono");
    let fontdb = Arc::new(fontdb_inner);
    let engrave_opts = score_options();
    let mut abc_source = opts.abc_source;
    let live_rx = match opts.live {
        Some(cfg) => Some(live::spawn(cfg).context("spawning live kernel bridge")?),
        None => None,
    };

    let full_panel = ScorePanel::from_abc(&abc_source, SCORE_ENGRAVE_WIDTH, &engrave_opts, None)
        .map_err(|e| anyhow::anyhow!(e))?;
    // Part index 0 = Full score; 1..=voices.len() = isolated voice id.
    let mut part_choices: Vec<Option<String>> = vec![None];
    for v in &full_panel.voices {
        part_choices.push(Some(v.id.clone()));
    }
    let mut current_part: usize = match opts.initial_voice.as_deref() {
        None => 0,
        Some(wanted) => {
            // Fail loudly if the requested voice does not exist (never substitute full score).
            ScorePanel::from_abc(&abc_source, SCORE_ENGRAVE_WIDTH, &engrave_opts, Some(wanted))
                .map_err(|e| anyhow::anyhow!(e))?;
            let wanted_lower = wanted.trim().to_ascii_lowercase();
            full_panel
                .voices
                .iter()
                .position(|v| {
                    v.id.to_ascii_lowercase() == wanted_lower
                        || v.name.to_ascii_lowercase() == wanted_lower
                })
                .map(|i| i + 1)
                .ok_or_else(|| anyhow::anyhow!("voice '{wanted}' could not be matched to a part index"))?
        }
    };
    let mut active_panel = match &part_choices[current_part] {
        Some(id) => ScorePanel::from_abc(&abc_source, SCORE_ENGRAVE_WIDTH, &engrave_opts, Some(id))
            .map_err(|e| anyhow::anyhow!(e))?,
        None => full_panel,
    };
    let mut pending_raster = Some(rasterize_score(&active_panel, &fontdb, SCORE_TEX_WIDTH_PX)?);
    let (raster_tx, raster_rx) = spawn_raster_worker(Arc::clone(&fontdb));

    let (line_tx, line_rx) = mpsc::channel::<String>();
    std::thread::spawn(move || {
        let stdin = std::io::stdin();
        for line in stdin.lock().lines().map_while(Result::ok) {
            if line_tx.send(line).is_err() {
                break;
            }
        }
    });

    let mut gilrs = match Gilrs::new() {
        Ok(g) => {
            let count = g.gamepads().count();
            eprintln!("kaijutsu-xr: gilrs ready ({count} gamepad(s) connected)");
            Some(g)
        }
        Err(e) => {
            eprintln!("kaijutsu-xr: gamepad input unavailable ({e}); continuing with keyboard/FIFO + 3DoF");
            None
        }
    };

    let entry = unsafe { xr::Entry::load(&()).context("loading OpenXR loader")? };
    let available = entry.enumerate_extensions()?;
    ensure!(available.khr_vulkan_enable2, "OpenXR runtime lacks XR_KHR_vulkan_enable2");
    let mut exts = xr::ExtensionSet::default();
    exts.khr_vulkan_enable2 = true;
    let xr_instance = entry.create_instance(
        &xr::ApplicationInfo {
            application_name: "kaijutsu-xr",
            application_version: 0,
            engine_name: "kaijutsu-xr",
            engine_version: 0,
            api_version: xr::Version::new(1, 0, 0),
        },
        &exts,
        &[],
        &(),
    )?;
    let props = xr_instance.properties()?;
    eprintln!("kaijutsu-xr: runtime {} {}", props.runtime_name, props.runtime_version);
    let system = xr_instance.system(xr::FormFactor::HEAD_MOUNTED_DISPLAY)?;
    let blend = xr_instance.enumerate_environment_blend_modes(system, VIEW_TYPE)?[0];
    let vk_version = vk::make_api_version(0, 1, 3, 0);
    let reqs = xr_instance.graphics_requirements::<xr::Vulkan>(system)?;
    ensure!(
        xr::Version::new(1, 3, 0) >= reqs.min_api_version_supported
            && xr::Version::new(1, 3, 0) <= reqs.max_api_version_supported,
        "runtime wants Vulkan {}..{}, kaijutsu-xr needs 1.3",
        reqs.min_api_version_supported,
        reqs.max_api_version_supported
    );

    let mut voice = XrVoice::new(opts.voice_backend, None);
    let mut dist_step: u8 = opts.initial_dist.clamp(1, 9);
    let mut bpm = opts.bpm.clamp(30.0, 300.0);
    let mut cmd_gate = crate::xr_cmd::HeadsetCommandGate::new(kaijutsu_types::XrSceneState {
        distance_step: dist_step,
        bpm: bpm.round() as u16,
        ..kaijutsu_types::XrSceneState::default()
    });
    let mut local_beat = LocalBeat::new(BeatRef::new(0.0, bpm / 60.0), Instant::now());
    let mut beat_offset: f64 = 0.0;
    let mut live_locked = false;
    let mut react_flash: f32 = 0.0;
    let mut react_kind = ReactKind::Good;
    let mut recenter = Quat::IDENTITY;
    let mut recenter_pos = [0.0f32; 3];
    let mut did_startup_recenter = false;
    let mut last_head = Quat::IDENTITY;
    let mut last_head_pos = [0.0f32; 3];
    let mut recorder: Option<Y4mRecorder> = None;
    let mut capture_target: Option<CaptureTarget> = None;
    let mut smooth_cam_orient = Quat::IDENTITY;
    let mut last_capture_at: Option<Instant> = None;
    let record_interval = std::time::Duration::from_secs_f64(1.0 / f64::from(DEFAULT_RECORD_FPS));
    let record_dir = opts.record_dir;
    let epoch = Instant::now();
    let mut last_frame = epoch;

    #[allow(clippy::missing_transmute_annotations)]
    unsafe {
        let vk_entry = ash::Entry::load().context("loading Vulkan")?;
        let app_info = vk::ApplicationInfo::default().api_version(vk_version);
        let vk_instance = {
            let raw = xr_instance
                .create_vulkan_instance(
                    system,
                    std::mem::transmute(vk_entry.static_fn().get_instance_proc_addr),
                    &vk::InstanceCreateInfo::default().application_info(&app_info) as *const _ as *const _,
                )?
                .map_err(vk::Result::from_raw)
                .context("Vulkan instance creation failed")?;
            ash::Instance::load(vk_entry.static_fn(), vk::Instance::from_raw(raw as _))
        };
        let phys = vk::PhysicalDevice::from_raw(
            xr_instance.vulkan_graphics_device(system, vk_instance.handle().as_raw() as _)? as _,
        );
        let dev_props = vk_instance.get_physical_device_properties(phys);
        ensure!(
            dev_props.api_version >= vk_version,
            "GPU reports Vulkan {}.{}.{}, kaijutsu-xr needs 1.3",
            vk::api_version_major(dev_props.api_version),
            vk::api_version_minor(dev_props.api_version),
            vk::api_version_patch(dev_props.api_version)
        );
        let mut supported_f13 = vk::PhysicalDeviceVulkan13Features::default();
        let mut supported_feats = vk::PhysicalDeviceFeatures2::default().push_next(&mut supported_f13);
        vk_instance.get_physical_device_features2(phys, &mut supported_feats);
        ensure!(
            supported_f13.dynamic_rendering == vk::TRUE,
            "GPU lacks Vulkan 1.3 dynamicRendering"
        );
        let queue_props = vk_instance.get_physical_device_queue_family_properties(phys);
        let qfi = queue_props
            .iter()
            .position(|q| q.queue_flags.contains(vk::QueueFlags::GRAPHICS))
            .context("no graphics queue family")? as u32;
        let mut f13 = vk::PhysicalDeviceVulkan13Features::default().dynamic_rendering(true);
        let qinfo = [vk::DeviceQueueCreateInfo::default()
            .queue_family_index(qfi)
            .queue_priorities(&[1.0])];
        let dev_info = vk::DeviceCreateInfo::default()
            .queue_create_infos(&qinfo)
            .push_next(&mut f13);
        let device = {
            let raw = xr_instance
                .create_vulkan_device(
                    system,
                    std::mem::transmute(vk_entry.static_fn().get_instance_proc_addr),
                    phys.as_raw() as _,
                    &dev_info as *const _ as *const _,
                )?
                .map_err(vk::Result::from_raw)
                .context("Vulkan device creation failed")?;
            ash::Device::load(vk_instance.fp_v1_0(), vk::Device::from_raw(raw as _))
        };
        let queue = device.get_device_queue(qfi, 0);

        let (session, mut frame_wait, mut frame_stream) = xr_instance.create_session::<xr::Vulkan>(
            system,
            &xr::vulkan::SessionCreateInfo {
                instance: vk_instance.handle().as_raw() as _,
                physical_device: phys.as_raw() as _,
                device: device.handle().as_raw() as _,
                queue_family_index: qfi,
                queue_index: 0,
            },
        )?;
        let local = session.create_reference_space(xr::ReferenceSpaceType::LOCAL, xr::Posef::IDENTITY)?;

        let formats = session.enumerate_swapchain_formats()?;
        let color_format = [vk::Format::R8G8B8A8_SRGB, vk::Format::B8G8R8A8_SRGB]
            .into_iter()
            .find(|f| formats.contains(&(f.as_raw() as u32)))
            .with_context(|| format!("runtime offers no supported sRGB format: {formats:?}"))?;

        let view_confs = xr_instance.enumerate_view_configuration_views(system, VIEW_TYPE)?;
        ensure!(view_confs.len() == EYES, "expected {EYES} stereo views, got {}", view_confs.len());

        let mut swapchains = Vec::with_capacity(EYES);
        let mut eye_images: Vec<Vec<vk::Image>> = Vec::with_capacity(EYES);
        let mut eye_views = Vec::with_capacity(EYES);
        let mut eye_extents = Vec::with_capacity(EYES);
        for vc in &view_confs {
            let extent = vk::Extent2D {
                width: vc.recommended_image_rect_width,
                height: vc.recommended_image_rect_height,
            };
            let sc = session.create_swapchain(&xr::SwapchainCreateInfo {
                create_flags: xr::SwapchainCreateFlags::EMPTY,
                usage_flags: xr::SwapchainUsageFlags::COLOR_ATTACHMENT,
                format: color_format.as_raw() as u32,
                sample_count: 1,
                width: extent.width,
                height: extent.height,
                face_count: 1,
                array_size: 1,
                mip_count: 1,
            })?;
            let images: Vec<vk::Image> = sc
                .enumerate_images()?
                .into_iter()
                .map(vk::Image::from_raw)
                .collect();
            let views: Vec<vk::ImageView> = images
                .iter()
                .map(|&img| {
                    device.create_image_view(
                        &vk::ImageViewCreateInfo::default()
                            .image(img)
                            .view_type(vk::ImageViewType::TYPE_2D)
                            .format(color_format)
                            .subresource_range(vk::ImageSubresourceRange {
                                aspect_mask: vk::ImageAspectFlags::COLOR,
                                base_mip_level: 0,
                                level_count: 1,
                                base_array_layer: 0,
                                layer_count: 1,
                            }),
                        None,
                    )
                })
                .collect::<std::result::Result<_, _>>()?;
            swapchains.push(sc);
            eye_images.push(images);
            eye_views.push(views);
            eye_extents.push(extent);
        }

        let pool = device.create_command_pool(
            &vk::CommandPoolCreateInfo::default()
                .queue_family_index(qfi)
                .flags(vk::CommandPoolCreateFlags::RESET_COMMAND_BUFFER),
            None,
        )?;
        let cmd = device.allocate_command_buffers(
            &vk::CommandBufferAllocateInfo::default()
                .command_pool(pool)
                .level(vk::CommandBufferLevel::PRIMARY)
                .command_buffer_count(1),
        )?[0];
        let fence = device.create_fence(
            &vk::FenceCreateInfo::default().flags(vk::FenceCreateFlags::SIGNALED),
            None,
        )?;

        let sampler = device.create_sampler(
            &vk::SamplerCreateInfo::default()
                .mag_filter(vk::Filter::LINEAR)
                .min_filter(vk::Filter::LINEAR)
                .address_mode_u(vk::SamplerAddressMode::CLAMP_TO_EDGE)
                .address_mode_v(vk::SamplerAddressMode::CLAMP_TO_EDGE)
                .address_mode_w(vk::SamplerAddressMode::CLAMP_TO_EDGE),
            None,
        )?;
        let dsl_bindings = [
            vk::DescriptorSetLayoutBinding::default()
                .binding(0)
                .descriptor_type(vk::DescriptorType::COMBINED_IMAGE_SAMPLER)
                .descriptor_count(1)
                .stage_flags(vk::ShaderStageFlags::FRAGMENT),
            vk::DescriptorSetLayoutBinding::default()
                .binding(1)
                .descriptor_type(vk::DescriptorType::STORAGE_BUFFER)
                .descriptor_count(1)
                .stage_flags(vk::ShaderStageFlags::FRAGMENT),
            vk::DescriptorSetLayoutBinding::default()
                .binding(2)
                .descriptor_type(vk::DescriptorType::COMBINED_IMAGE_SAMPLER)
                .descriptor_count(1)
                .stage_flags(vk::ShaderStageFlags::FRAGMENT),
        ];
        let dsl = device.create_descriptor_set_layout(
            &vk::DescriptorSetLayoutCreateInfo::default().bindings(&dsl_bindings),
            None,
        )?;
        let desc_pool_sizes = [
            vk::DescriptorPoolSize {
                ty: vk::DescriptorType::COMBINED_IMAGE_SAMPLER,
                descriptor_count: 2,
            },
            vk::DescriptorPoolSize {
                ty: vk::DescriptorType::STORAGE_BUFFER,
                descriptor_count: 1,
            },
        ];
        let desc_pool = device.create_descriptor_pool(
            &vk::DescriptorPoolCreateInfo::default()
                .max_sets(1)
                .pool_sizes(&desc_pool_sizes),
            None,
        )?;
        let set_layouts = [dsl];
        let desc_set = device.allocate_descriptor_sets(
            &vk::DescriptorSetAllocateInfo::default()
                .descriptor_pool(desc_pool)
                .set_layouts(&set_layouts),
        )?[0];

        let roster_size = std::mem::size_of::<GpuRoster>() as vk::DeviceSize;
        let roster_buf = device.create_buffer(
            &vk::BufferCreateInfo::default()
                .size(roster_size)
                .usage(vk::BufferUsageFlags::STORAGE_BUFFER)
                .sharing_mode(vk::SharingMode::EXCLUSIVE),
            None,
        )?;
        let roster_req = device.get_buffer_memory_requirements(roster_buf);
        let mem_props = vk_instance.get_physical_device_memory_properties(phys);
        let roster_mem_ty = (0..mem_props.memory_type_count)
            .find(|&i| {
                (roster_req.memory_type_bits & (1 << i)) != 0
                    && mem_props.memory_types[i as usize].property_flags.contains(
                        vk::MemoryPropertyFlags::HOST_VISIBLE
                            | vk::MemoryPropertyFlags::HOST_COHERENT,
                    )
            })
            .context("no suitable host-visible Vulkan memory type for roster SSBO")?;
        let roster_mem = device.allocate_memory(
            &vk::MemoryAllocateInfo::default()
                .allocation_size(roster_req.size)
                .memory_type_index(roster_mem_ty),
            None,
        )?;
        device.bind_buffer_memory(roster_buf, roster_mem, 0)?;
        let roster_ptr =
            device.map_memory(roster_mem, 0, roster_size, vk::MemoryMapFlags::empty())? as *mut u8;
        let initial_roster = default_roster();
        std::ptr::copy_nonoverlapping(
            initial_roster.as_bytes().as_ptr(),
            roster_ptr,
            roster_size as usize,
        );

        let initial_raster = pending_raster.take().expect("initial score raster");
        let mut score_tex =
            GpuScoreTexture::upload(&vk_instance, phys, &device, queue, pool, &initial_raster)?;
        let initial_bubble = BubbleCard::whisper("kaijutsu-xr", active_panel.title.clone());
        let initial_bubble_raster = rasterize_bubble(&initial_bubble, &fontdb)?;
        let mut bubble_tex =
            GpuScoreTexture::upload(&vk_instance, phys, &device, queue, pool, &initial_bubble_raster)?;
        let mut current_roster: Vec<PlacedBuddy> = build_horizon_roster(
            &[
                EnsembleCandidate {
                    label: "senpai".into(),
                    activity: BuddyActivity::Idle,
                    last_activity_ms: 0,
                },
                EnsembleCandidate {
                    label: "astra".into(),
                    activity: BuddyActivity::Idle,
                    last_activity_ms: 0,
                },
                EnsembleCandidate {
                    label: "banto".into(),
                    activity: BuddyActivity::Idle,
                    last_activity_ms: 0,
                },
            ],
            0,
        );
        let mut bubble_active = true;
        write_roster_header(roster_ptr, &current_roster, bubble_active, bubble_tex.aspect);
        let _ = initial_roster;
        write_descriptor(
            &device,
            desc_set,
            score_tex.view,
            bubble_tex.view,
            sampler,
            roster_buf,
            roster_size,
        );

        let spv = |bytes: &[u8]| read_spv(&mut Cursor::new(bytes));
        let vert = device.create_shader_module(&vk::ShaderModuleCreateInfo::default().code(&spv(VERT_SPV)?), None)?;
        let frag = device.create_shader_module(&vk::ShaderModuleCreateInfo::default().code(&spv(FRAG_SPV)?), None)?;
        let push_range = [vk::PushConstantRange::default()
            .stage_flags(vk::ShaderStageFlags::FRAGMENT)
            .size(std::mem::size_of::<Push>() as u32)];
        let layout = device.create_pipeline_layout(
            &vk::PipelineLayoutCreateInfo::default()
                .set_layouts(&set_layouts)
                .push_constant_ranges(&push_range),
            None,
        )?;
        let stages = [
            vk::PipelineShaderStageCreateInfo::default()
                .stage(vk::ShaderStageFlags::VERTEX)
                .module(vert)
                .name(c"main"),
            vk::PipelineShaderStageCreateInfo::default()
                .stage(vk::ShaderStageFlags::FRAGMENT)
                .module(frag)
                .name(c"main"),
        ];
        let color_formats = [color_format];
        let mut rendering_info =
            vk::PipelineRenderingCreateInfo::default().color_attachment_formats(&color_formats);
        let blend_att = [vk::PipelineColorBlendAttachmentState::default()
            .color_write_mask(vk::ColorComponentFlags::RGBA)];
        let dyn_states = [vk::DynamicState::VIEWPORT, vk::DynamicState::SCISSOR];
        let vertex_input = vk::PipelineVertexInputStateCreateInfo::default();
        let input_assembly = vk::PipelineInputAssemblyStateCreateInfo::default()
            .topology(vk::PrimitiveTopology::TRIANGLE_LIST);
        let viewport_state = vk::PipelineViewportStateCreateInfo::default()
            .viewport_count(1)
            .scissor_count(1);
        let rasterization = vk::PipelineRasterizationStateCreateInfo::default()
            .polygon_mode(vk::PolygonMode::FILL)
            .cull_mode(vk::CullModeFlags::NONE)
            .line_width(1.0);
        let multisample = vk::PipelineMultisampleStateCreateInfo::default()
            .rasterization_samples(vk::SampleCountFlags::TYPE_1);
        let color_blend = vk::PipelineColorBlendStateCreateInfo::default().attachments(&blend_att);
        let dynamic_state =
            vk::PipelineDynamicStateCreateInfo::default().dynamic_states(&dyn_states);
        let pipe_info = [vk::GraphicsPipelineCreateInfo::default()
            .stages(&stages)
            .vertex_input_state(&vertex_input)
            .input_assembly_state(&input_assembly)
            .viewport_state(&viewport_state)
            .rasterization_state(&rasterization)
            .multisample_state(&multisample)
            .color_blend_state(&color_blend)
            .dynamic_state(&dynamic_state)
            .layout(layout)
            .push_next(&mut rendering_info)];
        let pipeline = device
            .create_graphics_pipelines(vk::PipelineCache::null(), &pipe_info, None)
            .map_err(|(_, e)| e)?[0];

        let mut event_storage = xr::EventDataBuffer::new();
        let mut session_running = false;
        let mut quit = false;
        let bar_count = active_panel.bars().len().max(1);

        eprintln!(
            "kaijutsu-xr: ready ('{}', {}x{} px, {} bars, {} part(s), bpm={bpm:.0}, dist={dist_step})",
            active_panel.title,
            initial_raster.width,
            initial_raster.height,
            bar_count,
            part_choices.len()
        );

        let loop_result: Result<()> = (|| -> Result<()> {
        while !quit {
            let now = epoch.elapsed().as_secs_f64();
            let dt = last_frame.elapsed().as_secs_f32().min(0.25);
            let frame_now = Instant::now();
            last_frame = frame_now;
            react_flash = (react_flash - dt * 2.5).max(0.0);
            if cmd_gate.expire_calm_if_elapsed(now) {
                eprintln!("calm: expired");
            }

            let mut actions = Vec::new();
            // Drain live kernel events without blocking the frame loop.
            if let Some(rx) = live_rx.as_ref() {
                while let Ok(ev) = rx.try_recv() {
                    match ev {
                        LiveEvent::Status(msg) => eprintln!("live: {msg}"),
                        LiveEvent::Snapshot {
                            track_count,
                            playing_count,
                            context_count,
                        } => {
                            eprintln!(
                                "live: {track_count} track(s) ({playing_count} playing), {context_count} context(s)"
                            );
                        }
                        LiveEvent::Beat {
                            track_id,
                            beat_ref,
                            at,
                        } => {
                            if !live_locked {
                                local_beat = LocalBeat::new(beat_ref, at);
                                beat_offset = 0.0;
                                live_locked = true;
                                eprintln!(
                                    "live beat locked on '{track_id}' ({:.1} bpm)",
                                    beat_ref.tempo_bps * 60.0
                                );
                            } else {
                                local_beat.observe(beat_ref, at);
                            }
                            bpm = beat_ref.tempo_bps * 60.0;
                        }
                        LiveEvent::Ensemble(placed) => {
                            device.wait_for_fences(&[fence], true, u64::MAX)?;
                            current_roster = placed;
                            write_roster_header(
                                roster_ptr,
                                &current_roster,
                                bubble_active,
                                bubble_tex.aspect,
                            );
                            let names: Vec<String> = current_roster
                                .iter()
                                .map(|b| format!("{}({:?})", b.label, b.activity))
                                .collect();
                            eprintln!("live: ensemble [{}]", names.join(", "));
                        }
                        LiveEvent::Bubble(card) => {
                            match rasterize_bubble(&card, &fontdb) {
                                Ok(raster) => {
                                    device.wait_for_fences(&[fence], true, u64::MAX)?;
                                    let new_btex = GpuScoreTexture::upload(
                                        &vk_instance, phys, &device, queue, pool, &raster,
                                    )?;
                                    write_descriptor(
                                        &device,
                                        desc_set,
                                        score_tex.view,
                                        new_btex.view,
                                        sampler,
                                        roster_buf,
                                        roster_size,
                                    );
                                    let old_btex = std::mem::replace(&mut bubble_tex, new_btex);
                                    old_btex.destroy(&device);
                                    bubble_active = true;
                                    write_roster_header(
                                        roster_ptr,
                                        &current_roster,
                                        bubble_active,
                                        bubble_tex.aspect,
                                    );
                                    eprintln!("bubble: {}: {}", card.target, card.text);
                                }
                                Err(e) => eprintln!("bubble raster failed: {e:#}"),
                            }
                        }
                        LiveEvent::Inspect { reply } => {
                            cmd_gate.set_local_dist(dist_step);
                            cmd_gate.set_local_bpm(bpm.round() as u16);
                            cmd_gate.set_local_recording(recorder.is_some());
                            cmd_gate.set_local_mic_open(voice.is_mic_open());
                            let _ = reply.send(cmd_gate.inspect(now));
                        }
                        LiveEvent::Command {
                            cue_id,
                            command,
                            reply,
                        } => {
                            cmd_gate.set_local_dist(dist_step);
                            cmd_gate.set_local_bpm(bpm.round() as u16);
                            cmd_gate.set_local_recording(recorder.is_some());
                            cmd_gate.set_local_mic_open(voice.is_mic_open());
                            let (outcome_reply, forwarded) = cmd_gate.apply_remote(now, &command);
                            if let Some(accepted) = forwarded {
                                match crate::xr_cmd::from_wire_command(&accepted) {
                                    Ok(crate::xr_cmd::XrCommand::Action(
                                        XrAction::SetCalm(true),
                                    )) => {
                                        voice.on_calm();
                                        eprintln!("xr-cmd ({cue_id}): remote calm");
                                    }
                                    Ok(crate::xr_cmd::XrCommand::Action(
                                        XrAction::SetCalm(false),
                                    )) => {
                                        eprintln!("xr-cmd ({cue_id}): remote resume");
                                    }
                                    Ok(crate::xr_cmd::XrCommand::Action(XrAction::ToggleCalm)) => {
                                        if cmd_gate.is_calm(now) {
                                            voice.on_calm();
                                        }
                                        eprintln!(
                                            "xr-cmd ({cue_id}): remote calm={}",
                                            cmd_gate.is_calm(now)
                                        );
                                    }
                                    Ok(crate::xr_cmd::XrCommand::Action(action)) => {
                                        actions.push(action);
                                    }
                                    Ok(crate::xr_cmd::XrCommand::ToggleRecord { .. }) => {
                                        actions.push(XrAction::ToggleRecord);
                                    }
                                    Ok(crate::xr_cmd::XrCommand::Whisper { target, text }) => {
                                        let card = BubbleCard::whisper(target, text);
                                        if let Ok(raster) = rasterize_bubble(&card, &fontdb) {
                                            device.wait_for_fences(&[fence], true, u64::MAX)?;
                                            let new_btex = GpuScoreTexture::upload(
                                                &vk_instance, phys, &device, queue, pool, &raster,
                                            )?;
                                            write_descriptor(
                                                &device,
                                                desc_set,
                                                score_tex.view,
                                                new_btex.view,
                                                sampler,
                                                roster_buf,
                                                roster_size,
                                            );
                                            let old_btex =
                                                std::mem::replace(&mut bubble_tex, new_btex);
                                            old_btex.destroy(&device);
                                            bubble_active = true;
                                            write_roster_header(
                                                roster_ptr,
                                                &current_roster,
                                                bubble_active,
                                                bubble_tex.aspect,
                                            );
                                        }
                                        eprintln!("xr-cmd ({cue_id}): whisper -> {}", card.target);
                                    }
                                    Ok(crate::xr_cmd::XrCommand::Choices {
                                        target,
                                        prompt,
                                        options,
                                    }) => {
                                        let card = BubbleCard::choices(target, prompt, options);
                                        if let Ok(raster) = rasterize_bubble(&card, &fontdb) {
                                            device.wait_for_fences(&[fence], true, u64::MAX)?;
                                            let new_btex = GpuScoreTexture::upload(
                                                &vk_instance, phys, &device, queue, pool, &raster,
                                            )?;
                                            write_descriptor(
                                                &device,
                                                desc_set,
                                                score_tex.view,
                                                new_btex.view,
                                                sampler,
                                                roster_buf,
                                                roster_size,
                                            );
                                            let old_btex =
                                                std::mem::replace(&mut bubble_tex, new_btex);
                                            old_btex.destroy(&device);
                                            bubble_active = true;
                                            write_roster_header(
                                                roster_ptr,
                                                &current_roster,
                                                bubble_active,
                                                bubble_tex.aspect,
                                            );
                                        }
                                        eprintln!("xr-cmd ({cue_id}): choices -> {}", card.target);
                                    }
                                    Err(e) => eprintln!("xr-cmd ({cue_id}) invalid: {e}"),
                                }
                            }
                            let _ = reply.send(outcome_reply);
                        }
                        LiveEvent::ScoreAbc { track_id, abc } => {
                            abc_source = abc;
                            if let Ok(parsed) = ScorePanel::from_abc(
                                &abc_source,
                                SCORE_ENGRAVE_WIDTH,
                                &engrave_opts,
                                None,
                            ) {
                                part_choices = vec![None];
                                for v in &parsed.voices {
                                    part_choices.push(Some(v.id.clone()));
                                }
                                current_part = current_part.min(part_choices.len() - 1);
                                let wanted = part_choices[current_part].clone();
                                let label = format!(
                                    "track '{track_id}' ({})",
                                    wanted.as_deref().unwrap_or("full score")
                                );
                                let _ = raster_tx.send(RasterRequest {
                                    abc_source: abc_source.clone(),
                                    voice_filter: wanted,
                                    label,
                                });
                            } else {
                                eprintln!("live: failed to parse ABC from track '{track_id}'");
                            }
                        }
                    }
                }
            }
            while let Ok(line) = line_rx.try_recv() {
                match parse_control_line(&line) {
                    Ok(Some(action)) => actions.push(action),
                    Ok(None) => {}
                    Err(e) => eprintln!("control error: {e}"),
                }
            }
            if let Some(g) = gilrs.as_mut() {
                while let Some(ev) = g.next_event() {
                    if let EventType::ButtonPressed(btn, _) = ev.event
                        && let Some(pad) = map_gilrs_button(btn)
                        && let Some(action) = map_gamepad_button(pad)
                    {
                        actions.push(action);
                    }
                }
            }

            let mut part_changed = false;
            for action in actions {
                match action {
                    XrAction::RecenterYaw => {
                        recenter = recenter_yaw(last_head);
                        recenter_pos = last_head_pos;
                        eprintln!("recenter: yaw");
                    }
                    XrAction::RecenterGaze => {
                        recenter = recenter_gaze(last_head);
                        recenter_pos = last_head_pos;
                        eprintln!("recenter: gaze");
                    }
                    XrAction::ToggleCalm => {
                        let enable = !cmd_gate.is_calm(now);
                        cmd_gate.set_local_calm_hold(now, enable);
                        if enable {
                            voice.on_calm();
                        }
                        eprintln!("calm: {enable}");
                    }
                    XrAction::SetCalm(enable) => {
                        cmd_gate.set_local_calm_hold(now, enable);
                        if enable {
                            voice.on_calm();
                        }
                        eprintln!("calm: {enable}");
                    }
                    XrAction::ToggleMic => {
                        if cmd_gate.is_calm(now) {
                            eprintln!("mic: refused while calm is active");
                        } else {
                            let open = voice.toggle_mic();
                            cmd_gate.set_local_mic_open(open);
                            eprintln!("mic: {}", if open { "open" } else { "closed (draft kept)" });
                        }
                    }
                    XrAction::SendDraft => {
                        // Do not enter `DraftPhase::Sending` offline or the draft wedges until discard.
                        if cmd_gate.is_calm(now) {
                            eprintln!("draft send refused while calm is active");
                        } else {
                            eprintln!(
                                "draft send unavailable: live kernel bridge is not connected (phase {:?}, {} chars kept)",
                                voice.phase(),
                                voice.draft.committed_text.len()
                            );
                        }
                    }
                    XrAction::DiscardDraft => {
                        voice.draft.discard();
                        eprintln!("draft discarded");
                    }
                    XrAction::PrevBar => {
                        let total = active_panel.total_beats().max(1.0);
                        let cur = (local_beat.position(frame_now) + beat_offset).rem_euclid(total);
                        let target = step_bar_beat(&active_panel, cur, -1);
                        beat_offset = target - local_beat.position(frame_now);
                        eprintln!("seek: bar {:?}", active_panel.layout.bar_at(target));
                    }
                    XrAction::NextBar => {
                        let total = active_panel.total_beats().max(1.0);
                        let cur = (local_beat.position(frame_now) + beat_offset).rem_euclid(total);
                        let target = step_bar_beat(&active_panel, cur, 1);
                        beat_offset = target - local_beat.position(frame_now);
                        eprintln!("seek: bar {:?}", active_panel.layout.bar_at(target));
                    }
                    XrAction::PrevPart => {
                        let next = current_part.saturating_sub(1);
                        if next != current_part {
                            current_part = next;
                            part_changed = true;
                        }
                    }
                    XrAction::NextPart => {
                        let next = (current_part + 1).min(part_choices.len() - 1);
                        if next != current_part {
                            current_part = next;
                            part_changed = true;
                        }
                    }
                    XrAction::PushCloser => {
                        dist_step = dist_step.saturating_sub(1).max(1);
                        cmd_gate.set_local_dist(dist_step);
                        eprintln!("dist: {dist_step} ({:.2} m)", distance::metres(dist_step as f32));
                    }
                    XrAction::PushFarther => {
                        dist_step = (dist_step + 1).min(9);
                        cmd_gate.set_local_dist(dist_step);
                        eprintln!("dist: {dist_step} ({:.2} m)", distance::metres(dist_step as f32));
                    }
                    XrAction::SetDist(n) => {
                        dist_step = n.clamp(1, 9);
                        cmd_gate.set_local_dist(dist_step);
                        eprintln!("dist: {dist_step} ({:.2} m)", distance::metres(dist_step as f32));
                    }
                    XrAction::SetBpm(n) => {
                        let cur = local_beat.position(frame_now);
                        bpm = n as f64;
                        cmd_gate.set_local_bpm(n);
                        local_beat = LocalBeat::new(BeatRef::new(cur, bpm / 60.0), frame_now);
                        live_locked = false;
                        eprintln!("bpm: {bpm:.0}");
                    }
                    XrAction::ReactGood => {
                        react_kind = ReactKind::Good;
                        react_flash = 1.0;
                        let total = active_panel.total_beats().max(1.0);
                        let b = (local_beat.position(frame_now) + beat_offset).rem_euclid(total);
                        eprintln!("react :) at {:?}", active_panel.layout.bar_at(b));
                    }
                    XrAction::ReactNeutral => {
                        react_kind = ReactKind::Neutral;
                        react_flash = 1.0;
                        let total = active_panel.total_beats().max(1.0);
                        let b = (local_beat.position(frame_now) + beat_offset).rem_euclid(total);
                        eprintln!("react :| at {:?}", active_panel.layout.bar_at(b));
                    }
                    XrAction::ReactBad => {
                        react_kind = ReactKind::Bad;
                        react_flash = 1.0;
                        let total = active_panel.total_beats().max(1.0);
                        let b = (local_beat.position(frame_now) + beat_offset).rem_euclid(total);
                        eprintln!("react :( at {:?}", active_panel.layout.bar_at(b));
                    }
                    XrAction::ToggleRecord => {
                        if let Some(rec) = recorder.take() {
                            let summary = rec.stop();
                            let mp4 = summary.path.with_extension("mp4");
                            eprintln!(
                                "record: stopped {} ({} frames, {} dropped)\n  encode: ffmpeg -i {} -c:v libx264 -crf 18 -pix_fmt yuv420p {}",
                                summary.path.display(),
                                summary.frames,
                                summary.dropped,
                                summary.path.display(),
                                mp4.display()
                            );
                            if let Some(cap) = capture_target.as_mut() {
                                cap.pending = false;
                            }
                            last_capture_at = None;
                        } else {
                            if capture_target.is_none() {
                                match CaptureTarget::new(
                                    &vk_instance,
                                    phys,
                                    &device,
                                    color_format,
                                    DEFAULT_RECORD_WIDTH,
                                    DEFAULT_RECORD_HEIGHT,
                                ) {
                                    Ok(ct) => capture_target = Some(ct),
                                    Err(e) => eprintln!("record: failed to allocate offscreen target: {e:#}"),
                                }
                            }
                            if capture_target.is_some() {
                                match Y4mRecorder::start(
                                    &record_dir,
                                    DEFAULT_RECORD_WIDTH,
                                    DEFAULT_RECORD_HEIGHT,
                                    DEFAULT_RECORD_FPS,
                                ) {
                                    Ok(rec) => {
                                        eprintln!(
                                            "record: started {} ({DEFAULT_RECORD_WIDTH}x{DEFAULT_RECORD_HEIGHT} @ {DEFAULT_RECORD_FPS} fps)",
                                            rec.path().display()
                                        );
                                        smooth_cam_orient = recenter.mul(last_head);
                                        last_capture_at = None;
                                        recorder = Some(rec);
                                    }
                                    Err(e) => eprintln!("record: failed to start in {}: {e}", record_dir.display()),
                                }
                            }
                        }
                    }
                    XrAction::Quit => {
                        if session_running {
                            if let Err(e) = session.request_exit() {
                                eprintln!("request_exit failed ({e}); exiting loop");
                                quit = true;
                            }
                        } else {
                            quit = true;
                        }
                    }
                }
            }

            if part_changed {
                let wanted = part_choices[current_part].clone();
                let label = wanted.clone().unwrap_or_else(|| "full score".to_string());
                let _ = raster_tx.send(RasterRequest {
                    abc_source: abc_source.clone(),
                    voice_filter: wanted,
                    label,
                });
            }

            // Pick up any finished off-thread score raster without stalling the HMD.
            let mut latest_ready = None;
            while let Ok(ready) = raster_rx.try_recv() {
                latest_ready = Some(ready);
            }
            if let Some(ready) = latest_ready {
                device.wait_for_fences(&[fence], true, u64::MAX)?;
                let new_tex = GpuScoreTexture::upload(
                    &vk_instance, phys, &device, queue, pool, &ready.raster,
                )?;
                write_descriptor(
                    &device,
                    desc_set,
                    new_tex.view,
                    bubble_tex.view,
                    sampler,
                    roster_buf,
                    roster_size,
                );
                let old_tex = std::mem::replace(&mut score_tex, new_tex);
                old_tex.destroy(&device);
                active_panel = ready.panel;
                eprintln!("score: {} ({}x{} px)", ready.label, ready.raster.width, ready.raster.height);
            }

            while let Some(event) = xr_instance.poll_event(&mut event_storage)? {
                match event {
                    xr::Event::SessionStateChanged(e) => match e.state() {
                        xr::SessionState::READY => {
                            session.begin(VIEW_TYPE)?;
                            session_running = true;
                        }
                        xr::SessionState::STOPPING => {
                            session.end()?;
                            session_running = false;
                        }
                        xr::SessionState::EXITING | xr::SessionState::LOSS_PENDING => {
                            session_running = false;
                            quit = true;
                        }
                        _ => {}
                    },
                    xr::Event::InstanceLossPending(_) => {
                        session_running = false;
                        quit = true;
                    }
                    _ => {}
                }
            }

            if quit {
                break;
            }
            if !session_running {
                std::thread::sleep(std::time::Duration::from_millis(25));
                continue;
            }

            let state = frame_wait.wait()?;
            frame_stream.begin()?;
            if !state.should_render {
                frame_stream.end(state.predicted_display_time, blend, &[])?;
                continue;
            }

            let (_, views) = session.locate_views(VIEW_TYPE, state.predicted_display_time, &local)?;
            last_head = xr_quat(views[0].pose.orientation);
            last_head_pos = [
                0.5 * (views[0].pose.position.x + views[1].pose.position.x),
                0.5 * (views[0].pose.position.y + views[1].pose.position.y),
                0.5 * (views[0].pose.position.z + views[1].pose.position.z),
            ];
            if !did_startup_recenter {
                recenter = recenter_yaw(last_head);
                recenter_pos = last_head_pos;
                did_startup_recenter = true;
            }

            let beat_now = local_beat.position(frame_now) + beat_offset;
            let beat_phase = beat_now.rem_euclid(1.0) as f32;
            let total_beats = active_panel.total_beats();
            let cursor_uv = if total_beats > 0.0 {
                active_panel.cursor_uv(beat_now.rem_euclid(total_beats))
            } else {
                None
            };
            let cursor_vec = match cursor_uv {
                Some(c) => [c.u, c.v_top, c.v_bottom, 1.0],
                None => [0.0, 0.0, 0.0, 0.0],
            };
            let dist_m = distance::metres(dist_step as f32);
            let calm_f = if cmd_gate.is_calm(now) || cmd_gate.held_for(now) > 0.0 {
                1.0
            } else {
                0.0
            };
            let mic_f = if voice.is_mic_open() { 1.0 } else { 0.0 };

            device.wait_for_fences(&[fence], true, u64::MAX)?;
            if let (Some(rec), Some(cap)) = (recorder.as_mut(), capture_target.as_mut())
                && cap.pending
            {
                let rgba = cap.read_rgba();
                rec.try_submit(rgba);
            }
            device.reset_fences(&[fence])?;
            device.reset_command_buffer(cmd, vk::CommandBufferResetFlags::empty())?;
            device.begin_command_buffer(
                cmd,
                &vk::CommandBufferBeginInfo::default()
                    .flags(vk::CommandBufferUsageFlags::ONE_TIME_SUBMIT),
            )?;

            let subresource = vk::ImageSubresourceRange {
                aspect_mask: vk::ImageAspectFlags::COLOR,
                base_mip_level: 0,
                level_count: 1,
                base_array_layer: 0,
                layer_count: 1,
            };
            for eye in 0..EYES {
                let idx = swapchains[eye].acquire_image()?;
                swapchains[eye].wait_image(xr::Duration::INFINITE)?;
                let extent = eye_extents[eye];
                let to_color = [vk::ImageMemoryBarrier::default()
                    .old_layout(vk::ImageLayout::UNDEFINED)
                    .new_layout(vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL)
                    .src_access_mask(vk::AccessFlags::empty())
                    .dst_access_mask(vk::AccessFlags::COLOR_ATTACHMENT_WRITE)
                    .image(eye_images[eye][idx as usize])
                    .subresource_range(subresource)];
                device.cmd_pipeline_barrier(
                    cmd,
                    vk::PipelineStageFlags::TOP_OF_PIPE,
                    vk::PipelineStageFlags::COLOR_ATTACHMENT_OUTPUT,
                    vk::DependencyFlags::empty(),
                    &[],
                    &[],
                    &to_color,
                );
                let att = [vk::RenderingAttachmentInfo::default()
                    .image_view(eye_views[eye][idx as usize])
                    .image_layout(vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL)
                    .load_op(vk::AttachmentLoadOp::CLEAR)
                    .store_op(vk::AttachmentStoreOp::STORE)
                    .clear_value(vk::ClearValue {
                        color: vk::ClearColorValue { float32: [0.0, 0.0, 0.0, 1.0] },
                    })];
                device.cmd_begin_rendering(
                    cmd,
                    &vk::RenderingInfo::default()
                        .render_area(vk::Rect2D {
                            offset: vk::Offset2D { x: 0, y: 0 },
                            extent,
                        })
                        .layer_count(1)
                        .color_attachments(&att),
                );
                device.cmd_set_viewport(
                    cmd,
                    0,
                    &[vk::Viewport {
                        x: 0.0,
                        y: 0.0,
                        width: extent.width as f32,
                        height: extent.height as f32,
                        min_depth: 0.0,
                        max_depth: 1.0,
                    }],
                );
                device.cmd_set_scissor(
                    cmd,
                    0,
                    &[vk::Rect2D {
                        offset: vk::Offset2D { x: 0, y: 0 },
                        extent,
                    }],
                );
                device.cmd_bind_pipeline(cmd, vk::PipelineBindPoint::GRAPHICS, pipeline);
                device.cmd_bind_descriptor_sets(
                    cmd,
                    vk::PipelineBindPoint::GRAPHICS,
                    layout,
                    0,
                    &[desc_set],
                    &[],
                );
                let view_orient = recenter.mul(xr_quat(views[eye].pose.orientation));
                let pos = recenter.rotate([
                    views[eye].pose.position.x - recenter_pos[0],
                    views[eye].pose.position.y - recenter_pos[1],
                    views[eye].pose.position.z - recenter_pos[2],
                ]);
                let mut corner = corner_rays(
                    view_orient,
                    views[eye].fov.angle_left,
                    views[eye].fov.angle_right,
                    views[eye].fov.angle_up,
                    views[eye].fov.angle_down,
                );
                corner[0][3] = score_tex.aspect;
                corner[1][3] = encode_react(react_kind, react_flash);
                // Comfortable stand angular width (~37 deg) instead of filling the FOV.
                corner[2][3] = 0.34;
                // Slightly below eye level so you glance down at the score and up at the buddies.
                corner[3][3] = -0.35;
                let push = Push {
                    corner,
                    origin: [pos[0], pos[1], pos[2], beat_phase],
                    state: [now as f32, dist_m, calm_f, mic_f],
                    head: view_orient.to_array(),
                    cursor: cursor_vec,
                };
                device.cmd_push_constants(
                    cmd,
                    layout,
                    vk::ShaderStageFlags::FRAGMENT,
                    0,
                    push_bytes(&push),
                );
                device.cmd_draw(cmd, 3, 1, 0, 0);
                device.cmd_end_rendering(cmd);
            }

            let want_capture = recorder.is_some()
                && capture_target.is_some()
                && last_capture_at.is_none_or(|t| frame_now.duration_since(t) >= record_interval);
            if want_capture
                && let Some(cap) = capture_target.as_mut()
            {
                last_capture_at = Some(frame_now);
                let cyclops_orient = recenter.mul(last_head);
                smooth_cam_orient = nlerp_quat(smooth_cam_orient, cyclops_orient, 0.14);
                let cyclops_pos = recenter.rotate([
                    last_head_pos[0] - recenter_pos[0],
                    last_head_pos[1] - recenter_pos[1],
                    last_head_pos[2] - recenter_pos[2],
                ]);
                let half_v = 38.0_f32.to_radians();
                let aspect_16_9 = cap.width as f32 / cap.height as f32;
                let half_h = (half_v.tan() * aspect_16_9).atan();
                let mut corner = corner_rays(smooth_cam_orient, -half_h, half_h, half_v, -half_v);
                corner[0][3] = score_tex.aspect;
                corner[1][3] = encode_react(react_kind, react_flash);
                corner[2][3] = 0.34;
                corner[3][3] = -0.35;
                let push = Push {
                    corner,
                    origin: [cyclops_pos[0], cyclops_pos[1], cyclops_pos[2], beat_phase],
                    state: [now as f32, dist_m, calm_f, mic_f],
                    head: smooth_cam_orient.to_array(),
                    cursor: cursor_vec,
                };
                let to_color = [vk::ImageMemoryBarrier::default()
                    .old_layout(vk::ImageLayout::UNDEFINED)
                    .new_layout(vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL)
                    .src_access_mask(vk::AccessFlags::empty())
                    .dst_access_mask(vk::AccessFlags::COLOR_ATTACHMENT_WRITE)
                    .image(cap.image)
                    .subresource_range(subresource)];
                device.cmd_pipeline_barrier(
                    cmd,
                    vk::PipelineStageFlags::TOP_OF_PIPE,
                    vk::PipelineStageFlags::COLOR_ATTACHMENT_OUTPUT,
                    vk::DependencyFlags::empty(),
                    &[],
                    &[],
                    &to_color,
                );
                let extent = vk::Extent2D {
                    width: cap.width,
                    height: cap.height,
                };
                let att = [vk::RenderingAttachmentInfo::default()
                    .image_view(cap.view)
                    .image_layout(vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL)
                    .load_op(vk::AttachmentLoadOp::CLEAR)
                    .store_op(vk::AttachmentStoreOp::STORE)
                    .clear_value(vk::ClearValue {
                        color: vk::ClearColorValue { float32: [0.0, 0.0, 0.0, 1.0] },
                    })];
                device.cmd_begin_rendering(
                    cmd,
                    &vk::RenderingInfo::default()
                        .render_area(vk::Rect2D {
                            offset: vk::Offset2D { x: 0, y: 0 },
                            extent,
                        })
                        .layer_count(1)
                        .color_attachments(&att),
                );
                device.cmd_set_viewport(
                    cmd,
                    0,
                    &[vk::Viewport {
                        x: 0.0,
                        y: 0.0,
                        width: extent.width as f32,
                        height: extent.height as f32,
                        min_depth: 0.0,
                        max_depth: 1.0,
                    }],
                );
                device.cmd_set_scissor(
                    cmd,
                    0,
                    &[vk::Rect2D {
                        offset: vk::Offset2D { x: 0, y: 0 },
                        extent,
                    }],
                );
                device.cmd_bind_pipeline(cmd, vk::PipelineBindPoint::GRAPHICS, pipeline);
                device.cmd_bind_descriptor_sets(
                    cmd,
                    vk::PipelineBindPoint::GRAPHICS,
                    layout,
                    0,
                    &[desc_set],
                    &[],
                );
                device.cmd_push_constants(
                    cmd,
                    layout,
                    vk::ShaderStageFlags::FRAGMENT,
                    0,
                    push_bytes(&push),
                );
                device.cmd_draw(cmd, 3, 1, 0, 0);
                device.cmd_end_rendering(cmd);

                let to_src = [vk::ImageMemoryBarrier::default()
                    .old_layout(vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL)
                    .new_layout(vk::ImageLayout::TRANSFER_SRC_OPTIMAL)
                    .src_access_mask(vk::AccessFlags::COLOR_ATTACHMENT_WRITE)
                    .dst_access_mask(vk::AccessFlags::TRANSFER_READ)
                    .image(cap.image)
                    .subresource_range(subresource)];
                device.cmd_pipeline_barrier(
                    cmd,
                    vk::PipelineStageFlags::COLOR_ATTACHMENT_OUTPUT,
                    vk::PipelineStageFlags::TRANSFER,
                    vk::DependencyFlags::empty(),
                    &[],
                    &[],
                    &to_src,
                );
                let copy = [vk::BufferImageCopy::default()
                    .image_subresource(vk::ImageSubresourceLayers {
                        aspect_mask: vk::ImageAspectFlags::COLOR,
                        mip_level: 0,
                        base_array_layer: 0,
                        layer_count: 1,
                    })
                    .image_extent(vk::Extent3D {
                        width: cap.width,
                        height: cap.height,
                        depth: 1,
                    })];
                device.cmd_copy_image_to_buffer(
                    cmd,
                    cap.image,
                    vk::ImageLayout::TRANSFER_SRC_OPTIMAL,
                    cap.staging_buf,
                    &copy,
                );
                cap.pending = true;
            }

            device.end_command_buffer(cmd)?;
            device.queue_submit(
                queue,
                &[vk::SubmitInfo::default().command_buffers(&[cmd])],
                fence,
            )?;
            for eye in 0..EYES {
                swapchains[eye].release_image()?;
            }
            let proj_views: Vec<xr::CompositionLayerProjectionView<'_, xr::Vulkan>> = (0..EYES)
                .map(|eye| {
                    let e = eye_extents[eye];
                    xr::CompositionLayerProjectionView::new()
                        .pose(views[eye].pose)
                        .fov(views[eye].fov)
                        .sub_image(
                            xr::SwapchainSubImage::new()
                                .swapchain(&swapchains[eye])
                                .image_array_index(0)
                                .image_rect(xr::Rect2Di {
                                    offset: xr::Offset2Di { x: 0, y: 0 },
                                    extent: xr::Extent2Di {
                                        width: e.width as i32,
                                        height: e.height as i32,
                                    },
                                }),
                        )
                })
                .collect();
            let layer = xr::CompositionLayerProjection::new()
                .space(&local)
                .views(&proj_views);
            frame_stream.end(state.predicted_display_time, blend, &[&layer])?;
        }
        Ok(())
        })();

        // Wait for all GPU work before releasing Vulkan resources or OpenXR handles.
        let _ = device.device_wait_idle();
        if let Some(rec) = recorder.take() {
            let summary = rec.stop();
            let mp4 = summary.path.with_extension("mp4");
            eprintln!(
                "record: stopped {} ({} frames, {} dropped)\n  encode: ffmpeg -i {} -c:v libx264 -crf 18 -pix_fmt yuv420p {}",
                summary.path.display(),
                summary.frames,
                summary.dropped,
                summary.path.display(),
                mp4.display()
            );
        }
        if let Some(cap) = capture_target.take() {
            cap.destroy(&device);
        }
        score_tex.destroy(&device);
        bubble_tex.destroy(&device);
        device.unmap_memory(roster_mem);
        device.destroy_buffer(roster_buf, None);
        device.free_memory(roster_mem, None);
        device.destroy_descriptor_pool(desc_pool, None);
        device.destroy_descriptor_set_layout(dsl, None);
        device.destroy_sampler(sampler, None);
        device.destroy_fence(fence, None);
        device.destroy_command_pool(pool, None);
        device.destroy_pipeline(pipeline, None);
        device.destroy_pipeline_layout(layout, None);
        device.destroy_shader_module(vert, None);
        device.destroy_shader_module(frag, None);
        for views in eye_views {
            for v in views {
                device.destroy_image_view(v, None);
            }
        }
        // Under XR_KHR_vulkan_enable2, drop all OpenXR objects touching VkDevice
        // before destroy_device, and drop xr_instance before destroy_instance.
        drop(swapchains);
        drop(local);
        drop(frame_stream);
        drop(frame_wait);
        drop(session);
        device.destroy_device(None);
        drop(xr_instance);
        vk_instance.destroy_instance(None);
        loop_result?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encode_react_keeps_kinds_distinct_and_push_fits_vulkan_min() {
        assert_eq!(std::mem::size_of::<Push>(), 128);
        assert_eq!(encode_react(ReactKind::Good, 0.0), 0.0);
        assert!(encode_react(ReactKind::Good, 1.0) <= 1.0);
        assert!(encode_react(ReactKind::Neutral, 1.0) > 1.001);
        assert!(encode_react(ReactKind::Neutral, 1.0) <= 2.0);
        assert!(encode_react(ReactKind::Bad, 1.0) > 2.001);
    }

    #[test]
    fn step_bar_beat_respects_pickup_and_mixed_meters() {
        let abc = "X:1\nM:4/4\nL:1/4\nK:C\nG|ABcd|[M:3/4]ABc|A3|\n";
        let panel = ScorePanel::from_abc(abc, 680.0, &score_options(), None).unwrap();
        // Bar 0 pickup: 0..1, Bar 1: 1..5, Bar 2 (3/4): 5..8, Bar 3 (3/4): 8..11
        assert_eq!(step_bar_beat(&panel, 1.2, 1), 5.0);
        assert_eq!(step_bar_beat(&panel, 5.2, 1), 8.0);
        assert_eq!(step_bar_beat(&panel, 8.2, -1), 5.0);
        assert_eq!(step_bar_beat(&panel, 0.5, -1), 8.0);
    }
}
