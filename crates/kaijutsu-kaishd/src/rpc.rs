//! Cap'n Proto `kaishd.capnp` client implementation (`KaishdProvider`) and wire helpers.

use std::rc::Rc;
use std::sync::Arc;

use capnp::capability::Promise;
use capnp::message::ReaderOptions;
use kaijutsu_types::kaishd::{
    CommitEvidence, CommitFingerprint, CommitRequest, InspectCommitReply,
    MAX_COMMIT_CWD_BYTES, MAX_COMMIT_DIR_BYTES, MAX_COMMIT_DIRS, MAX_COMMIT_ENV_BYTES,
    MAX_COMMIT_ENV_VARS, MAX_COMMIT_MESSAGE_BYTES, MAX_COMMIT_MESSAGES, MAX_COMMIT_PROGRAM_BYTES,
    EnvVar, FileEditMode, FileEditReply, FileEditRequest, FileReadReply, FileReadRequest,
    FileWriteReply, FileWriteRequest, Hello, MAX_QUERY_STATUS_BATCH, OpStatus, OpStatusState,
    Profile, READER_NESTING_LIMIT, READER_TRAVERSAL_LIMIT_WORDS, ReadArtifactReply,
    ReadArtifactRequest, Reject, RejectReason, RunKaishReply, RunKaishRequest, RunOutcome,
    Termination,
};

use crate::kaishd_capnp::{self, kaishd_provider};
use crate::ops::{OpTable, StartOutcome, wait_watch};

pub(crate) fn kaishd_reader_options() -> ReaderOptions {
    let mut opts = ReaderOptions::new();
    opts.traversal_limit_in_words(Some(READER_TRAVERSAL_LIMIT_WORDS as usize));
    opts.nesting_limit(READER_NESTING_LIMIT);
    opts
}

pub(crate) struct KaishdProviderImpl {
    pub(crate) ops: Arc<OpTable>,
}

#[allow(refining_impl_trait)]
impl kaishd_provider::Server for KaishdProviderImpl {
    fn ping(
        self: Rc<Self>,
        _params: kaishd_provider::PingParams,
        _results: kaishd_provider::PingResults,
    ) -> Promise<(), capnp::Error> {
        Promise::ok(())
    }

    fn run_kaish(
        self: Rc<Self>,
        params: kaishd_provider::RunKaishParams,
        mut results: kaishd_provider::RunKaishResults,
    ) -> Promise<(), capnp::Error> {
        let req = match params.get().and_then(|p| p.get_req()).and_then(read_run_req) {
            Ok(r) => r,
            Err(e) => {
                #[cfg(test)]
                self.ops.count_ordinary_start(None);
                return Promise::err(e);
            }
        };
        let started = self.ops.start(req);
        Promise::from_future(async move {
            let reply = wait_run_reply(started).await.unwrap_or_else(|| RunKaishReply::Rejected(Reject {
                reason: RejectReason::PolicyDenied,
                message: "worker dropped before recording outcome".into(),
            }));
            write_run_reply(results.get().init_res(), &reply);
            Ok(())
        })
    }

    fn inspect_commit(
        self: Rc<Self>,
        params: kaishd_provider::InspectCommitParams,
        mut results: kaishd_provider::InspectCommitResults,
    ) -> Promise<(), capnp::Error> {
        let req = params.get().and_then(|p| p.get_req()).and_then(read_commit_req);
        Promise::from_future(async move {
            let reply = match req {
                Ok(req) => self.ops.inspect_commit(&req).await,
                Err(_) => InspectCommitReply::Rejected(guarded_reject(RejectReason::InvalidProgram, true)),
            };
            let builder = results.get().init_res();
            match reply {
                InspectCommitReply::Inspected(evidence) if evidence.validate().is_ok() => {
                    write_commit_evidence(builder.init_inspected(), &evidence);
                }
                InspectCommitReply::Inspected(_) => {
                    write_reject(builder.init_rejected(), &guarded_reject(RejectReason::PolicyDenied, true));
                }
                InspectCommitReply::Rejected(reject) => {
                    write_reject(builder.init_rejected(), &guarded_reject(reject.reason, true));
                }
            }
            Ok(())
        })
    }

    fn run_guarded_commit(
        self: Rc<Self>,
        params: kaishd_provider::RunGuardedCommitParams,
        mut results: kaishd_provider::RunGuardedCommitResults,
    ) -> Promise<(), capnp::Error> {
        let request = params.get().and_then(|p| {
            let fingerprint = read_commit_fingerprint(p.get_expected_fingerprint()?)?;
            Ok((read_commit_req(p.get_req()?)?, fingerprint))
        });
        let started = match request {
            Ok((request, fingerprint)) => self.ops.start_guarded_commit(request, fingerprint),
            Err(_) => StartOutcome::Immediate(RunKaishReply::Rejected(guarded_reject(RejectReason::InvalidProgram, false))),
        };
        Promise::from_future(async move {
            let mut reply = wait_run_reply(started).await
                .ok_or_else(|| capnp::Error::failed("guarded commit outcome unknown".into()))?;
            if let RunKaishReply::Rejected(reject) = &mut reply {
                *reject = guarded_reject(reject.reason, false);
            }
            write_run_reply(results.get().init_res(), &reply);
            Ok(())
        })
    }

    fn query_status(
        self: Rc<Self>,
        params: kaishd_provider::QueryStatusParams,
        mut results: kaishd_provider::QueryStatusResults,
    ) -> Promise<(), capnp::Error> {
        let list = match params.get().and_then(|p| p.get_op_ids()) {
            Ok(l) => l,
            Err(e) => return Promise::err(e),
        };
        if (list.len() as usize) > MAX_QUERY_STATUS_BATCH {
            return Promise::err(capnp::Error::failed(format!(
                "queryStatus batch exceeds max ({MAX_QUERY_STATUS_BATCH})"
            )));
        }
        let mut ids = Vec::with_capacity(list.len() as usize);
        for item in list.iter() {
            match item.and_then(|t| t.to_str().map_err(Into::into)) {
                Ok(s) => ids.push(s.to_string()),
                Err(e) => return Promise::err(e),
            }
        }
        let statuses = self.ops.query_status(&ids);
        let mut out = results.get().init_statuses(statuses.len() as u32);
        for (i, st) in statuses.iter().enumerate() {
            write_op_status(out.reborrow().get(i as u32), st);
        }
        Promise::ok(())
    }

    fn cancel(
        self: Rc<Self>,
        params: kaishd_provider::CancelParams,
        mut results: kaishd_provider::CancelResults,
    ) -> Promise<(), capnp::Error> {
        let op_id = match params
            .get()
            .and_then(|p| p.get_op_id())
            .and_then(|t| t.to_str().map_err(Into::into))
        {
            Ok(id) => id.to_string(),
            Err(e) => return Promise::err(e),
        };
        results.get().set_cancelled(self.ops.cancel(&op_id));
        Promise::ok(())
    }

    fn await_op(
        self: Rc<Self>,
        params: kaishd_provider::AwaitOpParams,
        mut results: kaishd_provider::AwaitOpResults,
    ) -> Promise<(), capnp::Error> {
        let op_id = match params
            .get()
            .and_then(|p| p.get_op_id())
            .and_then(|t| t.to_str().map_err(Into::into))
        {
            Ok(id) => id.to_string(),
            Err(e) => return Promise::err(e),
        };
        let ops = Arc::clone(&self.ops);
        Promise::from_future(async move {
            let status = ops.await_op(&op_id).await;
            write_op_status(results.get().init_status(), &status);
            Ok(())
        })
    }

    fn file_read(
        self: Rc<Self>,
        params: kaishd_provider::FileReadParams,
        mut results: kaishd_provider::FileReadResults,
    ) -> Promise<(), capnp::Error> {
        let req = match params
            .get()
            .and_then(|p| p.get_req())
            .and_then(read_file_read_req)
        {
            Ok(r) => r,
            Err(e) => return Promise::err(e),
        };
        Promise::from_future(async move {
            let reply = self.ops.file_read(&req).await;
            write_file_read_reply(results.get().init_res(), &reply);
            Ok(())
        })
    }

    fn file_edit(
        self: Rc<Self>,
        params: kaishd_provider::FileEditParams,
        mut results: kaishd_provider::FileEditResults,
    ) -> Promise<(), capnp::Error> {
        let req = match params
            .get()
            .and_then(|p| p.get_req())
            .and_then(read_file_edit_req)
        {
            Ok(r) => r,
            Err(e) => return Promise::err(e),
        };
        Promise::from_future(async move {
            let reply = self.ops.file_edit(&req).await;
            write_file_edit_reply(results.get().init_res(), &reply);
            Ok(())
        })
    }

    fn file_write(
        self: Rc<Self>,
        params: kaishd_provider::FileWriteParams,
        mut results: kaishd_provider::FileWriteResults,
    ) -> Promise<(), capnp::Error> {
        let req = match params
            .get()
            .and_then(|p| p.get_req())
            .and_then(read_file_write_req)
        {
            Ok(r) => r,
            Err(e) => return Promise::err(e),
        };
        Promise::from_future(async move {
            let reply = self.ops.file_write(&req).await;
            write_file_write_reply(results.get().init_res(), &reply);
            Ok(())
        })
    }

    fn read_artifact(
        self: Rc<Self>,
        params: kaishd_provider::ReadArtifactParams,
        mut results: kaishd_provider::ReadArtifactResults,
    ) -> Promise<(), capnp::Error> {
        let req = match params
            .get()
            .and_then(|p| p.get_req())
            .and_then(read_artifact_req)
        {
            Ok(r) => r,
            Err(e) => return Promise::err(e),
        };
        Promise::from_future(async move {
            let reply = self.ops.read_artifact(&req).await;
            write_read_artifact_reply(results.get().init_res(), &reply);
            Ok(())
        })
    }
}

pub(crate) fn write_hello(mut builder: kaishd_capnp::hello::Builder<'_>, hello: &Hello) {
    builder.set_protocol_major(hello.protocol_major);
    builder.set_provider(&hello.provider);
    builder.set_workspace(&hello.workspace);
    builder.set_workspace_root(&hello.workspace_root);
    builder.set_generation(&hello.generation);
    builder.set_boot_id(&hello.boot_id);
    builder.set_conn_seq(hello.conn_seq);
    builder.set_profile(match hello.profile {
        Profile::ReadOnly => kaishd_capnp::Profile::ReadOnly,
        Profile::Exec => kaishd_capnp::Profile::Exec,
    });
    builder.set_max_concurrent_ops(hello.max_concurrent_ops);
    builder.set_confinement_backend(&hello.confinement_backend);
    builder.set_label(hello.label.as_deref().unwrap_or(""));
}

fn read_run_req(
    reader: kaishd_capnp::run_kaish_request::Reader<'_>,
) -> capnp::Result<RunKaishRequest> {
    let stdin = match reader.get_stdin().which()? {
        kaishd_capnp::run_kaish_request::stdin::None(()) => None,
        kaishd_capnp::run_kaish_request::stdin::Bytes(b) => Some(b?.to_vec()),
    };
    let env_list = reader.get_env()?;
    let mut env = Vec::with_capacity(env_list.len() as usize);
    for item in env_list.iter() {
        env.push(EnvVar {
            name: item.get_name()?.to_str()?.to_string(),
            value: item.get_value()?.to_str()?.to_string(),
        });
    }
    Ok(RunKaishRequest {
        op_id: reader.get_op_id()?.to_str()?.to_string(),
        workspace: reader.get_workspace()?.to_str()?.to_string(),
        generation: reader.get_generation()?.to_str()?.to_string(),
        cwd: reader.get_cwd()?.to_str()?.to_string(),
        program: reader.get_program()?.to_str()?.to_string(),
        stdin,
        env,
        timeout_ms: reader.get_timeout_ms(),
        output_limit_bytes: reader.get_output_limit_bytes(),
        read_only: reader.get_read_only(),
        background: reader.get_background(),
    })
}

async fn wait_run_reply(outcome: StartOutcome) -> Option<RunKaishReply> {
    match outcome {
        StartOutcome::Immediate(reply) => Some(reply),
        StartOutcome::Running(mut rx) => wait_watch(&mut rx).await,
    }
}

fn guarded_reject(reason: RejectReason, inspection: bool) -> Reject {
    Reject { reason, message: reason.guarded_commit_message(inspection).into() }
}

fn invalid_commit_request() -> capnp::Error {
    capnp::Error::failed("invalid or oversized guarded commit request".into())
}

fn read_commit_req(reader: kaishd_capnp::commit_request::Reader<'_>) -> capnp::Result<CommitRequest> {
    let run = reader.get_run()?;
    let env = run.get_env()?;
    if !matches!(run.get_stdin().which()?, kaishd_capnp::run_kaish_request::stdin::None(()))
        || run.get_read_only() || run.get_background()
        || run.get_op_id()?.len() > 128 || run.get_workspace()?.len() > 128 || run.get_generation()?.len() > 128
        || run.get_cwd()?.len() > MAX_COMMIT_CWD_BYTES || run.get_program()?.len() > MAX_COMMIT_PROGRAM_BYTES
        || env.len() as usize > MAX_COMMIT_ENV_VARS
    {
        return Err(invalid_commit_request());
    }
    let mut remaining = MAX_COMMIT_ENV_BYTES;
    for entry in env.iter() {
        remaining = remaining.checked_sub(entry.get_name()?.len() + entry.get_value()?.len())
            .ok_or_else(invalid_commit_request)?;
    }
    let req = CommitRequest {
        run: read_run_req(run)?,
        dirs: read_commit_parts(reader.get_dirs()?, MAX_COMMIT_DIRS, MAX_COMMIT_DIR_BYTES)?,
        messages: read_commit_parts(reader.get_messages()?, MAX_COMMIT_MESSAGES, MAX_COMMIT_MESSAGE_BYTES)?,
    };
    req.validate().map_err(|_| invalid_commit_request())?;
    Ok(req)
}

fn read_commit_parts(list: capnp::text_list::Reader<'_>, max_parts: usize, mut remaining: usize) -> capnp::Result<Vec<String>> {
    if list.len() as usize > max_parts {
        return Err(invalid_commit_request());
    }
    let mut parts = Vec::with_capacity(list.len() as usize);
    for part in list.iter() {
        let part = part?;
        remaining = remaining.checked_sub(part.len()).ok_or_else(invalid_commit_request)?;
        parts.push(part.to_str()?.into());
    }
    Ok(parts)
}

fn read_commit_fingerprint(reader: kaishd_capnp::commit_fingerprint::Reader<'_>) -> capnp::Result<CommitFingerprint> {
    let fingerprint = CommitFingerprint {
        version: reader.get_version(),
        digest: reader.get_digest()?.try_into().map_err(|_| invalid_commit_request())?,
    };
    fingerprint.validate().map_err(|_| invalid_commit_request())?;
    Ok(fingerprint)
}

fn write_commit_evidence(mut builder: kaishd_capnp::commit_evidence::Builder<'_>, evidence: &CommitEvidence) {
    builder.set_added(&evidence.added);
    builder.set_message(&evidence.message);
    builder.set_remotes(&evidence.remotes);
    builder.set_author_email(&evidence.author_email);
    builder.set_committer_email(&evidence.committer_email);
    let mut fingerprint = builder.init_fingerprint();
    fingerprint.set_version(evidence.fingerprint.version);
    fingerprint.set_digest(&evidence.fingerprint.digest);
}

fn read_file_read_req(
    reader: kaishd_capnp::file_read_request::Reader<'_>,
) -> capnp::Result<FileReadRequest> {
    Ok(FileReadRequest {
        workspace: reader.get_workspace()?.to_str()?.to_string(),
        generation: reader.get_generation()?.to_str()?.to_string(),
        cwd: reader.get_cwd()?.to_str()?.to_string(),
        path: reader.get_path()?.to_str()?.to_string(),
        offset: reader.get_offset(),
        limit: reader.get_limit(),
    })
}

fn read_file_edit_req(
    reader: kaishd_capnp::file_edit_request::Reader<'_>,
) -> capnp::Result<FileEditRequest> {
    let mode = match reader.get_mode().which()? {
        kaishd_capnp::file_edit_request::mode::OldString(o) => {
            let o = o?;
            FileEditMode::OldString {
                old_string: o.get_old_string()?.to_str()?.to_string(),
                replace_all: o.get_replace_all(),
            }
        }
        kaishd_capnp::file_edit_request::mode::Anchor(a) => FileEditMode::Anchor {
            anchor: a?.get_anchor()?.to_str()?.to_string(),
        },
    };
    Ok(FileEditRequest {
        workspace: reader.get_workspace()?.to_str()?.to_string(),
        generation: reader.get_generation()?.to_str()?.to_string(),
        cwd: reader.get_cwd()?.to_str()?.to_string(),
        path: reader.get_path()?.to_str()?.to_string(),
        mode,
        new_string: reader.get_new_string()?.to_str()?.to_string(),
    })
}

fn read_file_write_req(
    reader: kaishd_capnp::file_write_request::Reader<'_>,
) -> capnp::Result<FileWriteRequest> {
    Ok(FileWriteRequest {
        workspace: reader.get_workspace()?.to_str()?.to_string(),
        generation: reader.get_generation()?.to_str()?.to_string(),
        cwd: reader.get_cwd()?.to_str()?.to_string(),
        path: reader.get_path()?.to_str()?.to_string(),
        content: reader.get_content()?.to_vec(),
    })
}

fn read_artifact_req(
    reader: kaishd_capnp::read_artifact_request::Reader<'_>,
) -> capnp::Result<ReadArtifactRequest> {
    Ok(ReadArtifactRequest {
        workspace: reader.get_workspace()?.to_str()?.to_string(),
        generation: reader.get_generation()?.to_str()?.to_string(),
        cwd: reader.get_cwd()?.to_str()?.to_string(),
        path: reader.get_path()?.to_str()?.to_string(),
        offset: reader.get_offset(),
        max_bytes: reader.get_max_bytes(),
    })
}

fn write_read_artifact_reply(
    builder: kaishd_capnp::read_artifact_reply::Builder<'_>,
    reply: &ReadArtifactReply,
) {
    match reply {
        ReadArtifactReply::Ok(o) => {
            let mut b = builder.init_ok();
            b.set_data(&o.data);
            b.set_total_bytes(o.total_bytes);
            b.set_eof(o.eof);
            b.set_path(&o.path);
        }
        ReadArtifactReply::Rejected(r) => write_reject(builder.init_rejected(), r),
    }
}

fn write_reject(mut builder: kaishd_capnp::reject::Builder<'_>, rej: &Reject) {
    builder.set_reason(match rej.reason {
        RejectReason::Busy => kaishd_capnp::RejectReason::Busy,
        RejectReason::PolicyDenied => kaishd_capnp::RejectReason::PolicyDenied,
        RejectReason::WorkspaceMismatch => kaishd_capnp::RejectReason::WorkspaceMismatch,
        RejectReason::InvalidCwd => kaishd_capnp::RejectReason::InvalidCwd,
        RejectReason::InvalidProgram => kaishd_capnp::RejectReason::InvalidProgram,
        RejectReason::StaleAnchor => kaishd_capnp::RejectReason::StaleAnchor,
    });
    builder.set_message(&rej.message);
}

fn write_outcome(mut builder: kaishd_capnp::run_outcome::Builder<'_>, o: &RunOutcome) {
    builder.set_exit_code(o.exit_code);
    builder.set_termination(match o.termination {
        Termination::Normal => kaishd_capnp::Termination::Normal,
        Termination::TimedOut => kaishd_capnp::Termination::TimedOut,
        Termination::Canceled => kaishd_capnp::Termination::Canceled,
    });
    builder.set_stdout(&o.stdout);
    builder.set_stderr(&o.stderr);
    builder.set_data_json(o.data_json.as_deref().unwrap_or(""));
    builder.set_content_type(o.content_type.as_deref().unwrap_or(""));
    builder.set_cwd(&o.cwd);
    builder.set_truncated(o.truncated);
    builder.set_duration_us(o.duration_us);
    builder.set_source_head(o.source_head.as_deref().unwrap_or(""));
}

fn write_run_reply(builder: kaishd_capnp::run_kaish_reply::Builder<'_>, reply: &RunKaishReply) {
    match reply {
        RunKaishReply::Completed(o) => write_outcome(builder.init_completed(), o),
        RunKaishReply::Rejected(r) => write_reject(builder.init_rejected(), r),
    }
}

fn write_op_status(mut builder: kaishd_capnp::op_status::Builder<'_>, st: &OpStatus) {
    builder.set_op_id(&st.op_id);
    let mut state = builder.get_state();
    match &st.state {
        OpStatusState::Running => state.set_running(()),
        OpStatusState::Completed(o) => write_outcome(state.init_completed(), o),
        OpStatusState::Rejected(r) => write_reject(state.init_rejected(), r),
        OpStatusState::Unknown => state.set_unknown(()),
    }
}

fn write_file_read_reply(
    builder: kaishd_capnp::file_read_reply::Builder<'_>,
    reply: &FileReadReply,
) {
    match reply {
        FileReadReply::Ok(o) => {
            let mut b = builder.init_ok();
            b.set_content(&o.content);
            b.set_total_lines(o.total_lines);
            b.set_shown_from(o.shown_from);
            b.set_shown_to(o.shown_to);
            b.set_truncated(o.truncated);
            b.set_path(&o.path);
        }
        FileReadReply::Rejected(r) => write_reject(builder.init_rejected(), r),
    }
}

fn write_file_edit_reply(
    builder: kaishd_capnp::file_edit_reply::Builder<'_>,
    reply: &FileEditReply,
) {
    match reply {
        FileEditReply::Ok(o) => {
            let mut b = builder.init_ok();
            b.set_message(&o.message);
            b.set_path(&o.path);
            b.set_lines_changed(o.lines_changed);
        }
        FileEditReply::Rejected(r) => write_reject(builder.init_rejected(), r),
    }
}

fn write_file_write_reply(
    builder: kaishd_capnp::file_write_reply::Builder<'_>,
    reply: &FileWriteReply,
) {
    match reply {
        FileWriteReply::Ok(o) => {
            let mut b = builder.init_ok();
            b.set_bytes_written(o.bytes_written);
            b.set_path(&o.path);
        }
        FileWriteReply::Rejected(r) => write_reject(builder.init_rejected(), r),
    }
}
