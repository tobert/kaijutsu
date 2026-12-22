//! Real OpenXR `PRIMARY_STEREO` + Vulkan 1.3 dynamic-rendering session for BSB2.
//!
//! Modeled after `beyondsky/crates/sky-xr`:
//! - Yaw-only `recenter` (or full `recenter gaze` for lying back).
//! - Live `gilrs` gamepad polling (covers gamepads and 1st-gen Steam Controller
//!   in gamepad mode) alongside non-blocking stdin/FIFO keyboard commands.
//! - Calm linear-light room with beat ring, forward score frame + sweeping beat
//!   cursor, subtle gaze reticle, and an unmistakable mic-open halo.

use std::io::{BufRead, Cursor};
use std::sync::mpsc;
use std::time::Instant;

use anyhow::{Context, Result, ensure};
use ash::{
    util::read_spv,
    vk::{self, Handle},
};
use gilrs::{Button, EventType, Gilrs};
use openxr as xr;

use crate::distance;
use crate::gate::{AgentGate, CALM_SECS_DEFAULT};
use crate::input::{PadButton, XrAction, map_gamepad_button, parse_control_line};
use crate::pose::{Quat, corner_rays, recenter_gaze, recenter_yaw};
use crate::score_panel::ScorePanel;
use crate::voice::{VoiceBackend, XrVoice};

const VIEW_TYPE: xr::ViewConfigurationType = xr::ViewConfigurationType::PRIMARY_STEREO;
const EYES: usize = 2;

const VERT_SPV: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/fullscreen.vert.spv"));
const FRAG_SPV: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/room.frag.spv"));

#[repr(C)]
#[derive(Clone, Copy)]
struct Push {
    corner: [[f32; 4]; 4],
    origin: [f32; 4], // xyz: eye offset (m), w: beat phase (0..1)
    state: [f32; 4],  // x: time (s), y: dist_m, z: calm (0..1), w: mic_open (0..1)
    head: [f32; 4],   // head orientation in recentered frame
    view: [f32; 4],   // x: bar_norm (0..1), y: eye_index, z: selected_part, w: react_flash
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
        Button::Start => Some(PadButton::Start),
        _ => None,
    }
}

fn xr_quat(q: xr::Quaternionf) -> Quat {
    Quat::from_xyzw(q.x, q.y, q.z, q.w)
}

/// Options passed into the live OpenXR session.
pub struct RunOptions {
    pub bpm: f64,
    pub initial_dist: u8,
    pub voice_backend: VoiceBackend,
}

/// Run the OpenXR + Vulkan headset session until `quit` / `Start` / runtime exit.
pub fn run(panel: &ScorePanel, opts: RunOptions) -> Result<()> {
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
            && reqs.max_api_version_supported.major() >= 1,
        "runtime wants Vulkan {}..{}, kaijutsu-xr needs 1.3",
        reqs.min_api_version_supported,
        reqs.max_api_version_supported
    );

    let mut gate = AgentGate::new();
    let mut voice = XrVoice::new(opts.voice_backend, None);
    let mut dist_step: u8 = opts.initial_dist.clamp(1, 9);
    let mut bpm = opts.bpm.clamp(30.0, 300.0);
    let mut calm_active = false;
    let mut current_bar: usize = 0;
    let mut current_part: usize = 0;
    let mut react_flash: f32 = 0.0;
    let mut recenter = Quat::IDENTITY;
    let mut did_startup_recenter = false;
    let mut last_head = Quat::IDENTITY;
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
            let images = sc.enumerate_images()?;
            let views: Vec<vk::ImageView> = images
                .into_iter()
                .map(|raw| {
                    let img = vk::Image::from_raw(raw);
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
            eye_views.push(views);
            eye_extents.push(extent);
        }

        let spv = |bytes: &[u8]| read_spv(&mut Cursor::new(bytes));
        let vert = device.create_shader_module(&vk::ShaderModuleCreateInfo::default().code(&spv(VERT_SPV)?), None)?;
        let frag = device.create_shader_module(&vk::ShaderModuleCreateInfo::default().code(&spv(FRAG_SPV)?), None)?;
        let push_range = [vk::PushConstantRange::default()
            .stage_flags(vk::ShaderStageFlags::FRAGMENT)
            .size(std::mem::size_of::<Push>() as u32)];
        let layout = device.create_pipeline_layout(
            &vk::PipelineLayoutCreateInfo::default().push_constant_ranges(&push_range),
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

        let mut event_storage = xr::EventDataBuffer::new();
        let mut session_running = false;
        let mut quit = false;
        let bar_count = panel.bars().len().max(1);
        let voice_count = panel.voices.len().max(1);

        eprintln!(
            "kaijutsu-xr: ready ({} bars, {} voice(s), bpm={bpm:.0}, dist={dist_step}, voice={:?})",
            bar_count, voice_count, voice.backend
        );

        while !quit {
            let now = epoch.elapsed().as_secs_f64();
            let dt = last_frame.elapsed().as_secs_f32().min(0.25);
            last_frame = Instant::now();
            react_flash = (react_flash - dt * 2.5).max(0.0);

            let mut actions = Vec::new();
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
            for action in actions {
                match action {
                    XrAction::RecenterYaw => {
                        recenter = recenter_yaw(last_head);
                        eprintln!("recenter: yaw");
                    }
                    XrAction::RecenterGaze => {
                        recenter = recenter_gaze(last_head);
                        eprintln!("recenter: gaze");
                    }
                    XrAction::ToggleCalm => {
                        calm_active = !calm_active;
                        if calm_active {
                            gate.calm(now, CALM_SECS_DEFAULT);
                            voice.on_calm();
                        } else {
                            gate.resume();
                        }
                        eprintln!("calm: {calm_active}");
                    }
                    XrAction::SetCalm(enable) => {
                        calm_active = enable;
                        if enable {
                            gate.calm(now, CALM_SECS_DEFAULT);
                            voice.on_calm();
                        } else {
                            gate.resume();
                        }
                        eprintln!("calm: {calm_active}");
                    }
                    XrAction::ToggleMic => {
                        if calm_active {
                            eprintln!("mic: refused while calm is active");
                        } else {
                            let open = voice.toggle_mic();
                            eprintln!("mic: {}", if open { "open" } else { "closed (draft kept)" });
                        }
                    }
                    XrAction::SendDraft => {
                        eprintln!("draft send requested (pending nagaya/kernel bridge)");
                    }
                    XrAction::DiscardDraft => {
                        voice.draft.discard();
                        eprintln!("draft discarded");
                    }
                    XrAction::PrevBar => {
                        current_bar = current_bar.saturating_sub(1);
                        eprintln!("bar: {}", current_bar + 1);
                    }
                    XrAction::NextBar => {
                        current_bar = (current_bar + 1).min(bar_count - 1);
                        eprintln!("bar: {}", current_bar + 1);
                    }
                    XrAction::PrevPart => {
                        current_part = current_part.saturating_sub(1);
                        eprintln!("part: {}/{}", current_part + 1, voice_count);
                    }
                    XrAction::NextPart => {
                        current_part = (current_part + 1).min(voice_count - 1);
                        eprintln!("part: {}/{}", current_part + 1, voice_count);
                    }
                    XrAction::PushCloser => {
                        dist_step = dist_step.saturating_sub(1).max(1);
                        eprintln!("dist: {dist_step} ({:.2} m)", distance::metres(dist_step as f32));
                    }
                    XrAction::PushFarther => {
                        dist_step = (dist_step + 1).min(9);
                        eprintln!("dist: {dist_step} ({:.2} m)", distance::metres(dist_step as f32));
                    }
                    XrAction::SetDist(n) => {
                        dist_step = n.clamp(1, 9);
                        eprintln!("dist: {dist_step} ({:.2} m)", distance::metres(dist_step as f32));
                    }
                    XrAction::SetBpm(n) => {
                        bpm = n as f64;
                        eprintln!("bpm: {bpm:.0}");
                    }
                    XrAction::ReactGood => {
                        react_flash = 1.0;
                        eprintln!("react :) at bar {}", current_bar + 1);
                    }
                    XrAction::ReactNeutral => {
                        react_flash = 0.6;
                        eprintln!("react :| at bar {}", current_bar + 1);
                    }
                    XrAction::ReactBad => {
                        react_flash = 0.4;
                        eprintln!("react :( at bar {}", current_bar + 1);
                    }
                    XrAction::Quit => quit = true,
                }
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
                            quit = true;
                        }
                        _ => {}
                    },
                    xr::Event::InstanceLossPending(_) => quit = true,
                    _ => {}
                }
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
            if !did_startup_recenter {
                recenter = recenter_yaw(last_head);
                did_startup_recenter = true;
            }

            let beat_total = now * (bpm / 60.0);
            let beat_phase = beat_total.fract() as f32;
            let bar_norm = (beat_total % 4.0) as f32 / 4.0;
            let dist_m = distance::metres(dist_step as f32);
            let calm_f = if calm_active || gate.held_for(now) > 0.0 {
                1.0
            } else {
                0.0
            };
            let mic_f = if voice.is_mic_open() { 1.0 } else { 0.0 };

            device.wait_for_fences(&[fence], true, u64::MAX)?;
            device.reset_fences(&[fence])?;
            device.reset_command_buffer(cmd, vk::CommandBufferResetFlags::empty())?;
            device.begin_command_buffer(
                cmd,
                &vk::CommandBufferBeginInfo::default()
                    .flags(vk::CommandBufferUsageFlags::ONE_TIME_SUBMIT),
            )?;

            let mut acquired = [0u32; EYES];
            for eye in 0..EYES {
                let idx = swapchains[eye].acquire_image()?;
                swapchains[eye].wait_image(xr::Duration::INFINITE)?;
                acquired[eye] = idx;
                let extent = eye_extents[eye];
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
                let view_orient = recenter.mul(xr_quat(views[eye].pose.orientation));
                let pos = recenter.rotate([
                    views[eye].pose.position.x,
                    views[eye].pose.position.y,
                    views[eye].pose.position.z,
                ]);
                let push = Push {
                    corner: corner_rays(
                        view_orient,
                        views[eye].fov.angle_left,
                        views[eye].fov.angle_right,
                        views[eye].fov.angle_up,
                        views[eye].fov.angle_down,
                    ),
                    origin: [pos[0], pos[1], pos[2], beat_phase],
                    state: [now as f32, dist_m, calm_f, mic_f],
                    head: view_orient.to_array(),
                    view: [bar_norm, eye as f32, current_part as f32, react_flash],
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

        device.device_wait_idle()?;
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
    }
    Ok(())
}
