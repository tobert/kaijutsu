//! `kj artifact` — revision-scoped artifacts over CAS.
//!
//! Artifacts store immutable numbered revisions (`artifact:<id>@<n>`) backed by
//! CAS digests and cataloged in `KernelDb`. Every artifact is private by default
//! to its owning context/creator and verified `OwnerUserKey` audit; shares grant
//! explicit `this_revision` or forward-only `follow` access across scope presets
//! (`context`, `supervisor_tree`, `track`, `collection`, `house`).

use clap::{Parser, Subcommand, ValueEnum};
use kaijutsu_cas::ContentStore;
use kaijutsu_types::ContentType;

use super::cas::{is_supported_image_mime, mime_from_extension, validate_image_bytes, validate_midi_smf_bytes};
use super::effect::{Classify, Effect};
use super::{KjCaller, KjDispatcher, KjResult};
use crate::kernel_db::{
    ArtifactOperation, ArtifactPinKind, ArtifactReader, ArtifactRef, ArtifactSourceKind, CasRead,
    CasReadRoute, GrantMode, GrantScope, NewArtifactOrigin, PutArtifactParams,
    RestoreArtifactParams, RetentionClass, UpdateArtifactParams, validate_artifact_subject,
};

#[derive(Debug, Clone, Copy, ValueEnum)]
enum CliRetention {
    #[value(name = "ephemeral_spill", alias = "ephemeral-spill")]
    EphemeralSpill,
    #[value(name = "session_work", alias = "session-work")]
    SessionWork,
    #[value(name = "pinned_evidence", alias = "pinned-evidence")]
    PinnedEvidence,
    #[value(name = "library")]
    Library,
}

impl From<CliRetention> for RetentionClass {
    fn from(v: CliRetention) -> Self {
        match v {
            CliRetention::EphemeralSpill => RetentionClass::EphemeralSpill,
            CliRetention::SessionWork => RetentionClass::SessionWork,
            CliRetention::PinnedEvidence => RetentionClass::PinnedEvidence,
            CliRetention::Library => RetentionClass::Library,
        }
    }
}

#[derive(Debug, Clone, Copy, ValueEnum)]
enum CliShareMode {
    #[value(name = "this_revision", alias = "this-revision")]
    ThisRevision,
    #[value(name = "follow")]
    Follow,
}

impl From<CliShareMode> for GrantMode {
    fn from(v: CliShareMode) -> Self {
        match v {
            CliShareMode::ThisRevision => GrantMode::ThisRevision,
            CliShareMode::Follow => GrantMode::Follow,
        }
    }
}

#[derive(Debug, Clone, Copy, ValueEnum)]
enum CliGrantScope {
    #[value(name = "context")]
    Context,
    #[value(name = "supervisor_tree", alias = "supervisor-tree")]
    SupervisorTree,
    #[value(name = "track")]
    Track,
    #[value(name = "collection")]
    Collection,
    #[value(name = "house")]
    House,
}

impl From<CliGrantScope> for GrantScope {
    fn from(v: CliGrantScope) -> Self {
        match v {
            CliGrantScope::Context => GrantScope::Context,
            CliGrantScope::SupervisorTree => GrantScope::SupervisorTree,
            CliGrantScope::Track => GrantScope::Track,
            CliGrantScope::Collection => GrantScope::Collection,
            CliGrantScope::House => GrantScope::House,
        }
    }
}

#[derive(Parser, Debug)]
#[command(
    name = "artifact",
    about = "Store, revise, share, and retain revision-scoped artifacts",
    long_about = "Store, revise, share, and retain revision-scoped artifacts.\n\n\
        Address an artifact as 'artifact:<id>' (current revision only when you hold current access; \
        never falls back to an older revision) or 'artifact:<id>@<n>' (immutable revision). \
        Artifacts are private by default to their owning context and verified owner audit. \
        Shares grant either 'this_revision' or forward-only 'follow' access across \
        'context', 'supervisor_tree', 'track', 'collection', or 'house' scopes.",
    disable_help_subcommand = true,
    no_binary_name = true
)]
pub(crate) struct ArtifactArgs {
    #[command(subcommand)]
    command: ArtifactCommand,
}

#[derive(Subcommand, Debug)]
enum ArtifactCommand {
    /// Create a new private artifact at revision 1 from a file or inline text.
    Put {
        /// Host file path to ingest (omit when passing --text).
        path: Option<String>,
        /// Inline UTF-8 content instead of reading a file.
        #[arg(long)]
        text: Option<String>,
        /// Short subject (at most 60 chars, distinct from filename).
        #[arg(long)]
        subject: Option<String>,
        /// Optional display filename.
        #[arg(long)]
        filename: Option<String>,
        /// Explicit MIME type (inferred from extension or text/plain when omitted).
        #[arg(long)]
        mime: Option<String>,
        /// Optional abstract or change note for revision 1.
        #[arg(long)]
        note: Option<String>,
        /// Retention class governing garbage collection lifetime.
        #[arg(long, value_enum, default_value_t = CliRetention::SessionWork)]
        retention: CliRetention,
        /// Optional caller-supplied idempotency key for safe retries.
        #[arg(long)]
        request_key: Option<String>,
    },
    /// Read an artifact revision; write to --out or print text/size.
    Get {
        /// Artifact reference ('artifact:<id>' or 'artifact:<id>@<n>').
        artifact: String,
        /// Write bytes to this host path instead of printing content or size.
        #[arg(long)]
        out: Option<String>,
    },
    /// Show metadata, origin, active grants, and pins for an artifact revision.
    Info {
        /// Artifact reference ('artifact:<id>' or 'artifact:<id>@<n>').
        artifact: String,
    },
    /// List artifacts readable in your scope.
    #[command(alias = "ls")]
    List,
    /// Append a new revision; requires --base-rev matching the current revision.
    Update {
        /// Artifact reference ('artifact:<id>').
        artifact: String,
        /// Expected current revision number (fails on conflict).
        #[arg(long)]
        base_rev: i64,
        /// Host file path to ingest (omit when passing --text).
        path: Option<String>,
        /// Inline UTF-8 content instead of reading a file.
        #[arg(long)]
        text: Option<String>,
        /// Explicit MIME type (inferred from extension or text/plain when omitted).
        #[arg(long)]
        mime: Option<String>,
        /// Optional change note for the new revision.
        #[arg(long)]
        note: Option<String>,
        /// Optional caller-supplied idempotency key for safe retries.
        #[arg(long)]
        request_key: Option<String>,
    },
    /// List revisions of an artifact that you are authorized to view.
    History {
        /// Artifact reference ('artifact:<id>').
        artifact: String,
    },
    /// Restore an older revision ('artifact:<id>@<n>') by appending a new revision reusing its bytes.
    Restore {
        /// Pinned artifact revision to restore ('artifact:<id>@<n>').
        artifact: String,
        /// Optional change note for the restored revision.
        #[arg(long)]
        note: Option<String>,
        /// Optional caller-supplied idempotency key for safe retries.
        #[arg(long)]
        request_key: Option<String>,
    },
    /// Share an artifact revision or follow stream with a scope preset.
    Share {
        /// Artifact reference ('artifact:<id>' or 'artifact:<id>@<n>').
        artifact: String,
        /// Scope preset granting read access.
        #[arg(long, value_enum)]
        scope: CliGrantScope,
        /// Target for the scope (context ref, track id, or collection name; omitted for house).
        #[arg(long)]
        target: Option<String>,
        /// 'this_revision' (exact revision only) or 'follow' (forward-only from this revision).
        #[arg(long, value_enum, default_value_t = CliShareMode::ThisRevision)]
        mode: CliShareMode,
    },
    /// Revoke active share grant(s) on an artifact.
    Revoke {
        /// Artifact reference ('artifact:<id>').
        artifact: String,
        /// Revoke one specific grant by numeric id.
        #[arg(long)]
        grant_id: Option<i64>,
        /// Revoke active grants matching this scope preset.
        #[arg(long, value_enum)]
        scope: Option<CliGrantScope>,
        /// Narrow --scope revocation to one scope target.
        #[arg(long)]
        target: Option<String>,
        /// Revoke all active grants on this artifact.
        #[arg(long)]
        all: bool,
    },
    /// Pin an artifact or revision so `kj cas rm` and `kj cas gc` retain its bytes.
    Keep {
        /// Artifact reference ('artifact:<id>' or 'artifact:<id>@<n>').
        artifact: String,
        /// Optional human-readable reason for retaining these bytes.
        #[arg(long)]
        reason: Option<String>,
        /// Optional expiry timestamp in Unix milliseconds.
        #[arg(long)]
        expires_at: Option<i64>,
    },
    /// Release active `keep` pin(s) on an artifact or revision.
    Release {
        /// Artifact reference ('artifact:<id>' or 'artifact:<id>@<n>').
        artifact: String,
        /// Release one specific `keep` pin by numeric id.
        #[arg(long)]
        pin_id: Option<i64>,
    },
}

impl Classify for ArtifactArgs {
    fn effect(&self) -> Effect {
        self.command.effect()
    }
}

impl Classify for ArtifactCommand {
    fn effect(&self) -> Effect {
        match self {
            Self::Info { .. } | Self::List | Self::History { .. } => Effect::Read,
            Self::Get { out: None, .. } => Effect::Read,
            Self::Get { out: Some(_), .. } => Effect::Write,
            Self::Put { .. }
            | Self::Update { .. }
            | Self::Restore { .. }
            | Self::Share { .. }
            | Self::Revoke { .. }
            | Self::Keep { .. }
            | Self::Release { .. } => Effect::Write,
        }
    }
}

fn is_printable_text_mime(mime: &str) -> bool {
    mime.starts_with("text/")
        || matches!(
            mime,
            "application/json" | "application/toml" | "application/xml" | "image/svg+xml"
        )
}

impl KjDispatcher {
    pub(super) fn artifact_reader(&self, caller: &KjCaller) -> ArtifactReader {
        let owner_user_key = self.kernel().session_may_audit_as_owner(caller.inv.session_id);
        ArtifactReader {
            requester: caller.inv.principal_id,
            performer: caller.inv.actor_id,
            context: caller.inv.context_id,
            owner_user_key,
        }
    }

    fn artifact_origin(
        &self,
        caller: &KjCaller,
        source_kind: ArtifactSourceKind,
        source_path: Option<String>,
    ) -> NewArtifactOrigin {
        NewArtifactOrigin {
            actor_id: caller.inv.actor_id,
            requester_id: caller.inv.principal_id,
            context_id: caller.inv.context_id,
            block_key: None,
            turn_id: caller.inv.turn.map(|t| t.to_string()),
            tool_call_key: caller.inv.request_origin_tool_call().map(|b| b.to_key()),
            source_kind,
            source_path,
        }
    }

    pub(crate) async fn dispatch_artifact(&self, argv: &[String], caller: &KjCaller) -> KjResult {
        let parsed = match super::parse_or_help::<ArtifactArgs>("artifact", argv) {
            Ok(p) => p,
            Err(answer) => return answer,
        };

        // Host path checks mirror `kj cas put` / `kj cas get --out`.
        match &parsed.command {
            ArtifactCommand::Put { path: Some(p), .. }
            | ArtifactCommand::Update { path: Some(p), .. } => {
                if let Err(e) = self.refuse_host_read(p).await {
                    return KjResult::Err(format!("kj artifact: {e}"));
                }
            }
            ArtifactCommand::Get { out: Some(out), .. } => {
                if let Err(e) = self.refuse_host_write(caller, out).await {
                    return KjResult::Err(format!("kj artifact get --out: {e}"));
                }
            }
            _ => {}
        }

        match parsed.command {
            ArtifactCommand::Put {
                path,
                text,
                subject,
                filename,
                mime,
                note,
                retention,
                request_key,
            } => self.artifact_put(
                caller,
                path.as_deref(),
                text.as_deref(),
                subject.as_deref(),
                filename.as_deref(),
                mime.as_deref(),
                note.as_deref(),
                retention.into(),
                request_key.as_deref(),
            ),
            ArtifactCommand::Get { artifact, out } => {
                self.artifact_get(caller, &artifact, out.as_deref())
            }
            ArtifactCommand::Info { artifact } => self.artifact_info(caller, &artifact),
            ArtifactCommand::List => self.artifact_list(caller),
            ArtifactCommand::Update {
                artifact,
                base_rev,
                path,
                text,
                mime,
                note,
                request_key,
            } => self.artifact_update(
                caller,
                &artifact,
                base_rev,
                path.as_deref(),
                text.as_deref(),
                mime.as_deref(),
                note.as_deref(),
                request_key.as_deref(),
            ),
            ArtifactCommand::History { artifact } => self.artifact_history(caller, &artifact),
            ArtifactCommand::Restore {
                artifact,
                note,
                request_key,
            } => self.artifact_restore(caller, &artifact, note.as_deref(), request_key.as_deref()),
            ArtifactCommand::Share {
                artifact,
                scope,
                target,
                mode,
            } => self.artifact_share(caller, &artifact, scope.into(), target.as_deref(), mode.into()),
            ArtifactCommand::Revoke {
                artifact,
                grant_id,
                scope,
                target,
                all,
            } => self.artifact_revoke(
                caller,
                &artifact,
                grant_id,
                scope.map(Into::into),
                target.as_deref(),
                all,
            ),
            ArtifactCommand::Keep {
                artifact,
                reason,
                expires_at,
            } => self.artifact_keep(caller, &artifact, reason.as_deref(), expires_at),
            ArtifactCommand::Release { artifact, pin_id } => {
                self.artifact_release(caller, &artifact, pin_id)
            }
        }
    }

    /// Read and validate raw bytes + MIME from either a host path or inline text
    /// **without** storing to CAS yet, so metadata/conflict validation runs
    /// before any CAS object is written (preventing failed publications from
    /// leaving legacy-readable blobs in CAS).
    fn read_artifact_input(
        &self,
        verb: &str,
        path: Option<&str>,
        text: Option<&str>,
        explicit_mime: Option<&str>,
    ) -> Result<(Vec<u8>, String, Option<String>), String> {
        match (path, text) {
            (Some(_), Some(_)) => Err(format!(
                "kj artifact {verb}: supply either a file path or --text, not both"
            )),
            (None, None) => Err(format!(
                "kj artifact {verb}: supply a file path or --text '<content>'"
            )),
            (None, Some(body)) => {
                let mime = explicit_mime.unwrap_or("text/plain");
                if mime.trim().is_empty() {
                    return Err(format!("kj artifact {verb}: mime type must not be empty"));
                }
                Ok((body.as_bytes().to_vec(), mime.to_string(), None))
            }
            (Some(path_str), None) => {
                let bytes = std::fs::read(path_str)
                    .map_err(|e| format!("kj artifact {verb}: {path_str}: {e}"))?;
                let mime = explicit_mime.unwrap_or_else(|| mime_from_extension(path_str));
                if mime.trim().is_empty() {
                    return Err(format!("kj artifact {verb}: mime type must not be empty"));
                }
                if is_supported_image_mime(mime) || mime == "image/svg+xml" {
                    validate_image_bytes(mime, &bytes)
                        .map_err(|e| format!("kj artifact {verb}: {path_str}: {e}"))?;
                }
                if mime == "audio/midi" {
                    validate_midi_smf_bytes(mime, &bytes)
                        .map_err(|e| format!("kj artifact {verb}: {path_str}: {e}"))?;
                }
                Ok((bytes, mime.to_string(), Some(path_str.to_string())))
            }
        }
    }

    /// Clean up a freshly created CAS blob when its DB commit failed so failed
    /// private publications never leave uncataloged legacy-readable bytes in CAS.
    fn rollback_newly_stored_cas(&self, hash: &kaijutsu_cas::ContentHash, created_new: bool) {
        if !created_new {
            return;
        }
        let db = self.kernel_db().lock();
        let now_ms = kaijutsu_types::now_millis() as i64;
        let referenced = db
            .collect_db_live_cas_hashes(0, now_ms)
            .map(|roots| roots.contains(hash.as_str()))
            .unwrap_or(true);
        if !referenced {
            let _ = self.kernel().cas().remove(hash);
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn artifact_put(
        &self,
        caller: &KjCaller,
        path: Option<&str>,
        text: Option<&str>,
        subject: Option<&str>,
        filename: Option<&str>,
        mime: Option<&str>,
        note: Option<&str>,
        retention: RetentionClass,
        request_key: Option<&str>,
    ) -> KjResult {
        let derived_filename = filename.map(str::to_string).or_else(|| {
            path.and_then(|p| {
                std::path::Path::new(p)
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
            })
        });
        let derived_subject = match subject {
            Some(s) => s.to_string(),
            None => derived_filename
                .clone()
                .unwrap_or_else(|| "untitled artifact".to_string()),
        };
        // Validate metadata BEFORE writing bytes to CAS.
        let validated_subject = match validate_artifact_subject(&derived_subject) {
            Ok(s) => s,
            Err(e) => return KjResult::Err(format!("kj artifact put: {e}")),
        };
        let (bytes, mime_type, source_path) =
            match self.read_artifact_input("put", path, text, mime) {
                Ok(v) => v,
                Err(e) => return KjResult::Err(e),
            };
        let size_bytes = bytes.len() as i64;
        let (hash, created_new) = match self.kernel().cas().store_tracking_new(&bytes, &mime_type) {
            Ok(pair) => pair,
            Err(e) => return KjResult::Err(format!("kj artifact put: CAS store failed: {e}")),
        };

        let origin = self.artifact_origin(caller, ArtifactSourceKind::Put, source_path);
        let res = self.kernel_db().lock().create_artifact(PutArtifactParams {
            artifact_id: None,
            subject: validated_subject,
            filename: derived_filename,
            retention_class: retention,
            content_hash: hash.to_string(),
            mime_type,
            size_bytes,
            note: note.map(str::to_string),
            request_key: request_key.map(str::to_string),
            origin,
        });
        match res {
            Ok((art, rev)) => {
                let ref_str = format!("artifact:{}@{}", art.artifact_id, rev.rev);
                let data = serde_json::json!({
                    "artifact_id": art.artifact_id,
                    "ref": ref_str,
                    "rev": rev.rev,
                    "hash": rev.content_hash,
                    "mime_type": rev.mime_type,
                    "size_bytes": rev.size_bytes,
                    "subject": art.subject,
                    "retention_class": art.retention_class.as_str(),
                });
                KjResult::ok_with_data(ref_str, data)
            }
            Err(e) => {
                self.rollback_newly_stored_cas(&hash, created_new);
                KjResult::Err(format!("kj artifact put: {e}"))
            }
        }
    }

    fn artifact_get(&self, caller: &KjCaller, raw_ref: &str, out: Option<&str>) -> KjResult {
        let reader = self.artifact_reader(caller);
        let (art, rev) = {
            let db = self.kernel_db().lock();
            match db.resolve_and_authorize_artifact(raw_ref, &reader, ArtifactOperation::Read) {
                Ok((art, rev)) => {
                    let read = CasRead {
                        requester: reader.requester,
                        performer: reader.performer,
                        context: reader.context,
                        hash: Some(&rev.content_hash),
                        route: CasReadRoute::KjArtifactGet,
                        owner_user_key: reader.owner_user_key,
                    };
                    if let Err(e) = db.record_cas_read(&read, true) {
                        return KjResult::Err(format!(
                            "kj artifact get: the read was not recorded, so nothing was read: {e}"
                        ));
                    }
                    (art, rev)
                }
                Err(e) => {
                    let read = CasRead {
                        requester: reader.requester,
                        performer: reader.performer,
                        context: reader.context,
                        hash: None,
                        route: CasReadRoute::KjArtifactGet,
                        owner_user_key: reader.owner_user_key,
                    };
                    let _ = db.record_cas_read(&read, false);
                    return KjResult::Err(format!("kj artifact get: {e}"));
                }
            }
        };

        let hash = match rev.content_hash.parse::<kaijutsu_cas::ContentHash>() {
            Ok(h) => h,
            Err(e) => return KjResult::Err(format!("kj artifact get: corrupt hash: {e}")),
        };
        let bytes = match self.kernel().cas().retrieve(&hash) {
            Ok(Some(b)) => b,
            Ok(None) => {
                return KjResult::Err(format!(
                    "kj artifact get: artifact:{}@{} bytes missing from CAS ({hash})",
                    art.artifact_id, rev.rev
                ));
            }
            Err(e) => return KjResult::Err(format!("kj artifact get: {e}")),
        };

        if let Some(out_path) = out {
            return match std::fs::write(out_path, &bytes) {
                Ok(()) => KjResult::ok_ephemeral(
                    format!(
                        "wrote {} bytes from artifact:{}@{} to {out_path}",
                        bytes.len(),
                        art.artifact_id,
                        rev.rev
                    ),
                    ContentType::Plain,
                ),
                Err(e) => KjResult::Err(format!("kj artifact get --out: {e}")),
            };
        }

        if is_printable_text_mime(&rev.mime_type)
            && let Ok(text) = String::from_utf8(bytes.clone())
        {
            return KjResult::ok_ephemeral(text, ContentType::Plain);
        }
        KjResult::ok_ephemeral(
            format!(
                "artifact:{}@{}  {} bytes  {}  {}",
                art.artifact_id, rev.rev, bytes.len(), rev.mime_type, rev.content_hash
            ),
            ContentType::Plain,
        )
    }

    fn artifact_info(&self, caller: &KjCaller, raw_ref: &str) -> KjResult {
        let reader = self.artifact_reader(caller);
        let db = self.kernel_db().lock();
        let (art, rev) = match db.resolve_and_authorize_artifact(raw_ref, &reader, ArtifactOperation::Info) {
            Ok(pair) => pair,
            Err(e) => {
                let read = CasRead {
                    requester: reader.requester,
                    performer: reader.performer,
                    context: reader.context,
                    hash: None,
                    route: CasReadRoute::KjArtifactInfo,
                    owner_user_key: reader.owner_user_key,
                };
                let _ = db.record_cas_read(&read, false);
                return KjResult::Err(format!("kj artifact info: {e}"));
            }
        };
        let read = CasRead {
            requester: reader.requester,
            performer: reader.performer,
            context: reader.context,
            hash: Some(&rev.content_hash),
            route: CasReadRoute::KjArtifactInfo,
            owner_user_key: reader.owner_user_key,
        };
        if let Err(e) = db.record_cas_read(&read, true) {
            return KjResult::Err(format!(
                "kj artifact info: the read was not recorded, so nothing was read: {e}"
            ));
        }

        let origin = match db.get_artifact_origin(&art.artifact_id, rev.rev) {
            Ok(o) => o,
            Err(e) => return KjResult::Err(format!("kj artifact info: {e}")),
        };
        let is_owner_or_audit = match db.is_verified_owner_audit(&reader) {
            Ok(true) => true,
            Ok(false) => match db.authorize_artifact_revision(
                &art.artifact_id,
                rev.rev,
                &reader,
                ArtifactOperation::Update,
            ) {
                Ok(v) => v,
                Err(e) => return KjResult::Err(format!("kj artifact info: {e}")),
            },
            Err(e) => return KjResult::Err(format!("kj artifact info: {e}")),
        };
        let can_see_current = if is_owner_or_audit || rev.rev == art.current_rev {
            true
        } else {
            match db.authorize_artifact_revision(
                &art.artifact_id,
                art.current_rev,
                &reader,
                ArtifactOperation::Info,
            ) {
                Ok(v) => v,
                Err(e) => return KjResult::Err(format!("kj artifact info: {e}")),
            }
        };
        let grants = if is_owner_or_audit {
            match db.list_artifact_grants(&art.artifact_id, false) {
                Ok(g) => g,
                Err(e) => return KjResult::Err(format!("kj artifact info: {e}")),
            }
        } else {
            Vec::new()
        };
        let all_pins = match db.list_artifact_pins(&art.artifact_id, false) {
            Ok(p) => p,
            Err(e) => return KjResult::Err(format!("kj artifact info: {e}")),
        };
        let pins: Vec<_> = if is_owner_or_audit {
            all_pins
        } else {
            all_pins
                .into_iter()
                .filter(|p| p.pinned_by == reader.performer)
                .collect()
        };

        let mut lines = vec![
            format!("ref:       artifact:{}@{}", art.artifact_id, rev.rev),
            format!("subject:   {}", art.subject),
        ];
        if can_see_current {
            lines.push(format!("current:   @{}", art.current_rev));
        }
        lines.extend([
            format!("hash:      {}", rev.content_hash),
            format!("mime:      {}", rev.mime_type),
            format!("size:      {} bytes", rev.size_bytes),
            format!("retention: {}", art.retention_class),
            format!("owner:     {}", db.name_for(art.owner_principal)),
        ]);
        if let Some(ref f) = art.filename {
            lines.push(format!("filename:  {f}"));
        }
        if let Some(ref n) = rev.note {
            lines.push(format!("note:      {n}"));
        }
        if let Some(r) = rev.restored_from_rev {
            lines.push(format!("restored:  @{r}"));
        }
        if let Some(ref orig) = origin {
            lines.push(format!(
                "origin:    {} by {}",
                orig.source_kind.as_str(),
                db.name_for(orig.actor_id)
            ));
        }
        if is_owner_or_audit {
            lines.push(format!("grants:    {}", grants.len()));
        }
        lines.push(format!("pins:      {}", pins.len()));

        let data = serde_json::json!({
            "artifact_id": art.artifact_id,
            "ref": format!("artifact:{}@{}", art.artifact_id, rev.rev),
            "rev": rev.rev,
            "current_rev": if can_see_current { serde_json::json!(art.current_rev) } else { serde_json::Value::Null },
            "subject": art.subject,
            "filename": art.filename,
            "hash": rev.content_hash,
            "mime_type": rev.mime_type,
            "size_bytes": rev.size_bytes,
            "note": rev.note,
            "restored_from_rev": rev.restored_from_rev,
            "retention_class": art.retention_class.as_str(),
            "grants": grants.iter().map(|g| serde_json::json!({
                "grant_id": g.grant_id,
                "mode": g.mode.as_str(),
                "granted_at_rev": g.granted_at_rev,
                "scope": g.scope_preset.as_str(),
                "target": g.scope_target,
            })).collect::<Vec<_>>(),
            "pins": pins.iter().map(|p| serde_json::json!({
                "pin_id": p.pin_id,
                "rev": p.rev,
                "kind": p.pin_kind.as_str(),
                "reason": p.reason,
                "expires_at": p.expires_at,
            })).collect::<Vec<_>>(),
        });
        KjResult::ok_ephemeral_with_data(lines.join("\n"), ContentType::Plain, data)
    }

    fn artifact_list(&self, caller: &KjCaller) -> KjResult {
        let reader = self.artifact_reader(caller);
        let db = self.kernel_db().lock();
        let read = CasRead {
            requester: reader.requester,
            performer: reader.performer,
            context: reader.context,
            hash: None,
            route: CasReadRoute::KjArtifactList,
            owner_user_key: reader.owner_user_key,
        };
        if let Err(stop) = db.cas_read_allowed(&read) {
            return KjResult::Err(format!("kj artifact list: {stop}"));
        }
        let items = match db.list_artifacts_for_reader(&reader) {
            Ok(v) => v,
            Err(e) => return KjResult::Err(format!("kj artifact list: {e}")),
        };
        let mut lines = Vec::with_capacity(items.len());
        let mut data = Vec::with_capacity(items.len());
        for (art, rev) in &items {
            let ref_str = format!("artifact:{}@{rev}", art.artifact_id);
            lines.push(format!(
                "{ref_str}  {}  {}",
                art.retention_class, art.subject
            ));
            data.push(serde_json::Value::String(ref_str));
        }
        let text = if lines.is_empty() {
            "(empty)".to_string()
        } else {
            lines.join("\n")
        };
        KjResult::ok_ephemeral_with_data(text, ContentType::Plain, serde_json::Value::Array(data))
    }

    #[allow(clippy::too_many_arguments)]
    fn artifact_update(
        &self,
        caller: &KjCaller,
        raw_ref: &str,
        base_rev: i64,
        path: Option<&str>,
        text: Option<&str>,
        mime: Option<&str>,
        note: Option<&str>,
        request_key: Option<&str>,
    ) -> KjResult {
        let reader = self.artifact_reader(caller);
        let artifact_id = {
            let db = self.kernel_db().lock();
            let (art, _) = match db.resolve_and_authorize_artifact(
                raw_ref,
                &reader,
                ArtifactOperation::Update,
            ) {
                Ok(pair) => pair,
                Err(e) => return KjResult::Err(format!("kj artifact update: {e}")),
            };
            // Pre-check base_rev conflict BEFORE writing bytes to CAS (unless
            // this is an idempotent retry carrying a request_key).
            if request_key.is_none() && art.current_rev != base_rev {
                return KjResult::Err(format!(
                    "kj artifact update: conflict updating artifact:{}: expected base revision @{base_rev}, but current revision is @{}",
                    art.artifact_id, art.current_rev
                ));
            }
            art.artifact_id
        };

        let (bytes, mime_type, source_path) =
            match self.read_artifact_input("update", path, text, mime) {
                Ok(v) => v,
                Err(e) => return KjResult::Err(e),
            };
        let size_bytes = bytes.len() as i64;
        let (hash, created_new) = match self.kernel().cas().store_tracking_new(&bytes, &mime_type) {
            Ok(pair) => pair,
            Err(e) => return KjResult::Err(format!("kj artifact update: CAS store failed: {e}")),
        };

        let origin = self.artifact_origin(caller, ArtifactSourceKind::Update, source_path);
        let res = self.kernel_db().lock().update_artifact(UpdateArtifactParams {
            artifact_id,
            base_rev,
            content_hash: hash.to_string(),
            mime_type,
            size_bytes,
            note: note.map(str::to_string),
            request_key: request_key.map(str::to_string),
            origin,
        });
        match res {
            Ok((art, rev)) => {
                let ref_str = format!("artifact:{}@{}", art.artifact_id, rev.rev);
                let data = serde_json::json!({
                    "artifact_id": art.artifact_id,
                    "ref": ref_str,
                    "rev": rev.rev,
                    "base_rev": rev.base_rev,
                    "hash": rev.content_hash,
                    "mime_type": rev.mime_type,
                    "size_bytes": rev.size_bytes,
                });
                KjResult::ok_with_data(ref_str, data)
            }
            Err(e) => {
                self.rollback_newly_stored_cas(&hash, created_new);
                KjResult::Err(format!("kj artifact update: {e}"))
            }
        }
    }

    fn artifact_history(&self, caller: &KjCaller, raw_ref: &str) -> KjResult {
        let reader = self.artifact_reader(caller);
        let db = self.kernel_db().lock();
        let (artifact_id, visible) = match db.resolve_artifact_history_for_reader(raw_ref, &reader) {
            Ok(pair) => pair,
            Err(e) => return KjResult::Err(format!("kj artifact history: {e}")),
        };

        let mut lines = Vec::with_capacity(visible.len());
        let mut data = Vec::with_capacity(visible.len());
        for rev in &visible {
            let restored = rev
                .restored_from_rev
                .map(|r| format!(" (restored @{r})"))
                .unwrap_or_default();
            let note = rev.note.as_deref().unwrap_or("");
            lines.push(format!(
                "@{}  {}  {:>8}  {}  {}{}",
                rev.rev, rev.content_hash, rev.size_bytes, rev.mime_type, note, restored
            ));
            data.push(serde_json::json!({
                "rev": rev.rev,
                "ref": format!("artifact:{artifact_id}@{}", rev.rev),
                "hash": rev.content_hash,
                "mime_type": rev.mime_type,
                "size_bytes": rev.size_bytes,
                "note": rev.note,
                "restored_from_rev": rev.restored_from_rev,
                "created_at": rev.created_at,
            }));
        }
        KjResult::ok_ephemeral_with_data(
            lines.join("\n"),
            ContentType::Plain,
            serde_json::Value::Array(data),
        )
    }

    fn artifact_restore(
        &self,
        caller: &KjCaller,
        raw_ref: &str,
        note: Option<&str>,
        request_key: Option<&str>,
    ) -> KjResult {
        let reader = self.artifact_reader(caller);
        let parsed = match ArtifactRef::parse(raw_ref) {
            Ok(p) => p,
            Err(e) => return KjResult::Err(format!("kj artifact restore: {e}")),
        };
        let Some(source_rev) = parsed.rev else {
            return KjResult::Err(
                "kj artifact restore: specify an immutable revision 'artifact:<id>@<n>'".into(),
            );
        };

        let db = self.kernel_db().lock();
        let (art, src_rev) =
            match db.resolve_and_authorize_artifact(raw_ref, &reader, ArtifactOperation::Update) {
                Ok(pair) => pair,
                Err(e) => return KjResult::Err(format!("kj artifact restore: {e}")),
            };
        let src_hash = match kaijutsu_cas::ContentHash::from_str_checked(&src_rev.content_hash) {
            Ok(h) => h,
            Err(e) => {
                return KjResult::Err(format!(
                    "kj artifact restore: corrupt CAS hash on source revision: {e}"
                ));
            }
        };
        if !self.kernel().cas().exists(&src_hash) {
            return KjResult::Err(format!(
                "kj artifact restore: bytes for artifact:{}@{source_rev} ({src_hash}) are missing from CAS",
                art.artifact_id
            ));
        }

        let origin = self.artifact_origin(caller, ArtifactSourceKind::Restore, None);
        match db.restore_artifact(RestoreArtifactParams {
            artifact_id: art.artifact_id,
            source_rev,
            note: note.map(str::to_string),
            request_key: request_key.map(str::to_string),
            origin,
        }) {
            Ok((art, rev)) => {
                let ref_str = format!("artifact:{}@{}", art.artifact_id, rev.rev);
                let data = serde_json::json!({
                    "artifact_id": art.artifact_id,
                    "ref": ref_str,
                    "rev": rev.rev,
                    "restored_from_rev": rev.restored_from_rev,
                    "hash": rev.content_hash,
                });
                KjResult::ok_with_data(ref_str, data)
            }
            Err(e) => KjResult::Err(format!("kj artifact restore: {e}")),
        }
    }

    fn resolve_grant_target(
        &self,
        caller: &KjCaller,
        scope: GrantScope,
        target: Option<&str>,
    ) -> Result<String, String> {
        match scope {
            GrantScope::House => Ok(String::new()),
            GrantScope::Context => {
                let raw = target.ok_or_else(|| {
                    "scope 'context' requires --target '<context-ref>'".to_string()
                })?;
                if raw.starts_with("principal:") {
                    return Ok(raw.to_string());
                }
                let db = self.kernel_db().lock();
                let ctx_id = super::refs::resolve_context_arg(Some(raw), caller, &db)
                    .map_err(|e| format!("cannot resolve context '{raw}': {e}"))?;
                Ok(ctx_id.to_hex())
            }
            GrantScope::SupervisorTree => {
                let raw = target.unwrap_or(".");
                let db = self.kernel_db().lock();
                let ctx_id = super::refs::resolve_context_arg(Some(raw), caller, &db)
                    .map_err(|e| format!("cannot resolve supervisor tree root '{raw}': {e}"))?;
                Ok(ctx_id.to_hex())
            }
            GrantScope::Track => {
                let raw = target
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| "scope 'track' requires --target '<track-id>'".to_string())?;
                Ok(raw.to_string())
            }
            GrantScope::Collection => {
                let raw = target
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| {
                        "scope 'collection' requires --target '<collection-name>'".to_string()
                    })?;
                Ok(raw.to_string())
            }
        }
    }

    fn artifact_share(
        &self,
        caller: &KjCaller,
        raw_ref: &str,
        scope: GrantScope,
        target: Option<&str>,
        mode: GrantMode,
    ) -> KjResult {
        let reader = self.artifact_reader(caller);
        let scope_target = match self.resolve_grant_target(caller, scope, target) {
            Ok(t) => t,
            Err(e) => return KjResult::Err(format!("kj artifact share: {e}")),
        };

        let db = self.kernel_db().lock();
        let (art, rev) =
            match db.resolve_and_authorize_artifact(raw_ref, &reader, ArtifactOperation::Share) {
                Ok(pair) => pair,
                Err(e) => return KjResult::Err(format!("kj artifact share: {e}")),
            };
        // Refuse sharing targeting an isolated context from outside unless
        // caller holds verified `OwnerUserKey`.
        if matches!(scope, GrantScope::Context | GrantScope::SupervisorTree)
            && let Ok(target_ctx) = kaijutsu_types::ContextId::parse(&scope_target)
        {
            let target_isolated = match db.isolated_context_owner(target_ctx) {
                Ok(o) => o.is_some(),
                Err(e) => return KjResult::Err(format!("kj artifact share: {e}")),
            };
            let verified_owner = match db.is_verified_owner_audit(&reader) {
                Ok(v) => v,
                Err(e) => return KjResult::Err(format!("kj artifact share: {e}")),
            };
            if target_isolated && !verified_owner {
                return KjResult::Err(
                    "kj artifact share: sharing into an isolated context requires verified OwnerUserKey".into(),
                );
            }
        }
        match db.create_artifact_grant(
            &art.artifact_id,
            mode,
            rev.rev,
            scope,
            &scope_target,
            caller.inv.actor_id,
        ) {
            Ok(grant) => {
                let msg = format!(
                    "shared artifact:{}@{} ({}, scope={}{})",
                    art.artifact_id,
                    grant.granted_at_rev,
                    grant.mode,
                    grant.scope_preset,
                    if grant.scope_target.is_empty() {
                        String::new()
                    } else {
                        format!(":{}", grant.scope_target)
                    }
                );
                let data = serde_json::json!({
                    "grant_id": grant.grant_id,
                    "artifact_id": grant.artifact_id,
                    "mode": grant.mode.as_str(),
                    "granted_at_rev": grant.granted_at_rev,
                    "scope": grant.scope_preset.as_str(),
                    "target": grant.scope_target,
                });
                KjResult::ok_with_data(msg, data)
            }
            Err(e) => KjResult::Err(format!("kj artifact share: {e}")),
        }
    }

    fn artifact_revoke(
        &self,
        caller: &KjCaller,
        raw_ref: &str,
        grant_id: Option<i64>,
        scope: Option<GrantScope>,
        target: Option<&str>,
        all: bool,
    ) -> KjResult {
        if grant_id.is_none() && scope.is_none() && !all {
            return KjResult::Err(
                "kj artifact revoke: specify --grant-id <id>, --scope <scope>, or --all".into(),
            );
        }
        let resolved_target = match (scope, target) {
            (Some(s), Some(t)) => match self.resolve_grant_target(caller, s, Some(t)) {
                Ok(v) => Some(v),
                Err(e) => return KjResult::Err(format!("kj artifact revoke: {e}")),
            },
            _ => None,
        };

        let reader = self.artifact_reader(caller);
        let db = self.kernel_db().lock();
        let (art, _) =
            match db.resolve_and_authorize_artifact(raw_ref, &reader, ArtifactOperation::Revoke) {
                Ok(pair) => pair,
                Err(e) => return KjResult::Err(format!("kj artifact revoke: {e}")),
            };
        match db.revoke_artifact_grants(
            &art.artifact_id,
            grant_id,
            scope,
            resolved_target.as_deref(),
            caller.inv.actor_id,
        ) {
            Ok(n) => KjResult::ok(format!(
                "revoked {n} grant(s) on artifact:{}",
                art.artifact_id
            )),
            Err(e) => KjResult::Err(format!("kj artifact revoke: {e}")),
        }
    }

    fn artifact_keep(
        &self,
        caller: &KjCaller,
        raw_ref: &str,
        reason: Option<&str>,
        expires_at: Option<i64>,
    ) -> KjResult {
        let reader = self.artifact_reader(caller);
        let parsed = match ArtifactRef::parse(raw_ref) {
            Ok(p) => p,
            Err(e) => return KjResult::Err(format!("kj artifact keep: {e}")),
        };
        let db = self.kernel_db().lock();
        let (art, rev) =
            match db.resolve_and_authorize_artifact(raw_ref, &reader, ArtifactOperation::Keep) {
                Ok(pair) => pair,
                Err(e) => return KjResult::Err(format!("kj artifact keep: {e}")),
            };
        // A non-owner grant recipient may only pin an explicit revision (`@<n>`),
        // never create a whole-artifact (`rev = NULL`) pin.
        let is_owner_or_audit = match db.is_verified_owner_audit(&reader) {
            Ok(true) => true,
            Ok(false) => match db.authorize_artifact_revision(
                &art.artifact_id,
                rev.rev,
                &reader,
                ArtifactOperation::Update,
            ) {
                Ok(v) => v,
                Err(e) => return KjResult::Err(format!("kj artifact keep: {e}")),
            },
            Err(e) => return KjResult::Err(format!("kj artifact keep: {e}")),
        };
        let pin_rev = match parsed.rev {
            Some(_) => Some(rev.rev),
            None if is_owner_or_audit => None,
            None => {
                return KjResult::Err(format!(
                    "kj artifact keep: only the artifact owner may pin all revisions; specify 'artifact:{}@{}'",
                    art.artifact_id, rev.rev
                ));
            }
        };
        match db.create_artifact_pin(
            &art.artifact_id,
            pin_rev,
            ArtifactPinKind::Keep,
            reason,
            None,
            caller.inv.actor_id,
            expires_at,
        ) {
            Ok(pin) => {
                let target = match pin.rev {
                    Some(n) => format!("artifact:{}@{n}", pin.artifact_id),
                    None => format!("artifact:{}", pin.artifact_id),
                };
                let data = serde_json::json!({
                    "pin_id": pin.pin_id,
                    "artifact_id": pin.artifact_id,
                    "rev": pin.rev,
                    "kind": pin.pin_kind.as_str(),
                    "reason": pin.reason,
                    "expires_at": pin.expires_at,
                });
                KjResult::ok_with_data(format!("pinned {target} (pin_id={})", pin.pin_id), data)
            }
            Err(e) => KjResult::Err(format!("kj artifact keep: {e}")),
        }
    }

    fn artifact_release(
        &self,
        caller: &KjCaller,
        raw_ref: &str,
        pin_id: Option<i64>,
    ) -> KjResult {
        let reader = self.artifact_reader(caller);
        let parsed = match ArtifactRef::parse(raw_ref) {
            Ok(p) => p,
            Err(e) => return KjResult::Err(format!("kj artifact release: {e}")),
        };
        let db = self.kernel_db().lock();
        let (art, rev) =
            match db.resolve_and_authorize_artifact(raw_ref, &reader, ArtifactOperation::Release) {
                Ok(pair) => pair,
                Err(e) => return KjResult::Err(format!("kj artifact release: {e}")),
            };
        let is_owner_or_audit = match db.is_verified_owner_audit(&reader) {
            Ok(true) => true,
            Ok(false) => match db.authorize_artifact_revision(
                &art.artifact_id,
                rev.rev,
                &reader,
                ArtifactOperation::Update,
            ) {
                Ok(v) => v,
                Err(e) => return KjResult::Err(format!("kj artifact release: {e}")),
            },
            Err(e) => return KjResult::Err(format!("kj artifact release: {e}")),
        };
        let only_own = if is_owner_or_audit {
            None
        } else {
            Some(caller.inv.actor_id)
        };
        match db.release_keep_pins(
            &art.artifact_id,
            parsed.rev,
            pin_id,
            only_own,
            caller.inv.actor_id,
        ) {
            Ok(n) => KjResult::ok(format!(
                "released {n} keep pin(s) on artifact:{}",
                art.artifact_id
            )),
            Err(e) => KjResult::Err(format!("kj artifact release: {e}")),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use kaijutsu_types::{ContextId, PrincipalId};

    use crate::kj::test_helpers::{
        argv, character_row, performer_caller, register_context, register_root_context,
        test_caller, test_dispatcher, test_reviewer_principal,
    };
    use crate::kj::KjResult;

    fn data(res: &KjResult) -> &serde_json::Value {
        match res {
            KjResult::Ok { data: Some(d), .. } => d,
            other => panic!("expected Ok with data, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn artifact_verbs_enforce_private_default_raw_hash_denial_and_follow_semantics() {
        let d = Arc::new(test_dispatcher().await);
        d.set_self_arc();
        let root = register_root_context(&d);
        let alice = PrincipalId::new();
        let bob = PrincipalId::new();
        {
            let db = d.kernel_db().lock();
            db.insert_character(&character_row(alice, "alice")).unwrap();
            db.insert_character(&character_row(bob, "bob")).unwrap();
        }
        let ctx_a = register_context(&d, Some("work-a"), Some(root), alice);
        let ctx_b = register_context(&d, Some("work-b"), Some(root), bob);
        let caller_a = performer_caller(&d, ctx_a);
        let caller_b = performer_caller(&d, ctx_b);

        // Put private artifact @1 (no operator cap needed!).
        let put = d
            .dispatch(
                &argv(&["artifact", "put", "--text", "secret draft v1", "--subject", "Draft"]),
                &caller_a,
            )
            .await;
        assert!(put.is_ok(), "{put:?}");
        let art_id = data(&put)["artifact_id"].as_str().unwrap().to_string();
        let hash1 = data(&put)["hash"].as_str().unwrap().to_string();

        // Bob cannot read via `kj artifact get` OR raw `kj cas get <hash>` OR `kj cas info` OR `kj cas list`!
        let bob_art = d.dispatch(&argv(&["artifact", "get", &format!("artifact:{art_id}")]), &caller_b).await;
        assert!(!bob_art.is_ok(), "bob must not read private artifact: {bob_art:?}");
        let bob_cas = d.dispatch(&argv(&["cas", "get", &hash1]), &caller_b).await;
        assert!(!bob_cas.is_ok(), "bob must not read private artifact by raw hash: {bob_cas:?}");
        let bob_info = d.dispatch(&argv(&["cas", "info", &hash1]), &caller_b).await;
        assert!(!bob_info.is_ok(), "bob must not inspect private artifact by raw hash: {bob_info:?}");
        let bob_ls = d.dispatch(&argv(&["cas", "list"]), &caller_b).await;
        assert!(bob_ls.is_ok(), "{bob_ls:?}");
        assert!(!bob_ls.message().contains(&hash1), "cas list must hide private artifact hash: {}", bob_ls.message());

        // Owner (`test_reviewer_principal`) with a verified user key can audit both artifact and raw hash.
        let mut owner_caller = test_caller();
        owner_caller.inv.principal_id = test_reviewer_principal();
        owner_caller.inv.actor_id = test_reviewer_principal();
        owner_caller.inv.context_id = Some(root);
        d.kernel()
            .register_session_user_key(owner_caller.inv.session_id, Arc::new(|| true));
        let owner_get = d.dispatch(&argv(&["artifact", "get", &format!("artifact:{art_id}@1")]), &owner_caller).await;
        assert!(owner_get.is_ok() && owner_get.message() == "secret draft v1", "{owner_get:?}");
        let owner_cas = d.dispatch(&argv(&["cas", "get", &hash1]), &owner_caller).await;
        assert!(owner_cas.is_ok(), "verified owner must audit raw hash: {owner_cas:?}");

        // Update @1 -> @2; conflict if wrong base_rev.
        let bad_upd = d
            .dispatch(
                &argv(&["artifact", "update", &format!("artifact:{art_id}"), "--base-rev", "9", "--text", "nope"]),
                &caller_a,
            )
            .await;
        assert!(!bad_upd.is_ok() && bad_upd.message().contains("conflict"), "{bad_upd:?}");

        let upd2 = d
            .dispatch(
                &argv(&["artifact", "update", &format!("artifact:{art_id}"), "--base-rev", "1", "--text", "shared draft v2"]),
                &caller_a,
            )
            .await;
        assert!(upd2.is_ok(), "{upd2:?}");
        let hash2 = data(&upd2)["hash"].as_str().unwrap().to_string();

        // Share `follow` starting at @2 to work-b.
        let share = d
            .dispatch(
                &argv(&[
                    "artifact", "share", &format!("artifact:{art_id}@2"),
                    "--scope", "context", "--target", "work-b", "--mode", "follow",
                ]),
                &caller_a,
            )
            .await;
        assert!(share.is_ok(), "{share:?}");

        // Bob can now read @2 and hash2, still DENIED @1 and hash1!
        let bob_r2 = d.dispatch(&argv(&["artifact", "get", &format!("artifact:{art_id}@2")]), &caller_b).await;
        assert!(bob_r2.is_ok() && bob_r2.message() == "shared draft v2", "{bob_r2:?}");
        let bob_cas2 = d.dispatch(&argv(&["cas", "get", &hash2]), &caller_b).await;
        assert!(bob_cas2.is_ok(), "{bob_cas2:?}");
        let bob_r1 = d.dispatch(&argv(&["artifact", "get", &format!("artifact:{art_id}@1")]), &caller_b).await;
        assert!(!bob_r1.is_ok(), "follow must not expose @1: {bob_r1:?}");
        let bob_cas1 = d.dispatch(&argv(&["cas", "get", &hash1]), &caller_b).await;
        assert!(!bob_cas1.is_ok(), "raw hash of @1 must stay denied: {bob_cas1:?}");

        // History for bob shows only @2.
        let hist = d.dispatch(&argv(&["artifact", "history", &format!("artifact:{art_id}")]), &caller_b).await;
        assert!(hist.is_ok(), "{hist:?}");
        assert_eq!(data(&hist).as_array().unwrap().len(), 1);
        assert_eq!(data(&hist)[0]["rev"], 2);

        // Restore @1 -> creates @3 reusing hash1.
        let restored = d
            .dispatch(
                &argv(&["artifact", "restore", &format!("artifact:{art_id}@1"), "--note", "rollback"]),
                &caller_a,
            )
            .await;
        assert!(restored.is_ok(), "{restored:?}");
        assert_eq!(data(&restored)["rev"], 3);
        assert_eq!(data(&restored)["hash"], hash1);

        // Keep pin blocks `kj cas rm`, release unblocks.
        let kept = d
            .dispatch(
                &argv(&["artifact", "keep", &format!("artifact:{art_id}@3"), "--reason", "hold"]),
                &caller_a,
            )
            .await;
        assert!(kept.is_ok(), "{kept:?}");
        let rm_blocked = d.dispatch(&argv(&["cas", "rm", &hash1]), &test_caller()).await;
        assert!(!rm_blocked.is_ok() && rm_blocked.message().contains("pinned"), "{rm_blocked:?}");

        let rel = d
            .dispatch(&argv(&["artifact", "release", &format!("artifact:{art_id}@3")]), &caller_a)
            .await;
        assert!(rel.is_ok(), "{rel:?}");

        // Revoke share -> bob denied again.
        let revk = d
            .dispatch(&argv(&["artifact", "revoke", &format!("artifact:{art_id}"), "--all"]), &caller_a)
            .await;
        assert!(revk.is_ok(), "{revk:?}");
        let bob_after = d.dispatch(&argv(&["artifact", "get", &format!("artifact:{art_id}@2")]), &caller_b).await;
        assert!(!bob_after.is_ok(), "revoked grant must deny bob: {bob_after:?}");
        let _ = ContextId::new();
    }

    /// Private-artifact access regressions:
    /// - B1: non-user root key with `privileged: true` denied audit
    /// - H2: isolated context `share` refused; `origin_context` cannot share/revoke;
    ///       `this_revision` head recipient cannot pin `rev = NULL`
    /// - H3: failed `put` / `update` does NOT leave legacy-readable blob in CAS
    /// - H4: `kj cas rm` refuses live artifact hash; `restore` fails if CAS bytes missing
    /// - B2: `kj diff`, `kj cp`, `kj vfs snapshot`, and `FileToolsServer::read` block private `/v/cas` hash
    #[tokio::test]
    async fn gate_regressions_b1_b2_h2_h3_h4_enforced_across_kj_and_file_tools() {
        use kaijutsu_cas::ContentStore;
        use crate::mcp::{Capability, ContextToolBinding};

        let d = Arc::new(test_dispatcher().await);
        d.set_self_arc();
        d.kernel()
            .mount(
                kaijutsu_types::paths::CAS_ROOT,
                crate::vfs::CasFs::new(d.kernel().cas().clone()),
            )
            .await;
        d.kernel()
            .mount("/work", crate::vfs::MemoryBackend::new())
            .await;

        let root = register_root_context(&d);
        let alice = PrincipalId::new();
        let bob = PrincipalId::new();
        {
            let db = d.kernel_db().lock();
            db.insert_character(&character_row(alice, "alice")).unwrap();
            db.insert_character(&character_row(bob, "bob")).unwrap();
        }
        let ctx_a = register_context(&d, Some("work-a"), Some(root), alice);
        let ctx_b = register_context(&d, Some("work-b"), Some(root), bob);
        let ctx_iso = register_context(&d, Some("isolated-vault"), Some(root), alice);
        d.kernel_db().lock().set_context_isolated(ctx_iso, test_reviewer_principal()).unwrap();
        let caller_a = performer_caller(&d, ctx_a);
        let mut caller_b = performer_caller(&d, ctx_b);
        let caller_iso = performer_caller(&d, ctx_iso);
        // Give bob operator + house so `kj cp` / `kj cas rm` reach the CAS check!
        {
            let mut binding = ContextToolBinding::new();
            binding.grant(Capability::Operator);
            binding.grant(Capability::House);
            d.kernel_db().lock().upsert_context_binding(ctx_b, &binding).unwrap();
        }

        // H3: Failed `put` (subject > 60 chars) MUST NOT leave blob in CAS!
        let failed_put_text = "failed-put-never-in-cas";
        let failed_put_hash = kaijutsu_cas::ContentHash::from_data(failed_put_text.as_bytes());
        let long_subject = "x".repeat(65);
        let bad_put = d
            .dispatch(
                &argv(&["artifact", "put", "--text", failed_put_text, "--subject", &long_subject]),
                &caller_a,
            )
            .await;
        assert!(!bad_put.is_ok(), "{bad_put:?}");
        assert!(!d.kernel().cas().exists(&failed_put_hash), "H3: failed put must not leave blob in CAS");

        // Create real private artifact in ctx_a.
        let put = d
            .dispatch(&argv(&["artifact", "put", "--text", "private-body", "--subject", "Secret"]), &caller_a)
            .await;
        assert!(put.is_ok(), "{put:?}");
        let art_id = data(&put)["artifact_id"].as_str().unwrap().to_string();
        let hash = data(&put)["hash"].as_str().unwrap().to_string();
        let cas_path = format!("{}/{}/{hash}", kaijutsu_types::paths::CAS_ROOT, &hash[..2]);
        let shard_path = format!("{}/{}", kaijutsu_types::paths::CAS_ROOT, &hash[..2]);

        // H3: Failed `update` (base_rev conflict) MUST NOT leave blob in CAS!
        let failed_upd_text = "failed-update-never-in-cas";
        let failed_upd_hash = kaijutsu_cas::ContentHash::from_data(failed_upd_text.as_bytes());
        let bad_upd = d
            .dispatch(
                &argv(&["artifact", "update", &format!("artifact:{art_id}"), "--base-rev", "99", "--text", failed_upd_text]),
                &caller_a,
            )
            .await;
        assert!(!bad_upd.is_ok(), "{bad_upd:?}");
        assert!(!d.kernel().cas().exists(&failed_upd_hash), "H3: failed update must not leave blob in CAS");

        // B1: Root principal with non-user key and `privileged: true` MUST be denied audit!
        let mut fake_root = test_caller();
        fake_root.inv.principal_id = test_reviewer_principal();
        fake_root.inv.actor_id = test_reviewer_principal();
        fake_root.inv.context_id = Some(root);
        fake_root.privileged = true;
        d.kernel().register_session_user_key(fake_root.inv.session_id, Arc::new(|| false));
        let root_denied = d
            .dispatch(&argv(&["artifact", "get", &format!("artifact:{art_id}")]), &fake_root)
            .await;
        assert!(!root_denied.is_ok(), "B1: non-user root key with privileged=true must be denied: {root_denied:?}");

        // B2: `kj diff`, `kj cp`, `kj vfs snapshot`, and `FileToolsServer::read` all block/hide private `/v/cas` hash!
        let diff_res = d.dispatch(&argv(&["diff", &cas_path, "--file", &cas_path]), &caller_b).await;
        assert!(!diff_res.is_ok(), "B2: kj diff must refuse private /v/cas path: {diff_res:?}");

        let cp_res = d.dispatch(&argv(&["cp", &cas_path, "/work/leak.txt"]), &caller_b).await;
        assert!(!cp_res.is_ok(), "B2: kj cp must refuse private /v/cas source: {cp_res:?}");

        let snap_res = d.dispatch(&argv(&["vfs", "snapshot", &shard_path, "--depth", "2"]), &caller_b).await;
        assert!(snap_res.is_ok(), "{snap_res:?}");
        assert!(!snap_res.message().contains(&hash), "B2: kj vfs snapshot must hide private hash: {}", snap_res.message());

        // B2: `FileToolsServer::read` denies private `/v/cas` path.
        {
            use crate::mcp::server_like::McpServerLike;
            use crate::mcp::types::{InstanceId, KernelCallParams};
            use crate::mcp::CallContext;
            let file_srv = crate::mcp::servers::FileToolsServer::new(
                d.kernel().file_cache().clone(),
                d.kernel().vfs().clone(),
                None,
                d.kernel_db().clone(),
                d.kernel().image_store(),
            );
            let ctx = CallContext::of(caller_b.inv.clone(), d.kernel().id());
            let res = file_srv
                .call_tool(
                    KernelCallParams {
                        instance: InstanceId::new("builtin.file"),
                        tool: "read".into(),
                        arguments: serde_json::json!({ "path": cas_path }),
                    },
                    &ctx,
                    tokio_util::sync::CancellationToken::new(),
                )
                .await
                .unwrap();
            assert!(res.is_error, "B2: FileToolsServer::read must fail on private /v/cas hash: {res:?}");
        }

        // H2: Isolated context artifact CANNOT be shared by non-owner!
        let iso_put = d
            .dispatch(&argv(&["artifact", "put", "--text", "iso-secret", "--subject", "Iso"]), &caller_iso)
            .await;
        assert!(iso_put.is_ok(), "{iso_put:?}");
        let iso_id = data(&iso_put)["artifact_id"].as_str().unwrap().to_string();
        let iso_share = d
            .dispatch(
                &argv(&["artifact", "share", &format!("artifact:{iso_id}"), "--scope", "house"]),
                &caller_iso,
            )
            .await;
        assert!(!iso_share.is_ok(), "H2: isolated artifact share must be refused without OwnerUserKey: {iso_share:?}");

        // H2: `this_revision` head recipient CANNOT create whole-artifact (`rev = NULL`) keep pin!
        let share_b = d
            .dispatch(
                &argv(&["artifact", "share", &format!("artifact:{art_id}@1"), "--scope", "context", "--target", "work-b", "--mode", "this_revision"]),
                &caller_a,
            )
            .await;
        assert!(share_b.is_ok(), "{share_b:?}");
        let whole_pin_denied = d
            .dispatch(&argv(&["artifact", "keep", &format!("artifact:{art_id}")]), &caller_b)
            .await;
        assert!(!whole_pin_denied.is_ok(), "H2: non-owner recipient must not create rev=NULL pin: {whole_pin_denied:?}");
        let rev_pin_ok = d
            .dispatch(&argv(&["artifact", "keep", &format!("artifact:{art_id}@1")]), &caller_b)
            .await;
        assert!(rev_pin_ok.is_ok(), "H2: explicit @1 pin by recipient should succeed: {rev_pin_ok:?}");

        // H2: `origin_context` provenance does NOT grant `share` or `revoke`!
        let bob_revoke = d
            .dispatch(&argv(&["artifact", "revoke", &format!("artifact:{art_id}"), "--all"]), &caller_b)
            .await;
        assert!(!bob_revoke.is_ok(), "H2: non-owner must not revoke: {bob_revoke:?}");

        // H4: `kj cas rm` refuses a live unpinned artifact revision hash!
        let _ = d.dispatch(&argv(&["artifact", "release", &format!("artifact:{art_id}@1")]), &caller_a).await;
        let rm_live = d.dispatch(&argv(&["cas", "rm", &hash]), &test_caller()).await;
        assert!(!rm_live.is_ok(), "H4: kj cas rm must refuse live artifact revision hash: {rm_live:?}");

        // H4: `kj artifact restore` fails loudly when CAS bytes are missing!
        let parsed_hash: kaijutsu_cas::ContentHash = hash.parse().unwrap();
        d.kernel().cas().remove(&parsed_hash).unwrap();
        let restore_missing = d
            .dispatch(&argv(&["artifact", "restore", &format!("artifact:{art_id}@1")]), &caller_a)
            .await;
        assert!(!restore_missing.is_ok() && restore_missing.message().contains("missing from CAS"), "{restore_missing:?}");
        caller_b.confirmed = false;
    }
}
