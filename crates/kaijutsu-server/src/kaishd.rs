//! Dedicated provider-only SSH subsystem. No generic kernel RPC bootstrap.
use std::{sync::Arc, time::Duration};
use kaijutsu_types::kaishd::{Hello, MAX_FRAME, Reply, Request};
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::time::timeout;

async fn frame<T: serde::de::DeserializeOwned>(reader: &mut (impl AsyncBufRead + Unpin)) -> Option<T> {
    let mut bytes = Vec::new();
    reader.take(MAX_FRAME as u64).read_until(b'\n', &mut bytes).await.ok()?;
    if bytes.pop()? != b'\n' {
        return None;
    }
    serde_json::from_slice(&bytes).ok()
}

pub(crate) async fn run_session(
    stream: russh::ChannelStream<russh::server::Msg>,
    fingerprint: String,
    kernel: Arc<kaijutsu_kernel::Kernel>,
    auth: Arc<parking_lot::Mutex<crate::AuthDb>>,
    principal: kaijutsu_types::PrincipalId,
) {
    let (read, mut write) = tokio::io::split(stream);
    let mut read = BufReader::new(read);
    let limit = Duration::from_secs(5);
    let Ok(Some(hello)) = timeout(limit, frame::<Hello>(&mut read)).await else {
        let _ = timeout(limit, write.shutdown()).await;
        return;
    };
    let Ok((binding, mut jobs)) = kernel.execution().register(fingerprint, hello) else {
        let _ = timeout(limit, write.shutdown()).await;
        return;
    };
    drop(kernel);
    let ready = async {
        write.write_all(b"ready-v1\n").await?;
        write.flush().await
    };
    if !matches!(timeout(limit, ready).await, Ok(Ok(()))) {
        return;
    }
    tracing::info!(target: "kaishd", event = "registration", outcome = "accepted");
    loop {
        let job = tokio::select! {
            biased;
            // No unsolicited frames. EOF also withdraws the provider while idle.
            _ = read.fill_buf() => return,
            job = jobs.recv() => match job { Some(job) => job, None => return },
        };
        if job.reply.is_closed() {
            continue;
        }
        // A provider can stay connected across key revocation or reassignment.
        let db = auth.clone();
        let fp = binding.fingerprint.clone();
        let lookup = tokio::task::spawn_blocking(move || db.lock().role_for(&fp));
        if !matches!(timeout(limit, lookup).await,
            Ok(Ok(Ok(Some((owner, crate::KeyRole::Kaishd))))) if owner == principal)
        {
            drop(jobs);
            drop(job);
            let _ = timeout(limit, write.shutdown()).await;
            return;
        }
        if job.reply.is_closed() {
            continue;
        }
        let request = Request {
            id: uuid::Uuid::new_v4().simple().to_string(), command: job.command,
            workspace: binding.workspace.clone(), generation: binding.generation.clone(),
        };
        let Ok(mut bytes) = serde_json::to_vec(&request) else { return };
        bytes.push(b'\n');
        let exchange = async {
            write.write_all(&bytes).await.ok()?;
            write.flush().await.ok()?;
            frame::<Reply>(&mut read).await
        };
        let start = std::time::Instant::now();
        tracing::info!(target: "kaishd", event = "dispatch", request_id = %request.id);
        let result = timeout(limit, exchange).await;
        let outcome = match &result {
            Err(_) => "timeout",
            Ok(None) => "transport_error",
            Ok(Some(reply)) if reply.id != request.id => "invalid_reply",
            Ok(Some(reply)) if reply.result.is_err() => "refused_or_failed",
            Ok(Some(_)) => "success",
        };
        tracing::info!(target: "kaishd", event = "outcome", request_id = %request.id,
            outcome, duration_us = start.elapsed().as_micros() as u64);
        let Ok(Some(reply)) = result else { return };
        if reply.id != request.id {
            return;
        }
        let _ = job.reply.send(reply.result);
    }
}
