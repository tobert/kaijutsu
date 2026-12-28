//! Reusable loopback `kaijutsu-kaishd` (`Profile::Exec`) harness for integration tests.
//!
//! Connects over the real `kaijutsu-kaishd` SSH subsystem using standalone
//! `kaishd.capnp` and an enrolled `KeyRole::Kaishd` key. Executes workspace
//! programs and confined file writes inside the provider's temp directory so
//! tests never rely on in-kernel `ExternalExec::Allow`.

use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant};

use capnp::capability::Promise;
use capnp_rpc::{RpcSystem, rpc_twoparty_capnp, twoparty};
use futures::AsyncReadExt;
use kaish_kernel::{ExecuteOptions, Kernel as KaishKernel, KernelConfig};
use kaijutsu_client::{HostKeyPolicy, KeySource, SshClient, SshConfig};
use kaijutsu_server::kaishd_capnp::{self, kaishd_host, kaishd_provider};
use kaijutsu_server::{AuthDb, KeyRole, kaishd_reader_options};
use kaijutsu_types::kaishd::{
    Hello, PROTOCOL_VERSION, Profile, RejectReason, Termination, normalize_rel_cwd,
};
use kaijutsu_types::{PrincipalId, SSH_KAISHD_SUBSYSTEM};
use russh::keys::{Algorithm, HashAlg, PrivateKey};
use tokio_util::compat::TokioAsyncReadCompatExt;

pub struct LoopbackKaishd {
    pub fingerprint: String,
    pub workspace: String,
    pub generation: String,
    pub label: String,
    pub root: PathBuf,
    disconnector: capnp_rpc::Disconnector<rpc_twoparty_capnp::Side>,
    rpc_task: tokio::task::JoinHandle<Result<(), capnp::Error>>,
}

impl LoopbackKaishd {
    /// Enroll a `KeyRole::Kaishd` key in `auth_path` and register a `Profile::Exec`
    /// loopback provider serving `root` over `SSH_KAISHD_SUBSYSTEM`.
    pub async fn start(
        addr: std::net::SocketAddr,
        auth_path: &Path,
        owner: PrincipalId,
        root: PathBuf,
        workspace: &str,
        generation: &str,
        label: &str,
    ) -> Self {
        let key = PrivateKey::random(&mut rand::rng(), Algorithm::Ed25519).unwrap();
        let fingerprint = key.public_key().fingerprint(HashAlg::Sha256).to_string();
        {
            let auth = AuthDb::open(auth_path).expect("open auth db");
            let fp = auth
                .add_key(owner, key.public_key(), Some(label))
                .expect("enroll kaishd key");
            auth.set_key_role(&fp, KeyRole::Kaishd)
                .expect("set KeyRole::Kaishd");
        }

        let mut ssh = SshClient::new(SshConfig {
            host: addr.ip().to_string(),
            port: addr.port(),
            username: "kaishd".into(),
            key_source: KeySource::InMemory(Arc::new(key)),
            host_key_policy: HostKeyPolicy::AcceptAny,
        });
        let channel = ssh
            .connect_subsystem(SSH_KAISHD_SUBSYSTEM)
            .await
            .expect("connect kaijutsu-kaishd subsystem");
        let (reader, writer) = channel.into_stream().compat().split();
        let network = twoparty::VatNetwork::new(
            reader,
            writer,
            rpc_twoparty_capnp::Side::Client,
            kaishd_reader_options(),
        );
        let mut rpc_system = RpcSystem::new(Box::new(network), None);
        let host: kaishd_host::Client = rpc_system.bootstrap(rpc_twoparty_capnp::Side::Server);
        let disconnector = rpc_system.get_disconnector();
        let rpc_task = tokio::task::spawn_local(rpc_system);

        let canonical_root = root.canonicalize().unwrap_or_else(|_| root.clone());
        let provider: kaishd_provider::Client = capnp_rpc::new_client(LoopbackProvider {
            root: canonical_root.clone(),
            workspace: workspace.to_string(),
            generation: generation.to_string(),
        });
        let hello = Hello {
            protocol_version: PROTOCOL_VERSION,
            provider: fingerprint.clone(),
            workspace: workspace.to_string(),
            workspace_root: canonical_root.display().to_string(),
            generation: generation.to_string(),
            boot_id: *uuid::Uuid::new_v4().as_bytes(),
            conn_seq: 1,
            profile: Profile::Exec,
            max_concurrent_ops: 4,
            confinement_backend: "loopback_test".into(),
            label: Some(label.to_string()),
        };
        let mut reg = host.register_request();
        write_hello(reg.get().init_hello(), &hello);
        reg.get().set_provider(provider);
        reg.send().promise.await.expect("register loopback kaishd");

        Self {
            fingerprint,
            workspace: workspace.to_string(),
            generation: generation.to_string(),
            label: label.to_string(),
            root: canonical_root,
            disconnector,
            rpc_task,
        }
    }

    pub fn binding(&self) -> kaijutsu_kernel::execution::Binding {
        kaijutsu_kernel::execution::Binding {
            provider: self.fingerprint.clone(),
            workspace: self.workspace.clone(),
            generation: self.generation.clone(),
            fingerprint: self.fingerprint.clone(),
        }
    }

    pub async fn disconnect(self) {
        let _ = self.disconnector.await;
        self.rpc_task.abort();
        let _ = self.rpc_task.await;
    }
}

struct LoopbackProvider {
    root: PathBuf,
    workspace: String,
    generation: String,
}

impl LoopbackProvider {
    fn check_binding(&self, workspace: &str, generation: &str) -> Result<(), String> {
        if workspace != self.workspace || generation != self.generation {
            return Err("workspace or generation mismatch".into());
        }
        Ok(())
    }

    fn resolve_under_root(&self, rel_cwd: &str, raw: &str) -> Result<(PathBuf, String), String> {
        let cwd_norm = normalize_rel_cwd(rel_cwd)?;
        let base = if cwd_norm.is_empty() {
            self.root.clone()
        } else {
            self.root.join(&cwd_norm)
        };
        let candidate = if Path::new(raw).is_absolute() {
            PathBuf::from(raw)
        } else {
            base.join(raw)
        };
        // Reject `..` traversal outside `self.root` lexically so files that
        // don't exist yet can still be written.
        let mut parts: Vec<String> = Vec::new();
        for comp in candidate.components() {
            match comp {
                std::path::Component::RootDir => parts.clear(),
                std::path::Component::CurDir => {}
                std::path::Component::ParentDir => {
                    parts.pop();
                }
                std::path::Component::Normal(s) => {
                    parts.push(s.to_str().ok_or("non-UTF-8 path")?.to_string());
                }
                std::path::Component::Prefix(_) => return Err("unsupported prefix".into()),
            }
        }
        let root_parts: Vec<String> = self
            .root
            .components()
            .filter_map(|c| match c {
                std::path::Component::Normal(s) => s.to_str().map(str::to_string),
                _ => None,
            })
            .collect();
        if parts.len() < root_parts.len() || parts[..root_parts.len()] != root_parts[..] {
            return Err(format!("path escapes workspace root '{}'", self.root.display()));
        }
        let rel = parts[root_parts.len()..].join("/");
        let abs = if rel.is_empty() {
            self.root.clone()
        } else {
            self.root.join(&rel)
        };
        Ok((abs, rel))
    }
}

#[allow(refining_impl_trait)]
impl kaishd_provider::Server for LoopbackProvider {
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
        let req = params.get().unwrap().get_req().unwrap();
        let workspace = req.get_workspace().unwrap().to_str().unwrap().to_string();
        let generation = req.get_generation().unwrap().to_str().unwrap().to_string();
        let cwd_rel = req.get_cwd().unwrap().to_str().unwrap().to_string();
        let program = req.get_program().unwrap().to_str().unwrap().to_string();
        let stdin = match req.get_stdin().which().unwrap() {
            kaishd_capnp::run_kaish_request::stdin::None(()) => None,
            kaishd_capnp::run_kaish_request::stdin::Bytes(b) => {
                Some(String::from_utf8_lossy(b.unwrap()).into_owned())
            }
        };
        let env_pairs: Vec<(String, String)> = req
            .get_env()
            .unwrap()
            .iter()
            .map(|e| {
                (
                    e.get_name().unwrap().to_str().unwrap().to_string(),
                    e.get_value().unwrap().to_str().unwrap().to_string(),
                )
            })
            .collect();

        if let Err(msg) = self.check_binding(&workspace, &generation) {
            let mut rej = results.get().init_res().init_rejected();
            rej.set_reason(kaishd_capnp::RejectReason::WorkspaceMismatch);
            rej.set_message(&msg);
            return Promise::ok(());
        }
        let cwd_abs = match self.resolve_under_root(&cwd_rel, ".") {
            Ok((abs, _)) => abs,
            Err(msg) => {
                let mut rej = results.get().init_res().init_rejected();
                rej.set_reason(kaishd_capnp::RejectReason::InvalidCwd);
                rej.set_message(&msg);
                return Promise::ok(());
            }
        };
        let root = self.root.clone();
        let host_path = std::env::var("PATH").unwrap_or_else(|_| "/usr/bin:/bin".into());

        Promise::from_future(async move {
            let started = Instant::now();
            let mut cfg = KernelConfig::named("loopback-kaishd")
                .with_cwd(cwd_abs.clone())
                .with_allow_in_place_exec(false)
                .with_allow_unwrapped_commands(true)
                .with_kill_children_on_parent_death(true);
            cfg.request_timeout = Some(Duration::from_secs(30));
            cfg.initial_vars.insert(
                "PATH".into(),
                kaish_kernel::ast::Value::String(host_path),
            );
            cfg.initial_vars.insert(
                "HOME".into(),
                kaish_kernel::ast::Value::String(root.display().to_string()),
            );
            for (k, v) in env_pairs {
                cfg.initial_vars
                    .insert(k, kaish_kernel::ast::Value::String(v));
            }
            let kernel = match KaishKernel::new(cfg) {
                Ok(k) => k,
                Err(e) => {
                    let mut rej = results.get().init_res().init_rejected();
                    rej.set_reason(kaishd_capnp::RejectReason::PolicyDenied);
                    rej.set_message(format!("init loopback kaish kernel: {e}"));
                    return Ok(());
                }
            };
            let opts = if let Some(input) = stdin {
                ExecuteOptions::default().with_stdin(input)
            } else {
                ExecuteOptions::default()
            };
            match kernel.execute_with_options(&program, opts).await {
                Ok(res) => {
                    let out_cwd = kernel
                        .cwd()
                        .await
                        .strip_prefix(&root)
                        .ok()
                        .map(|rel| rel.to_string_lossy().into_owned())
                        .unwrap_or(cwd_rel);
                    let mut o = results.get().init_res().init_completed();
                    o.set_exit_code(res.code as i32);
                    o.set_termination(kaishd_capnp::Termination::Normal);
                    o.set_stdout(res.text_out().as_bytes());
                    o.set_stderr(res.err.as_bytes());
                    o.set_data_json("");
                    o.set_content_type("text/plain");
                    o.set_cwd(&out_cwd);
                    o.set_truncated(false);
                    o.set_duration_us(started.elapsed().as_micros() as u64);
                    o.set_source_head("");
                }
                Err(e) => {
                    let mut rej = results.get().init_res().init_rejected();
                    rej.set_reason(kaishd_capnp::RejectReason::InvalidProgram);
                    rej.set_message(e.to_string());
                }
            }
            let _ = Termination::Normal;
            Ok(())
        })
    }

    fn query_status(
        self: Rc<Self>,
        _params: kaishd_provider::QueryStatusParams,
        mut results: kaishd_provider::QueryStatusResults,
    ) -> Promise<(), capnp::Error> {
        let _ = results.get().init_statuses(0);
        Promise::ok(())
    }

    fn cancel(
        self: Rc<Self>,
        _params: kaishd_provider::CancelParams,
        mut results: kaishd_provider::CancelResults,
    ) -> Promise<(), capnp::Error> {
        results.get().set_cancelled(false);
        Promise::ok(())
    }

    fn await_op(
        self: Rc<Self>,
        params: kaishd_provider::AwaitOpParams,
        mut results: kaishd_provider::AwaitOpResults,
    ) -> Promise<(), capnp::Error> {
        let op_id = params.get().unwrap().get_op_id().unwrap().to_str().unwrap();
        let mut st = results.get().init_status();
        st.set_op_id(op_id);
        st.get_state().set_unknown(());
        Promise::ok(())
    }

    fn file_read(
        self: Rc<Self>,
        params: kaishd_provider::FileReadParams,
        mut results: kaishd_provider::FileReadResults,
    ) -> Promise<(), capnp::Error> {
        let req = params.get().unwrap().get_req().unwrap();
        let cwd = req.get_cwd().unwrap().to_str().unwrap();
        let path = req.get_path().unwrap().to_str().unwrap();
        match self.resolve_under_root(cwd, path) {
            Ok((abs, rel)) => match std::fs::read_to_string(&abs) {
                Ok(text) => {
                    let lines: Vec<&str> = text.lines().collect();
                    let mut ok = results.get().init_res().init_ok();
                    ok.set_content(&text);
                    ok.set_total_lines(lines.len() as u32);
                    ok.set_shown_from(if lines.is_empty() { 0 } else { 1 });
                    ok.set_shown_to(lines.len() as u32);
                    ok.set_truncated(false);
                    ok.set_path(&rel);
                }
                Err(e) => {
                    let mut rej = results.get().init_res().init_rejected();
                    rej.set_reason(kaishd_capnp::RejectReason::PolicyDenied);
                    rej.set_message(e.to_string());
                }
            },
            Err(msg) => {
                let mut rej = results.get().init_res().init_rejected();
                rej.set_reason(kaishd_capnp::RejectReason::PolicyDenied);
                rej.set_message(&msg);
            }
        }
        Promise::ok(())
    }

    fn file_edit(
        self: Rc<Self>,
        _params: kaishd_provider::FileEditParams,
        mut results: kaishd_provider::FileEditResults,
    ) -> Promise<(), capnp::Error> {
        let mut r = results.get().init_res().init_rejected();
        r.set_reason(kaishd_capnp::RejectReason::PolicyDenied);
        r.set_message("loopback file_edit unconfigured");
        let _ = RejectReason::PolicyDenied;
        Promise::ok(())
    }

    fn file_write(
        self: Rc<Self>,
        params: kaishd_provider::FileWriteParams,
        mut results: kaishd_provider::FileWriteResults,
    ) -> Promise<(), capnp::Error> {
        let req = params.get().unwrap().get_req().unwrap();
        let cwd = req.get_cwd().unwrap().to_str().unwrap();
        let path = req.get_path().unwrap().to_str().unwrap();
        let content = req.get_content().unwrap();
        match self.resolve_under_root(cwd, path) {
            Ok((abs, rel)) => {
                if let Some(parent) = abs.parent() {
                    let _ = std::fs::create_dir_all(parent);
                }
                match std::fs::write(&abs, content) {
                    Ok(()) => {
                        let mut ok = results.get().init_res().init_ok();
                        ok.set_bytes_written(content.len() as u64);
                        ok.set_path(&rel);
                    }
                    Err(e) => {
                        let mut rej = results.get().init_res().init_rejected();
                        rej.set_reason(kaishd_capnp::RejectReason::PolicyDenied);
                        rej.set_message(e.to_string());
                    }
                }
            }
            Err(msg) => {
                let mut rej = results.get().init_res().init_rejected();
                rej.set_reason(kaishd_capnp::RejectReason::PolicyDenied);
                rej.set_message(&msg);
            }
        }
        Promise::ok(())
    }

    fn read_artifact(
        self: Rc<Self>,
        params: kaishd_provider::ReadArtifactParams,
        mut results: kaishd_provider::ReadArtifactResults,
    ) -> Promise<(), capnp::Error> {
        let req = params.get().unwrap().get_req().unwrap();
        let cwd = req.get_cwd().unwrap().to_str().unwrap();
        let path = req.get_path().unwrap().to_str().unwrap();
        let offset = req.get_offset() as usize;
        let max_bytes = req.get_max_bytes() as usize;
        match self.resolve_under_root(cwd, path) {
            Ok((abs, rel)) => match std::fs::read(&abs) {
                Ok(bytes) => {
                    let end = offset.saturating_add(max_bytes).min(bytes.len());
                    let mut ok = results.get().init_res().init_ok();
                    ok.set_data(&bytes[offset.min(bytes.len())..end]);
                    ok.set_total_bytes(bytes.len() as u64);
                    ok.set_eof(end >= bytes.len());
                    ok.set_path(&rel);
                }
                Err(e) => {
                    let mut rej = results.get().init_res().init_rejected();
                    rej.set_reason(kaishd_capnp::RejectReason::PolicyDenied);
                    rej.set_message(e.to_string());
                }
            },
            Err(msg) => {
                let mut rej = results.get().init_res().init_rejected();
                rej.set_reason(kaishd_capnp::RejectReason::PolicyDenied);
                rej.set_message(&msg);
            }
        }
        Promise::ok(())
    }
}

fn write_hello(mut builder: kaishd_capnp::hello::Builder<'_>, h: &Hello) {
    builder.set_protocol_version(h.protocol_version);
    builder.set_provider(&h.provider);
    builder.set_workspace(&h.workspace);
    builder.set_workspace_root(&h.workspace_root);
    builder.set_generation(&h.generation);
    builder.set_boot_id(&h.boot_id);
    builder.set_conn_seq(h.conn_seq);
    builder.set_profile(match h.profile {
        Profile::ReadOnly => kaishd_capnp::Profile::ReadOnly,
        Profile::Exec => kaishd_capnp::Profile::Exec,
    });
    builder.set_max_concurrent_ops(h.max_concurrent_ops);
    builder.set_confinement_backend(&h.confinement_backend);
    builder.set_label(h.label.as_deref().unwrap_or(""));
}
