//! Thin JNI bridge for Android Kotlin callers (`--features jni`).
//!
//! Keeps the surface deliberately small: JSON-in / JSON-out over opaque
//! integer handles backed by a mutex-guarded `Arc<MobileSession>` table so
//! concurrent calls and `disconnect` can never use-after-free or double-free.
//! Every entrypoint catches panics so Rust unwinds never abort the Android JVM.

use std::collections::HashMap;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Arc, LazyLock};

use jni::JNIEnv;
use jni::objects::{JClass, JString};
use jni::sys::{jboolean, jbyteArray, jint, jlong, jstring};
use parking_lot::Mutex;
use serde::Serialize;

use crate::audio::{encode_audio_frame, encode_error_frame};
use crate::identity::generate_ed25519_keypair;
use crate::media::{
    encode_media_bytes_frame, encode_media_error_frame, measure_abc_systems_for_voice,
    render_abc_system_png_for_voice, render_abc_to_png, render_svg_to_png,
};
use crate::notify::parse_notify_payload;
use crate::session::{MobileAskAction, MobileConnectConfig, MobileSession};

static SESSIONS: LazyLock<Mutex<HashMap<jlong, Arc<MobileSession>>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));
static NEXT_HANDLE: AtomicI64 = AtomicI64::new(1);

#[derive(Serialize)]
#[serde(tag = "ok")]
enum JniReply<T: Serialize> {
    #[serde(rename = "true")]
    Ok { data: T },
    #[serde(rename = "false")]
    Err { error: String },
}

fn reply_json<T: Serialize>(env: &mut JNIEnv, res: Result<T, String>) -> jstring {
    let json = match res {
        Ok(data) => serde_json::to_string(&JniReply::Ok { data })
            .unwrap_or_else(|e| format!(r#"{{"ok":"false","error":"serialize: {e}"}}"#)),
        Err(error) => serde_json::to_string(&JniReply::<()>::Err { error })
            .unwrap_or_else(|_| r#"{"ok":"false","error":"serialize error"}"#.to_string()),
    };
    env.new_string(json)
        .map(|s| s.into_raw())
        .unwrap_or(std::ptr::null_mut())
}

fn catch_reply<T: Serialize, F>(env: &mut JNIEnv, f: F) -> jstring
where
    F: FnOnce(&mut JNIEnv) -> Result<T, String>,
{
    let res = match catch_unwind(AssertUnwindSafe(|| f(env))) {
        Ok(r) => r,
        Err(payload) => {
            let msg = payload
                .downcast_ref::<&str>()
                .copied()
                .or_else(|| payload.downcast_ref::<String>().map(String::as_str))
                .unwrap_or("unknown panic");
            Err(format!("native panic: {msg}"))
        }
    };
    reply_json(env, res)
}

fn read_str(env: &mut JNIEnv, s: JString) -> Result<String, String> {
    env.get_string(&s)
        .map(|js| js.into())
        .map_err(|e| format!("jni string read failed: {e}"))
}

fn session_arc(handle: jlong) -> Result<Arc<MobileSession>, String> {
    if handle <= 0 {
        return Err("null session handle".into());
    }
    SESSIONS
        .lock()
        .get(&handle)
        .cloned()
        .ok_or_else(|| "session disconnected".into())
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_kaijutsu_android_core_NativeBridge_generateKeypair(
    mut env: JNIEnv,
    _class: JClass,
    comment: JString,
) -> jstring {
    catch_reply(&mut env, |env| {
        let c = read_str(env, comment)?;
        generate_ed25519_keypair(&c)
    })
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_kaijutsu_android_core_NativeBridge_parseNotifyPayload(
    mut env: JNIEnv,
    _class: JClass,
    raw_json: JString,
) -> jstring {
    catch_reply(&mut env, |env| {
        let s = read_str(env, raw_json)?;
        parse_notify_payload(&s)
    })
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_kaijutsu_android_core_NativeBridge_connect(
    mut env: JNIEnv,
    _class: JClass,
    config_json: JString,
) -> jstring {
    catch_reply(&mut env, |env| {
        let raw = read_str(env, config_json)?;
        let cfg: MobileConnectConfig =
            serde_json::from_str(&raw).map_err(|e| format!("invalid connect config: {e}"))?;
        let session = Arc::new(MobileSession::connect(cfg)?);
        let handle = NEXT_HANDLE.fetch_add(1, Ordering::Relaxed);
        SESSIONS.lock().insert(handle, session);
        Ok(handle)
    })
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_kaijutsu_android_core_NativeBridge_disconnect(
    _env: JNIEnv,
    _class: JClass,
    handle: jlong,
) {
    let _ = catch_unwind(AssertUnwindSafe(|| {
        if handle > 0 {
            let removed = SESSIONS.lock().remove(&handle);
            drop(removed);
        }
    }));
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_kaijutsu_android_core_NativeBridge_connectionState(
    mut env: JNIEnv,
    _class: JClass,
    handle: jlong,
) -> jstring {
    catch_reply(&mut env, |_| {
        let session = session_arc(handle)?;
        Ok(session.connection_state())
    })
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_kaijutsu_android_core_NativeBridge_suspend(
    mut env: JNIEnv,
    _class: JClass,
    handle: jlong,
) -> jstring {
    catch_reply(&mut env, |_| {
        let session = session_arc(handle)?;
        session.suspend()
    })
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_kaijutsu_android_core_NativeBridge_resume(
    mut env: JNIEnv,
    _class: JClass,
    handle: jlong,
) -> jstring {
    catch_reply(&mut env, |_| {
        let session = session_arc(handle)?;
        session.resume()
    })
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_kaijutsu_android_core_NativeBridge_reconnectNow(
    mut env: JNIEnv,
    _class: JClass,
    handle: jlong,
) -> jstring {
    catch_reply(&mut env, |_| {
        let session = session_arc(handle)?;
        session.reconnect_now()
    })
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_kaijutsu_android_core_NativeBridge_listContexts(
    mut env: JNIEnv,
    _class: JClass,
    handle: jlong,
) -> jstring {
    catch_reply(&mut env, |_| {
        let session = session_arc(handle)?;
        session.list_contexts()
    })
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_kaijutsu_android_core_NativeBridge_refreshTranscript(
    mut env: JNIEnv,
    _class: JClass,
    handle: jlong,
    context_id: JString,
    reset_baseline: jboolean,
) -> jstring {
    catch_reply(&mut env, |env| {
        let ctx = read_str(env, context_id)?;
        let session = session_arc(handle)?;
        session.refresh_transcript(&ctx, reset_baseline != 0)
    })
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_kaijutsu_android_core_NativeBridge_pollTranscript(
    mut env: JNIEnv,
    _class: JClass,
    handle: jlong,
    context_id: JString,
    applied_token: JString,
) -> jstring {
    catch_reply(&mut env, |env| {
        let ctx = read_str(env, context_id)?;
        let token = if applied_token.is_null() { None } else { Some(read_str(env, applied_token)?) };
        session_arc(handle)?.poll_transcript(&ctx, token.as_deref())
    })
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_kaijutsu_android_core_NativeBridge_toggleBlockFold(
    mut env: JNIEnv,
    _class: JClass,
    handle: jlong,
    context_id: JString,
    block_key: JString,
) -> jstring {
    catch_reply(&mut env, |env| {
        let ctx = read_str(env, context_id)?;
        let key = read_str(env, block_key)?;
        let session = session_arc(handle)?;
        session.toggle_block_fold(&ctx, &key)
    })
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_kaijutsu_android_core_NativeBridge_waitConnected(
    mut env: JNIEnv,
    _class: JClass,
    handle: jlong,
    timeout_ms: jlong,
) -> jstring {
    catch_reply(&mut env, |_| {
        let session = session_arc(handle)?;
        session.wait_connected(timeout_ms.max(0) as u64)
    })
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_kaijutsu_android_core_NativeBridge_sendMessage(
    mut env: JNIEnv,
    _class: JClass,
    handle: jlong,
    context_id: JString,
    text: JString,
    input_source: JString,
) -> jstring {
    catch_reply(&mut env, |env| {
        let ctx = read_str(env, context_id)?;
        let body = read_str(env, text)?;
        let src = read_str(env, input_source)?;
        let src_opt = (!src.trim().is_empty()).then_some(src);
        let session = session_arc(handle)?;
        Ok(session.send_message_with_source(&ctx, &body, src_opt.as_deref()))
    })
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_kaijutsu_android_core_NativeBridge_reconcilePending(
    mut env: JNIEnv,
    _class: JClass,
    handle: jlong,
    pending_id: JString,
) -> jstring {
    catch_reply(&mut env, |env| {
        let pid = read_str(env, pending_id)?;
        let session = session_arc(handle)?;
        Ok(session.reconcile_pending(&pid))
    })
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_kaijutsu_android_core_NativeBridge_interruptTurn(
    mut env: JNIEnv,
    _class: JClass,
    handle: jlong,
    context_id: JString,
    immediate: jboolean,
) -> jstring {
    catch_reply(&mut env, |env| {
        let ctx = read_str(env, context_id)?;
        let session = session_arc(handle)?;
        session.interrupt_turn(&ctx, immediate != 0)
    })
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_kaijutsu_android_core_NativeBridge_listAsks(
    mut env: JNIEnv,
    _class: JClass,
    handle: jlong,
    include_history: jboolean,
) -> jstring {
    catch_reply(&mut env, |_| {
        let session = session_arc(handle)?;
        session.list_asks(include_history != 0)
    })
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_kaijutsu_android_core_NativeBridge_decideAsk(
    mut env: JNIEnv,
    _class: JClass,
    handle: jlong,
    request_id: JString,
    action_json: JString,
    reason: JString,
) -> jstring {
    catch_reply(&mut env, |env| {
        let req_id = read_str(env, request_id)?;
        let act_raw = read_str(env, action_json)?;
        let action: MobileAskAction =
            serde_json::from_str(&act_raw).map_err(|e| format!("invalid action: {e}"))?;
        let reason_str = read_str(env, reason)?;
        let reason_opt = (!reason_str.trim().is_empty()).then_some(reason_str);
        let session = session_arc(handle)?;
        session.decide_ask(&req_id, action, reason_opt)
    })
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_kaijutsu_android_core_NativeBridge_setAudioMonitorEnabled(
    mut env: JNIEnv,
    _class: JClass,
    handle: jlong,
    enabled: jboolean,
) -> jstring {
    catch_reply(&mut env, |_| {
        let session = session_arc(handle)?;
        session.set_audio_monitor_enabled(enabled != 0);
        Ok(session.audio_monitor_status())
    })
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_kaijutsu_android_core_NativeBridge_audioMonitorStatus(
    mut env: JNIEnv,
    _class: JClass,
    handle: jlong,
) -> jstring {
    catch_reply(&mut env, |_| {
        let session = session_arc(handle)?;
        Ok(session.audio_monitor_status())
    })
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_kaijutsu_android_core_NativeBridge_pollAudioEvent(
    env: JNIEnv,
    _class: JClass,
    handle: jlong,
    timeout_ms: jlong,
) -> jbyteArray {
    let res = catch_unwind(AssertUnwindSafe(|| {
        let Ok(session) = session_arc(handle) else {
            return None;
        };
        session
            .poll_audio_event(timeout_ms.max(0) as u64)
            .map(|ev| encode_audio_frame(&ev))
    }));
    match res {
        Ok(Some(bytes)) => env
            .byte_array_from_slice(&bytes)
            .map(|arr| arr.into_raw())
            .unwrap_or(std::ptr::null_mut()),
        _ => std::ptr::null_mut(),
    }
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_kaijutsu_android_core_NativeBridge_fetchCasAudio(
    mut env: JNIEnv,
    _class: JClass,
    handle: jlong,
    hash: JString,
    label: JString,
) -> jbyteArray {
    let bytes = match catch_unwind(AssertUnwindSafe(|| -> Result<Vec<u8>, String> {
        let h = read_str(&mut env, hash)?;
        let lbl = read_str(&mut env, label)?;
        let lbl_opt = (!lbl.trim().is_empty()).then_some(lbl);
        let session = session_arc(handle)?;
        let ev = session.fetch_cas_audio(&h, lbl_opt.as_deref())?;
        Ok(encode_audio_frame(&ev))
    })) {
        Ok(Ok(frame)) => frame,
        Ok(Err(e)) => encode_error_frame(&e),
        Err(payload) => {
            let msg = payload
                .downcast_ref::<&str>()
                .copied()
                .or_else(|| payload.downcast_ref::<String>().map(String::as_str))
                .unwrap_or("unknown panic");
            encode_error_frame(&format!("native panic: {msg}"))
        }
    };
    env.byte_array_from_slice(&bytes)
        .map(|arr| arr.into_raw())
        .unwrap_or(std::ptr::null_mut())
}

fn reply_media_bytes(env: &mut JNIEnv, res: Result<Vec<u8>, String>) -> jbyteArray {
    let frame = match res {
        Ok(bytes) => encode_media_bytes_frame(&bytes),
        Err(err) => encode_media_error_frame(&err),
    };
    env.byte_array_from_slice(&frame)
        .map(|arr| arr.into_raw())
        .unwrap_or(std::ptr::null_mut())
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_kaijutsu_android_core_NativeBridge_fetchCasMedia(
    mut env: JNIEnv,
    _class: JClass,
    handle: jlong,
    hash: JString,
) -> jbyteArray {
    let frame = match catch_unwind(AssertUnwindSafe(|| -> Result<Vec<u8>, String> {
        let h = read_str(&mut env, hash)?;
        let session = session_arc(handle)?;
        Ok(session.fetch_cas_media_frame(&h))
    })) {
        Ok(Ok(bytes)) => bytes,
        Ok(Err(msg)) => encode_media_error_frame(&msg),
        Err(_) => encode_media_error_frame("native panic in fetchCasMedia"),
    };
    match env.byte_array_from_slice(&frame) {
        Ok(arr) => arr.into_raw(),
        Err(_) => std::ptr::null_mut(),
    }
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_kaijutsu_android_core_NativeBridge_uploadAudioClip(
    mut env: JNIEnv,
    _class: JClass,
    handle: jlong,
    context_id: JString,
    wav_bytes: jbyteArray,
    caption: JString,
    trigger_turn: jboolean,
) -> jstring {
    catch_reply(&mut env, |env| {
        let ctx = read_str(env, context_id)?;
        let cap = read_str(env, caption)?;
        let cap_opt = (!cap.trim().is_empty()).then_some(cap);
        let jarr = unsafe { jni::objects::JByteArray::from_raw(wav_bytes) };
        let bytes = env
            .convert_byte_array(&jarr)
            .map_err(|e| format!("failed to read WAV byte array: {e}"))?;
        // Do not delete local ref owned by JVM caller.
        let _ = jarr.into_raw();
        let session = session_arc(handle)?;
        session.upload_audio_clip(&ctx, &bytes, cap_opt.as_deref(), trigger_turn != 0)
    })
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_kaijutsu_android_core_NativeBridge_uploadMidiClip(
    mut env: JNIEnv,
    _class: JClass,
    handle: jlong,
    context_id: JString,
    midi_bytes: jbyteArray,
    duration_ms: jlong,
    summary_prompt: JString,
    trigger_turn: jboolean,
) -> jstring {
    catch_reply(&mut env, |env| {
        let ctx = read_str(env, context_id)?;
        let prompt = read_str(env, summary_prompt)?;
        let prompt_opt = (!prompt.trim().is_empty()).then_some(prompt);
        let jarr = unsafe { jni::objects::JByteArray::from_raw(midi_bytes) };
        let bytes = env
            .convert_byte_array(&jarr)
            .map_err(|e| format!("failed to read MIDI byte array: {e}"))?;
        let _ = jarr.into_raw();
        let session = session_arc(handle)?;
        session.upload_midi_clip(
            &ctx,
            &bytes,
            duration_ms.max(0) as u64,
            prompt_opt.as_deref(),
            trigger_turn != 0,
        )
    })
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_kaijutsu_android_core_NativeBridge_uploadImageClip(
    mut env: JNIEnv,
    _class: JClass,
    handle: jlong,
    context_id: JString,
    image_bytes: jbyteArray,
    caption: JString,
    trigger_turn: jboolean,
) -> jstring {
    catch_reply(&mut env, |env| {
        let ctx = read_str(env, context_id)?;
        let cap = read_str(env, caption)?;
        let cap_opt = (!cap.trim().is_empty()).then_some(cap);
        let jarr = unsafe { jni::objects::JByteArray::from_raw(image_bytes) };
        let bytes = env
            .convert_byte_array(&jarr)
            .map_err(|e| format!("failed to read image byte array: {e}"))?;
        let _ = jarr.into_raw();
        let session = session_arc(handle)?;
        session.upload_image_clip(&ctx, &bytes, cap_opt.as_deref(), trigger_turn != 0)
    })
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_kaijutsu_android_core_NativeBridge_renderSvgPng(
    mut env: JNIEnv,
    _class: JClass,
    svg: JString,
    max_width_px: jint,
    light_paper_bg: jboolean,
) -> jbyteArray {
    let res = match catch_unwind(AssertUnwindSafe(|| -> Result<Vec<u8>, String> {
        let raw = read_str(&mut env, svg)?;
        let width = max_width_px.max(120) as u32;
        let bg = (light_paper_bg != 0).then_some([0xFA, 0xF8, 0xF4, 0xFF]);
        render_svg_to_png(&raw, width, bg)
    })) {
        Ok(r) => r,
        Err(_) => Err("native panic in renderSvgPng".into()),
    };
    reply_media_bytes(&mut env, res)
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_kaijutsu_android_core_NativeBridge_renderAbcPng(
    mut env: JNIEnv,
    _class: JClass,
    abc_source: JString,
    target_width_px: jint,
) -> jbyteArray {
    let res = match catch_unwind(AssertUnwindSafe(|| -> Result<Vec<u8>, String> {
        let src = read_str(&mut env, abc_source)?;
        let width = target_width_px.max(320) as u32;
        render_abc_to_png(&src, width)
    })) {
        Ok(r) => r,
        Err(_) => Err("native panic in renderAbcPng".into()),
    };
    reply_media_bytes(&mut env, res)
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_kaijutsu_android_core_NativeBridge_measureAbcSystems(
    mut env: JNIEnv,
    _class: JClass,
    abc_source: JString,
    target_width_px: jint,
    staff_scale_pct: jint,
    voice_filter: JString,
) -> jstring {
    catch_reply(&mut env, |env| {
        let src = read_str(env, abc_source)?;
        let voice = read_str(env, voice_filter)?;
        let voice_opt = (!voice.trim().is_empty()).then_some(voice);
        let width = target_width_px.max(320) as u32;
        let scale = staff_scale_pct.clamp(70, 160) as u32;
        measure_abc_systems_for_voice(&src, width, scale, voice_opt.as_deref())
    })
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_kaijutsu_android_core_NativeBridge_renderAbcSystemPng(
    mut env: JNIEnv,
    _class: JClass,
    abc_source: JString,
    system_index: jint,
    target_width_px: jint,
    staff_scale_pct: jint,
    voice_filter: JString,
) -> jbyteArray {
    let res = match catch_unwind(AssertUnwindSafe(|| -> Result<Vec<u8>, String> {
        let src = read_str(&mut env, abc_source)?;
        let voice = read_str(&mut env, voice_filter)?;
        let voice_opt = (!voice.trim().is_empty()).then_some(voice);
        let idx = system_index.max(0) as usize;
        let width = target_width_px.max(320) as u32;
        let scale = staff_scale_pct.clamp(70, 160) as u32;
        render_abc_system_png_for_voice(&src, idx, width, scale, voice_opt.as_deref())
    })) {
        Ok(r) => r,
        Err(_) => Err("native panic in renderAbcSystemPng".into()),
    };
    reply_media_bytes(&mut env, res)
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_kaijutsu_android_core_NativeBridge_beatState(
    mut env: JNIEnv,
    _class: JClass,
    handle: jlong,
) -> jstring {
    catch_reply(&mut env, |_| {
        let session = session_arc(handle)?;
        Ok(session.beat_state())
    })
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_kaijutsu_android_core_NativeBridge_updateAudioTelemetry(
    mut env: JNIEnv,
    _class: JClass,
    handle: jlong,
    route: JString,
    measured_latency_ms: jlong,
    latency_source: JString,
    manual_nudge_ms: jlong,
    display_hz: jint,
    underrun_count: jlong,
) -> jstring {
    catch_reply(&mut env, |env| {
        let r = read_str(env, route)?;
        let src = read_str(env, latency_source)?;
        let session = session_arc(handle)?;
        session.update_audio_telemetry(
            r,
            measured_latency_ms.max(0) as u64,
            src,
            manual_nudge_ms,
            display_hz.max(30) as u32,
            underrun_count.max(0) as u64,
        );
        Ok(true)
    })
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_kaijutsu_android_core_NativeBridge_standTelemetry(
    mut env: JNIEnv,
    _class: JClass,
    handle: jlong,
    device: JString,
    mode: JString,
) -> jstring {
    catch_reply(&mut env, |env| {
        let dev = read_str(env, device)?;
        let m = read_str(env, mode)?;
        let session = session_arc(handle)?;
        Ok(session.stand_telemetry(&dev, &m))
    })
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_kaijutsu_android_core_NativeBridge_updateSurfaceState(
    mut env: JNIEnv,
    _class: JClass,
    handle: jlong,
    state_json: JString,
) -> jstring {
    catch_reply(&mut env, |env| {
        let raw = read_str(env, state_json)?;
        let state: kaijutsu_types::SurfaceState =
            serde_json::from_str(&raw).map_err(|e| format!("invalid surface state json: {e}"))?;
        let session = session_arc(handle)?;
        session.update_surface_state(state);
        Ok(true)
    })
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_kaijutsu_android_core_NativeBridge_setSurfaceAliases(
    mut env: JNIEnv,
    _class: JClass,
    handle: jlong,
    aliases_json: JString,
) -> jstring {
    catch_reply(&mut env, |env| {
        let raw = read_str(env, aliases_json)?;
        let aliases: Vec<String> =
            serde_json::from_str(&raw).map_err(|e| format!("invalid aliases json: {e}"))?;
        let session = session_arc(handle)?;
        session.set_surface_aliases(aliases);
        Ok(true)
    })
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_kaijutsu_android_core_NativeBridge_pollSurfaceCommand(
    mut env: JNIEnv,
    _class: JClass,
    handle: jlong,
    timeout_ms: jlong,
) -> jstring {
    catch_reply(&mut env, |_env| {
        let session = session_arc(handle)?;
        Ok(session.poll_surface_command(timeout_ms.max(0) as u64))
    })
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_kaijutsu_android_core_NativeBridge_replySurfaceCommand(
    mut env: JNIEnv,
    _class: JClass,
    handle: jlong,
    cue_id: JString,
    reply_json: JString,
) -> jstring {
    catch_reply(&mut env, |env| {
        let id = read_str(env, cue_id)?;
        let raw = read_str(env, reply_json)?;
        let reply: kaijutsu_types::SurfaceCommandReply =
            serde_json::from_str(&raw).map_err(|e| format!("invalid surface reply json: {e}"))?;
        let session = session_arc(handle)?;
        Ok(session.reply_surface_command(&id, reply))
    })
}
