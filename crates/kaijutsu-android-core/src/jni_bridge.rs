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
use jni::sys::{jboolean, jlong, jstring};
use parking_lot::Mutex;
use serde::Serialize;

use crate::identity::generate_ed25519_keypair;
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
