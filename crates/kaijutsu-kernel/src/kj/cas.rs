use clap::{Parser, Subcommand};
use kaijutsu_cas::ContentStore;
use kaijutsu_types::ContentType;

use super::{KjCaller, KjDispatcher, KjResult};
use crate::kernel_db::{CasRead, CasReadRoute};

#[derive(Parser, Debug)]
#[command(
    name = "cas",
    about = "Content-addressed storage for binary blobs",
    long_about = "Content-addressed storage for binary blobs.\n\n\
        Legacy non-artifact objects are readable by any character whose reads are enabled \
        (`kj character set '<name>' --no-cas` turns reads off). Any digest backing a private \
        artifact revision enforces that revision's grant across `get`, `info`, `list`, `/v/cas`, \
        SFTP, and RPC (unauthorized digests read as not found). Every read, allowed or refused, \
        is recorded before anything is returned, and a read whose record cannot be written fails. \
        `kj cas log` lists the record. `put` and `rm` need the `operator` capability; `gc` needs \
        both `house` and `operator`.",
    disable_help_subcommand = true,
    no_binary_name = true
)]
pub(crate) struct CasArgs {
    #[command(subcommand)]
    command: CasCommand,
}

#[derive(Subcommand, Debug)]
enum CasCommand {
    /// Ingest a file and print its hash.
    Put {
        /// Path to the file to ingest.
        path: String,
    },
    /// Retrieve content by hash. With --out, write bytes to a file; otherwise report size.
    Get {
        /// Content hash to retrieve.
        hash: String,
        /// Write the retrieved bytes to this path instead of reporting size.
        #[arg(long)]
        out: Option<String>,
    },
    /// List all stored objects.
    #[command(alias = "ls")]
    List,
    /// Show metadata for a hash.
    Info {
        /// Content hash to inspect.
        hash: String,
    },
    /// Remove an object.
    #[command(alias = "remove")]
    Rm {
        /// Content hash to remove.
        hash: String,
    },
    /// Pin-safe mark-and-sweep garbage collection over unreferenced CAS objects.
    /// Respects live block media, timelines, council evidence, active artifact pins,
    /// uncollected artifact revisions, and the concurrent-write grace window.
    Gc {
        /// Report candidate objects and bytes without deleting anything or compacting logs.
        #[arg(long)]
        dry_run: bool,
        /// Minimum object age in seconds before an unreferenced blob is eligible for removal.
        #[arg(long, default_value_t = crate::artifacts::DEFAULT_GC_GRACE_SECS)]
        grace_secs: u64,
        /// Skip compacting `cas_reads` rows older than 7 days into hourly rollups.
        #[arg(long)]
        no_compact_reads: bool,
    },
    /// Recorded reads of stored objects, newest first: who read which object,
    /// by which route, from which context, and whether it was allowed.
    Log {
        /// Only reads by this character.
        #[arg(long, value_name = "CHARACTER")]
        character: Option<String>,
        /// Only reads of this object (a full content hash).
        #[arg(long, value_name = "HASH")]
        hash: Option<String>,
        /// At most this many reads.
        #[arg(long, default_value_t = 50)]
        limit: usize,
    },
}

impl KjDispatcher {
    pub(crate) async fn dispatch_cas(&self, argv: &[String], caller: &KjCaller) -> KjResult {
        let parsed = match super::parse_or_help::<CasArgs>("cas", argv) {
            Ok(parsed) => parsed,
            Err(answer) => return answer,
        };

        // Writing/removing blobs is operator authority; `gc` requires both
        // `house` and `operator` (matching `VERB_MATRIX`). Reads take no
        // capability; each one is decided by the performer's `reads_cas` and
        // artifact revision grants, and recorded in its handler.
        if matches!(parsed.command, CasCommand::Gc { .. })
            && let Err(denied) = self.require_cap(caller, crate::mcp::Capability::House, "cas")
        {
            return denied;
        }
        if matches!(
            parsed.command,
            CasCommand::Put { .. } | CasCommand::Rm { .. } | CasCommand::Gc { .. }
        ) && let Err(denied) =
            self.require_cap(caller, crate::mcp::Capability::Operator, "cas")
        {
            return denied;
        }

        // `put` reads and `get --out` writes a host path without the VFS, so
        // each meets the judgment the VFS would make (`vfs::config_writes`).
        match &parsed.command {
            CasCommand::Put { path } => {
                if let Err(e) = self.refuse_host_read(path).await {
                    return KjResult::Err(format!("kj cas put: {e}"));
                }
            }
            CasCommand::Get { out: Some(out), .. } => {
                if let Err(e) = self.refuse_host_write(caller, out).await {
                    return KjResult::Err(format!("kj cas get --out: {e}"));
                }
            }
            _ => {}
        }
        match parsed.command {
            CasCommand::Put { path } => self.cas_put(&path),
            CasCommand::Get { hash, out } => self.cas_get(&hash, out.as_deref(), caller),
            CasCommand::List => self.cas_list(caller),
            CasCommand::Info { hash } => self.cas_info(&hash, caller),
            CasCommand::Rm { hash } => self.cas_rm(&hash),
            CasCommand::Gc {
                dry_run,
                grace_secs,
                no_compact_reads,
            } => self.cas_gc(caller, dry_run, grace_secs, !no_compact_reads),
            CasCommand::Log { character, hash, limit } => self.cas_log(caller, character.as_deref(), hash.as_deref(), limit),
        }
    }

    /// Decide and record one read by the caller's performer before anything
    /// is read (`docs/operating.md`, "Stored objects").
    pub(super) fn admit_cas_read(&self, caller: &KjCaller, hash: Option<&str>, route: CasReadRoute) -> Result<(), crate::kernel_db::CasReadStop> {
        let reader = self.artifact_reader(caller);
        let read = CasRead {
            requester: reader.requester,
            performer: reader.performer,
            context: reader.context,
            hash,
            route,
            owner_user_key: reader.owner_user_key,
        };
        self.kernel_db().lock().cas_read_allowed(&read)
    }

    /// Ingest a HOST filesystem path (`kj cas put` has always taken one —
    /// not a VFS path) with bounded memory: read in
    /// `vfs::STREAM_CHUNK_SIZE` pieces straight into a
    /// [`kaijutsu_cas::StreamingWriter`], hashing incrementally, rather than
    /// buffering the whole file before `store()`. This is a self-contained
    /// swap of `cas_put`'s internals — NOT routed through `VfsOps`/`vfs::pump`,
    /// since making `kj cas put` accept a VFS path (so it could one day reach
    /// a share under `/r/<id>/...`) is a slice-1 concern once `ShareFs`
    /// exists (`crates/kaijutsu-client/src/share_server.rs`), not a slice-0 restructuring.
    fn cas_put(&self, path_str: &str) -> KjResult {
        use std::io::Read;

        let path = std::path::Path::new(path_str);
        let mut file = match std::fs::File::open(path) {
            Ok(f) => f,
            Err(e) => return KjResult::Err(format!("kj cas put: {}: {}", path_str, e)),
        };

        let mime = mime_from_extension(path_str);
        let cas = self.kernel().cas();
        let mut writer = match cas.create_streaming_writer(mime) {
            Ok(w) => w,
            Err(e) => return KjResult::Err(format!("kj cas put: {}", e)),
        };

        let mut buf = vec![0u8; crate::vfs::STREAM_CHUNK_SIZE as usize];
        // `mime_from_extension` only trusts the path's suffix — an image
        // extension is a caller-declared type, not a fact about the bytes.
        // Sniff the first chunk's magic number before committing anything
        // to the streaming writer; a dropped, unfinalized `writer` cleans up
        // its own staging file (see `StreamingWriter`'s `Drop`).
        let needs_image_check = is_supported_image_mime(mime);
        let needs_midi_check = mime == "audio/midi";
        let mut header_checked = !(needs_image_check || needs_midi_check);
        let mut first = true;
        loop {
            let read = if std::mem::take(&mut first) { read_header(&mut file, &mut buf) } else { file.read(&mut buf) };
            let n = match read {
                Ok(n) => n,
                Err(e) => return KjResult::Err(format!("kj cas put: {}: {}", path_str, e)),
            };
            if n == 0 {
                break;
            }
            if !header_checked {
                if needs_image_check
                    && let Err(e) = validate_image_bytes(mime, &buf[..n])
                {
                    return KjResult::Err(format!("kj cas put: {}: {}", path_str, e));
                }
                if needs_midi_check
                    && let Err(e) = validate_midi_smf_bytes(mime, &buf[..n])
                {
                    return KjResult::Err(format!("kj cas put: {}: {}", path_str, e));
                }
                header_checked = true;
            }
            if let Err(e) = writer.write(&buf[..n]) {
                return KjResult::Err(format!("kj cas put: {}", e));
            }
        }
        if !header_checked {
            // The loop never ran: a typed image or MIDI file with zero bytes
            // cannot be valid either.
            let kind = if needs_midi_check { "MIDI" } else { "image" };
            return KjResult::Err(format!(
                "kj cas put: {}: declared {} type '{}' but the file is empty",
                path_str, kind, mime
            ));
        }

        match writer.finalize() {
            Ok(result) => KjResult::ok(result.content_hash.to_string()),
            Err(e) => KjResult::Err(format!("kj cas put: {}", e)),
        }
    }

    fn cas_get(&self, hash_str: &str, out: Option<&str>, caller: &KjCaller) -> KjResult {
        let hash = match hash_str.parse::<kaijutsu_cas::ContentHash>() {
            Ok(h) => h,
            Err(e) => return KjResult::Err(format!("kj cas get: invalid hash: {}", e)),
        };
        if let Err(e) = self.admit_cas_read(caller, Some(&hash.to_string()), CasReadRoute::KjGet) {
            return KjResult::Err(format!("kj cas get: {e}"));
        }

        let cas = self.kernel().cas();
        let data = match cas.retrieve(&hash) {
            Ok(Some(d)) => d,
            Ok(None) => return KjResult::Err(format!("kj cas get: not found: {}", hash)),
            Err(e) => return KjResult::Err(format!("kj cas get: {}", e)),
        };

        // --out <path>: write to file. Clap binds it regardless of position,
        // so the old `argv[1] == "--out"` positional fragility is gone.
        if let Some(out_path) = out {
            return match std::fs::write(out_path, &data) {
                Ok(()) => KjResult::ok_ephemeral(
                    format!("wrote {} bytes to {}", data.len(), out_path),
                    ContentType::Plain,
                ),
                Err(e) => KjResult::Err(format!("kj cas get --out: {}", e)),
            };
        }

        // Default: report size (binary data can't meaningfully go to stdout as text)
        KjResult::ok_ephemeral(format!("{} bytes", data.len()), ContentType::Plain)
    }

    fn cas_list(&self, caller: &KjCaller) -> KjResult {
        if let Err(e) = self.admit_cas_read(caller, None, CasReadRoute::KjLs) {
            return KjResult::Err(format!("kj cas list: {e}"));
        }
        let cas = self.kernel().cas();
        let objects_dir = cas.config().objects_dir();

        let empty_data = serde_json::Value::Array(Vec::new());
        let prefix_dirs = match std::fs::read_dir(&objects_dir) {
            Ok(d) => d,
            Err(_) => {
                return KjResult::ok_ephemeral_with_data(
                    "(empty)",
                    ContentType::Plain,
                    empty_data,
                );
            }
        };

        // Collect (hash, formatted line) pairs so `.data` can carry full
        // hashes while the text view keeps size/mime columns. Private artifact
        // digests outside the caller's scope are filtered out (fail closed).
        let reader = self.artifact_reader(caller);
        let db = self.kernel_db().lock();
        let mut rows: Vec<(String, String)> = Vec::new();
        for prefix_entry in prefix_dirs.flatten() {
            if !prefix_entry.path().is_dir() {
                continue;
            }
            let prefix = prefix_entry.file_name().to_string_lossy().to_string();
            if let Ok(files) = std::fs::read_dir(prefix_entry.path()) {
                for file_entry in files.flatten() {
                    let remainder = file_entry.file_name().to_string_lossy().to_string();
                    let hash_str = format!("{}{}", prefix, remainder);
                    if let Ok(hash) = hash_str.parse::<kaijutsu_cas::ContentHash>() {
                        let hash_full = hash.to_string();
                        match db.can_read_cas_hash(&hash_full, &reader) {
                            Ok(true) => {}
                            Ok(false) => continue,
                            Err(e) => {
                                return KjResult::Err(format!(
                                    "kj cas list: failed to verify artifact access: {e}"
                                ));
                            }
                        }
                        let (size, mime) = match cas.inspect(&hash) {
                            Ok(Some(r)) => (r.size_bytes, r.mime_type),
                            _ => {
                                let size = file_entry.metadata().map(|m| m.len()).unwrap_or(0);
                                (size, "?".into())
                            }
                        };
                        let line = format!("{}  {:>8}  {}", hash_full, size, mime);
                        rows.push((hash_full, line));
                    }
                }
            }
        }
        drop(db);

        rows.sort_by(|a, b| a.0.cmp(&b.0));
        // Iteration handles: full content hashes. `cas info <hash>` and
        // `cas get <hash>` both accept the full form.
        let hashes = serde_json::Value::Array(
            rows.iter()
                .map(|(h, _)| serde_json::Value::String(h.clone()))
                .collect(),
        );
        let text = if rows.is_empty() {
            "(empty)".to_string()
        } else {
            rows.iter().map(|(_, line)| line.as_str()).collect::<Vec<_>>().join("\n")
        };
        KjResult::ok_ephemeral_with_data(text, ContentType::Plain, hashes)
    }

    fn cas_info(&self, hash_str: &str, caller: &KjCaller) -> KjResult {
        let hash = match hash_str.parse::<kaijutsu_cas::ContentHash>() {
            Ok(h) => h,
            Err(e) => return KjResult::Err(format!("kj cas info: invalid hash: {}", e)),
        };
        if let Err(e) = self.admit_cas_read(caller, Some(&hash.to_string()), CasReadRoute::KjInfo) {
            return KjResult::Err(format!("kj cas info: {e}"));
        }

        let cas = self.kernel().cas();
        match cas.inspect(&hash) {
            Ok(Some(r)) => {
                let lines = vec![
                    format!("hash:  {}", r.hash),
                    format!("mime:  {}", r.mime_type),
                    format!("size:  {} bytes", r.size_bytes),
                ];
                KjResult::ok_ephemeral(lines.join("\n"), ContentType::Plain)
            }
            Ok(None) => KjResult::Err(format!("kj cas info: not found: {}", hash)),
            Err(e) => KjResult::Err(format!("kj cas info: {}", e)),
        }
    }

    /// The read record, newest first, narrowed by character and by object.
    fn cas_log(&self, caller: &KjCaller, character: Option<&str>, hash: Option<&str>, limit: usize) -> KjResult {
        let hash = match hash.map(str::parse::<kaijutsu_cas::ContentHash>).transpose() {
            Ok(h) => h.map(|h| h.to_string()),
            Err(e) => return KjResult::Err(format!("kj cas log: invalid hash: {e}")),
        };
        let reader = self.artifact_reader(caller);
        let db = self.kernel_db().lock();
        let owner_audit = match db.is_verified_owner_audit(&reader) {
            Ok(v) => v,
            Err(e) => return KjResult::Err(format!("kj cas log: {e}")),
        };
        if let Some(ref h) = hash {
            match db.can_read_cas_hash(h, &reader) {
                Ok(true) => {}
                Ok(false) => {
                    return KjResult::ok_ephemeral_with_data(
                        "(none)",
                        ContentType::Plain,
                        serde_json::Value::Array(Vec::new()),
                    );
                }
                Err(e) => return KjResult::Err(format!("kj cas log: {e}")),
            }
        }
        let performer = match character {
            None => None,
            Some(name) => match db.get_character_by_name(name) {
                Ok(Some(row)) => Some(row.principal_id),
                Ok(None) => {
                    return KjResult::Err(format!(
                        "kj cas log: no character named '{name}' — `kj character list` to see who exists"
                    ));
                }
                Err(e) => return KjResult::Err(format!("kj cas log: {e}")),
            },
        };
        let rows = match db.cas_reads(performer, hash.as_deref(), limit) {
            Ok(rows) => rows,
            Err(e) => return KjResult::Err(format!("kj cas log: {e}")),
        };
        let mut lines = Vec::with_capacity(rows.len());
        let mut data = Vec::with_capacity(rows.len());
        for row in &rows {
            if let Some(ref h) = row.hash {
                match db.can_read_cas_hash(h, &reader) {
                    Ok(true) => {}
                    Ok(false) => continue,
                    Err(e) => return KjResult::Err(format!("kj cas log: {e}")),
                }
            }
            let character = db.name_for(row.performer);
            let (ctx_display, ctx_json) = match row.context {
                None => ("-".to_string(), serde_json::Value::Null),
                Some(ctx) => {
                    let iso_owner = match db.isolated_context_owner(ctx) {
                        Ok(o) => o,
                        Err(e) => return KjResult::Err(format!("kj cas log: {e}")),
                    };
                    let hide_ctx = match iso_owner {
                        Some(owner) => !(owner_audit && (reader.performer == owner || reader.performer == kaijutsu_types::PrincipalId::system())),
                        None => false,
                    };
                    if hide_ctx {
                        ("[isolated]".to_string(), serde_json::Value::Null)
                    } else {
                        (db.context_name(ctx), serde_json::json!(ctx.to_hex()))
                    }
                }
            };
            lines.push(format!(
                "{}  {:<7}  {}  {}  {}  {}",
                super::format::format_timestamp(row.read_at),
                if row.allowed { "allowed" } else { "refused" },
                character,
                row.route,
                row.hash.as_deref().unwrap_or("-"),
                ctx_display,
            ));
            data.push(serde_json::json!({
                "at": row.read_at,
                "character": character,
                "performer": row.performer.to_hex(),
                "requester": row.requester.to_hex(),
                "context": ctx_json,
                "hash": row.hash,
                "route": row.route,
                "allowed": row.allowed,
            }));
        }
        let text = if lines.is_empty() { "(none)".to_string() } else { lines.join("\n") };
        KjResult::ok_ephemeral_with_data(text, ContentType::Plain, serde_json::Value::Array(data))
    }

    fn cas_rm(&self, hash_str: &str) -> KjResult {
        let hash = match hash_str.parse::<kaijutsu_cas::ContentHash>() {
            Ok(h) => h,
            Err(e) => return KjResult::Err(format!("kj cas rm: invalid hash: {}", e)),
        };

        // The KernelDb lock stays held through the remove, so no judgment or
        // artifact pin can record this object between the check and the delete.
        let db = self.kernel().kernel_db();
        let db = db.lock();
        match approval_ledger::council::council_evidence_naming(db.conn_for_ledger(), hash.as_ref()) {
            Ok(None) => {}
            Ok(Some(decision)) => {
                let id: String = decision.iter().map(|b| format!("{b:02x}")).collect();
                return KjResult::Err(format!(
                    "kj cas rm: {hash} is evidence of council decision {id} (council_evidence); it is not removed"
                ));
            }
            Err(e) => return KjResult::Err(format!("kj cas rm: could not check council_evidence: {e}")),
        }
        let now_ms = kaijutsu_types::now_millis() as i64;
        match db.cas_hash_retention_blocker(hash.as_ref(), now_ms) {
            Ok(None) => {}
            Ok(Some(reason)) => {
                return KjResult::Err(format!(
                    "kj cas rm: {hash} is {reason}; it is not removed"
                ));
            }
            Err(e) => return KjResult::Err(format!("kj cas rm: could not check artifact retention pins: {e}")),
        }
        let cas = self.kernel().cas();
        let mut live_roots = match db.collect_db_live_cas_hashes(0, now_ms) {
            Ok(r) => r,
            Err(e) => return KjResult::Err(format!("kj cas rm: could not check live CAS roots: {e}")),
        };
        for h in self.kernel().all_live_timeline_cas_hashes() {
            live_roots.insert(h.to_string());
        }
        crate::artifacts::expand_transitive_cas_roots(cas, &mut live_roots);
        if live_roots.contains(hash.as_str()) {
            return KjResult::Err(format!(
                "kj cas rm: {hash} is referenced by a live block, timeline, or artifact revision; it is not removed"
            ));
        }
        match cas.remove(&hash) {
            Ok(true) => KjResult::ok_ephemeral(format!("removed {}", hash), ContentType::Plain),
            Ok(false) => KjResult::Err(format!("kj cas rm: not found: {}", hash)),
            Err(e) => KjResult::Err(format!("kj cas rm: {}", e)),
        }
    }

    fn cas_gc(&self, caller: &KjCaller, dry_run: bool, grace_secs: u64, compact_reads: bool) -> KjResult {
        let reader = self.artifact_reader(caller);
        let include_hashes = match self.kernel_db().lock().is_verified_owner_audit(&reader) {
            Ok(v) => v,
            Err(e) => return KjResult::Err(format!("kj cas gc: {e}")),
        };
        match crate::artifacts::run_cas_gc(self.kernel(), dry_run, grace_secs, compact_reads) {
            Ok(report) => {
                let mut lines = vec![format!(
                    "{}: scanned={} kept_live={} kept_grace={} candidates={} ({} bytes) removed={} ({} bytes)",
                    if report.dry_run { "cas gc (dry-run)" } else { "cas gc" },
                    report.scanned_objects,
                    report.kept_live_roots,
                    report.kept_within_grace,
                    report.candidate_hashes.len(),
                    report.candidate_bytes,
                    report.removed_objects,
                    report.removed_bytes,
                )];
                if let Some(c) = report.reads_compaction {
                    lines.push(format!(
                        "cas_reads compacted: {} raw rows into {} hourly bucket(s)",
                        c.compacted_raw_rows, c.buckets_touched
                    ));
                }
                let mut data = serde_json::json!({
                    "dry_run": report.dry_run,
                    "grace_secs": report.grace_secs,
                    "scanned_objects": report.scanned_objects,
                    "kept_live_roots": report.kept_live_roots,
                    "kept_within_grace": report.kept_within_grace,
                    "candidate_count": report.candidate_hashes.len(),
                    "candidate_bytes": report.candidate_bytes,
                    "removed_objects": report.removed_objects,
                    "removed_bytes": report.removed_bytes,
                    "reads_compacted": report.reads_compaction.map(|c| c.compacted_raw_rows),
                });
                if include_hashes {
                    data["candidate_hashes"] = serde_json::json!(report.candidate_hashes);
                }
                KjResult::ok_ephemeral_with_data(lines.join("\n"), ContentType::Plain, data)
            }
            Err(e) => KjResult::Err(format!("kj cas gc: {e}")),
        }
    }

}

/// A raster image format this workspace claims to support
/// ([`kaijutsu_types::ContentType::Media`], the `block create --content-type`
/// value list) and can sniff by magic number.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SniffedImageFormat {
    Png,
    Jpeg,
    WebP,
    Gif,
    Avif,
}

impl SniffedImageFormat {
    /// The canonical MIME string this workspace already uses for the format.
    pub fn mime(&self) -> &'static str {
        match self {
            SniffedImageFormat::Png => "image/png",
            SniffedImageFormat::Jpeg => "image/jpeg",
            SniffedImageFormat::WebP => "image/webp",
            SniffedImageFormat::Gif => "image/gif",
            SniffedImageFormat::Avif => "image/avif",
        }
    }
}

/// Sniff `data`'s leading bytes for one of the raster image magic numbers
/// listed in [`SniffedImageFormat`]. `None` when the bytes don't start with
/// any of them, including a slice shorter than the shortest signature.
///
/// Header sniffing only: this never decodes a full image.
pub fn sniff_image_format(data: &[u8]) -> Option<SniffedImageFormat> {
    if data.starts_with(&[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A]) {
        return Some(SniffedImageFormat::Png);
    }
    if data.starts_with(&[0xFF, 0xD8, 0xFF]) {
        return Some(SniffedImageFormat::Jpeg);
    }
    if data.starts_with(b"GIF87a") || data.starts_with(b"GIF89a") {
        return Some(SniffedImageFormat::Gif);
    }
    if data.len() >= 12 && &data[0..4] == b"RIFF" && &data[8..12] == b"WEBP" {
        return Some(SniffedImageFormat::WebP);
    }
    if data.len() >= 12 && &data[4..8] == b"ftyp" {
        // An AVIF file may carry a HEIF major brand and name `avif` only
        // among the compatible brands, which follow the 4-byte minor version.
        let size = u32::from_be_bytes([data[0], data[1], data[2], data[3]]) as usize;
        let end = size.clamp(12, data.len());
        let major = &data[8..12];
        let compatible = data.get(16..end).unwrap_or(&[]).chunks_exact(4);
        if std::iter::once(major).chain(compatible).any(|brand| matches!(brand, b"avif" | b"avis")) {
            return Some(SniffedImageFormat::Avif);
        }
    }
    None
}

/// True when `mime` is one of the raster image types [`sniff_image_format`]
/// recognizes.
pub fn is_supported_image_mime(mime: &str) -> bool {
    matches!(
        mime,
        "image/png" | "image/jpeg" | "image/webp" | "image/gif" | "image/avif"
    )
}

/// Refuse an image import whose declared MIME type disagrees with its
/// actual bytes. `declared_mime` is what the caller claims (a file
/// extension, or an explicit `--content-type`); `data` is sniffed by magic
/// number only, never fully decoded. A mismatch, and bytes that don't sniff
/// as any supported raster format, are both loud errors naming the declared
/// type and, when one was found, the detected type — no silent fallback and
/// no re-labeling to the sniffed type.
pub fn validate_image_bytes(declared_mime: &str, data: &[u8]) -> Result<(), String> {
    if declared_mime == "image/svg+xml" {
        // SVG has no magic number: accept XML text whose opening names an
        // `<svg` element.
        let head = String::from_utf8_lossy(&data[..data.len().min(1024)]);
        return if head.trim_start_matches('\u{feff}').trim_start().starts_with('<') && head.contains("<svg") {
            Ok(())
        } else {
            Err(format!("declared image type '{declared_mime}' but the bytes do not open an <svg> element"))
        };
    }
    match sniff_image_format(data) {
        Some(fmt) if fmt.mime() == declared_mime => Ok(()),
        Some(fmt) => Err(format!(
            "declared image type '{declared_mime}' but the bytes' magic number is '{}'",
            fmt.mime()
        )),
        None => Err(format!(
            "declared image type '{declared_mime}' but the bytes are not a recognized image \
             format (checked PNG, JPEG, GIF, WebP, AVIF magic numbers)"
        )),
    }
}

/// Refuse a `.mid` / `.midi` import whose bytes are not a valid Standard MIDI
/// File (SMF) header + initial track chunk. Raw MIDI byte streams (e.g.
/// `0x90 0x3C 0x64 ...`), truncated headers, bad format numbers, or unrelated
/// files renamed to `.mid` are refused loudly so nothing mislabeled as
/// `audio/midi` lands in CAS.
pub fn validate_midi_smf_bytes(declared_mime: &str, data: &[u8]) -> Result<(), String> {
    if data.len() < 14 {
        return Err(format!(
            "declared MIDI type '{declared_mime}' but the bytes are too short for an SMF MThd header ({} bytes; need at least 14)",
            data.len()
        ));
    }
    if &data[0..4] != b"MThd" {
        return Err(format!(
            "declared MIDI type '{declared_mime}' but the bytes lack an MThd Standard MIDI File header (raw MIDI byte streams are not valid SMF)"
        ));
    }
    let header_len = u32::from_be_bytes([data[4], data[5], data[6], data[7]]);
    if header_len != 6 {
        return Err(format!(
            "declared MIDI type '{declared_mime}' but MThd header length is {header_len} (expected 6)"
        ));
    }
    let format = u16::from_be_bytes([data[8], data[9]]);
    if format > 2 {
        return Err(format!(
            "declared MIDI type '{declared_mime}' but SMF format {format} is invalid (expected 0, 1, or 2)"
        ));
    }
    let tracks = u16::from_be_bytes([data[10], data[11]]);
    if tracks == 0 || (format == 0 && tracks != 1) {
        return Err(format!(
            "declared MIDI type '{declared_mime}' but SMF format {format} has invalid track count {tracks}"
        ));
    }
    let division = u16::from_be_bytes([data[12], data[13]]);
    if division == 0 {
        return Err(format!(
            "declared MIDI type '{declared_mime}' but SMF time division is 0"
        ));
    }
    if data.len() < 22 || &data[14..18] != b"MTrk" {
        return Err(format!(
            "declared MIDI type '{declared_mime}' but the bytes lack an MTrk track chunk header"
        ));
    }
    Ok(())
}

/// Bytes a caller should offer [`sniff_image_format`]: enough for an `ftyp`
/// box with a long compatible-brands list.
pub const SNIFF_LEN: usize = 64;

/// Read until `buf` holds at least [`SNIFF_LEN`] bytes or the reader ends.
fn read_header(reader: &mut impl std::io::Read, buf: &mut [u8]) -> std::io::Result<usize> {
    let mut filled = 0;
    while filled < SNIFF_LEN.min(buf.len()) {
        match reader.read(&mut buf[filled..])? {
            0 => break,
            n => filled += n,
        }
    }
    Ok(filled)
}

pub fn mime_from_extension(path: &str) -> &'static str {
    let lower = path.to_lowercase();
    if lower.ends_with(".png") {
        "image/png"
    } else if lower.ends_with(".jpg") || lower.ends_with(".jpeg") {
        "image/jpeg"
    } else if lower.ends_with(".webp") {
        "image/webp"
    } else if lower.ends_with(".gif") {
        "image/gif"
    } else if lower.ends_with(".avif") {
        "image/avif"
    } else if lower.ends_with(".svg") {
        "image/svg+xml"
    } else if lower.ends_with(".wav") {
        "audio/wav"
    } else if lower.ends_with(".mp3") {
        "audio/mpeg"
    } else if lower.ends_with(".m4a") {
        "audio/mp4"
    } else if lower.ends_with(".ogg") || lower.ends_with(".oga") {
        "audio/ogg"
    } else if lower.ends_with(".flac") {
        "audio/flac"
    } else if lower.ends_with(".mid") || lower.ends_with(".midi") {
        "audio/midi"
    } else if lower.ends_with(".pdf") {
        "application/pdf"
    } else {
        "application/octet-stream"
    }
}

// Verb class: kj/effect.rs
use super::effect::{Classify, Effect};

impl Classify for CasArgs {
    fn effect(&self) -> Effect {
        self.command.effect()
    }
}

impl Classify for CasCommand {
    fn effect(&self) -> Effect {
        match self {
            Self::List | Self::Info { .. } | Self::Log { .. } => Effect::Read,
            Self::Get { out: None, .. } => Effect::Read,
            Self::Get { out: Some(_), .. } => Effect::Write,
            Self::Gc { dry_run: true, .. } => Effect::Read,
            Self::Gc { dry_run: false, .. } => Effect::Write,
            Self::Put { .. } | Self::Rm { .. } => Effect::Write,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{
        mime_from_extension, sniff_image_format, validate_image_bytes, validate_midi_smf_bytes,
        SniffedImageFormat,
    };
    use crate::kj::test_helpers::argv;
    use crate::kj::test_helpers::character_row;

    fn ftyp(major: &[u8; 4], compatible: &[&[u8; 4]]) -> Vec<u8> {
        let size = (16 + 4 * compatible.len()) as u32;
        let mut data = size.to_be_bytes().to_vec();
        data.extend_from_slice(b"ftyp");
        data.extend_from_slice(major);
        data.extend_from_slice(&[0, 0, 0, 0]);
        for brand in compatible { data.extend_from_slice(*brand); }
        data.extend_from_slice(b"\0\0\0\x08mdat");
        data
    }

    #[test]
    fn validate_accepts_svg_text_and_refuses_other_text_named_svg() {
        let svg = br#"<?xml version="1.0"?><svg xmlns="http://www.w3.org/2000/svg" width="1" height="1"/>"#;
        assert!(validate_image_bytes("image/svg+xml", svg).is_ok());
        assert!(validate_image_bytes("image/svg+xml", b"plain text").is_err());
        assert!(validate_image_bytes("image/svg+xml", REAL_PNG).is_err());
    }

    #[test]
    fn sniff_accepts_avif_named_only_in_the_compatible_brands() {
        let data = ftyp(b"mif1", &[b"mif1", b"avif", b"miaf"]);
        assert_eq!(sniff_image_format(&data), Some(SniffedImageFormat::Avif));
    }

    #[test]
    fn sniff_refuses_a_heif_container_without_an_avif_brand() {
        let data = ftyp(b"mif1", &[b"mif1", b"heic"]);
        assert_eq!(sniff_image_format(&data), None);
    }

    /// A pipe or device may return a few bytes per read; the sniff needs the
    /// header whole.
    #[test]
    fn read_header_fills_across_short_reads() {
        struct Trickle<'a>(&'a [u8]);
        impl std::io::Read for Trickle<'_> {
            fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
                let n = self.0.len().min(3).min(buf.len());
                buf[..n].copy_from_slice(&self.0[..n]);
                self.0 = &self.0[n..];
                Ok(n)
            }
        }
        let mut buf = vec![0u8; 4096];
        let n = super::read_header(&mut Trickle(REAL_PNG), &mut buf).unwrap();
        assert!(n >= super::SNIFF_LEN.min(REAL_PNG.len()), "read {n} bytes");
        assert_eq!(sniff_image_format(&buf[..n]), Some(SniffedImageFormat::Png));
    }

    use crate::kj::test_helpers::{test_caller, test_dispatcher};
    use kaijutsu_cas::ContentStore;
    use std::sync::Arc;

    /// `cas get --out <path> <hash>` must bind regardless of flag/positional
    /// order. The old hand-parser read `argv[1] == "--out"`, so the flag-first
    /// form fed "--out" to the hash parser and failed. Clap binds either order —
    /// this is the order-independence the migration buys. Fails red if anyone
    /// reverts `cas_get` to positional-index `--out` handling.
    #[tokio::test]
    async fn cas_get_out_flag_before_positional() {
        let dispatcher = Arc::new(test_dispatcher().await);
        dispatcher.set_self_arc();
        let caller = test_caller();

        // Seed a blob via `cas put` of a temp file; capture its hash.
        let dir = tempfile::tempdir().expect("tmpdir");
        let src = dir.path().join("blob.bin");
        std::fs::write(&src, b"hello cas").expect("write src");
        let put = dispatcher.dispatch_cas(
            &["put".to_string(), src.to_string_lossy().into_owned()],
            &caller,
        ).await;
        assert!(put.is_ok(), "cas put failed: {put:?}");
        let hash = put.message().to_string();

        // Flag-first: `get --out <path> <hash>` — the form the old parser broke.
        let out = dir.path().join("out.bin");
        let res = dispatcher.dispatch_cas(
            &[
                "get".to_string(),
                "--out".to_string(),
                out.to_string_lossy().into_owned(),
                hash,
            ],
            &caller,
        ).await;
        assert!(res.is_ok(), "cas get --out (flag first) failed: {res:?}");
        let got = std::fs::read(&out).expect("out file written");
        assert_eq!(got, b"hello cas", "round-tripped bytes must match");
    }

    /// `kj cas rm` refuses an object a `council_evidence` row names, and
    /// still removes one nothing references.
    #[tokio::test]
    async fn cas_rm_refuses_an_object_council_evidence_references() {
        let dispatcher = Arc::new(test_dispatcher().await);
        dispatcher.set_self_arc();
        let caller = test_caller();
        let dir = tempfile::tempdir().expect("tmpdir");
        let mut hashes = Vec::new();
        for (name, text) in [
            ("prompt.txt", "judged transcript"),
            ("free.txt", "unreferenced"),
            ("system.txt", "the policy"),
            ("reply.txt", "the reply"),
        ] {
            let src = dir.path().join(name);
            std::fs::write(&src, text).unwrap();
            let put = dispatcher.dispatch_cas(&["put".to_string(), src.to_string_lossy().into_owned()], &caller).await;
            assert!(put.is_ok(), "{put:?}");
            hashes.push(put.message().to_string());
        }
        {
            let db = dispatcher.kernel().kernel_db();
            let db = db.lock();
            let conn = db.conn_for_ledger();
            conn.execute_batch("PRAGMA foreign_keys = OFF").unwrap();
            conn.execute(
                "INSERT INTO council_evidence (decision_id, system_hash, prompt_hash, reply_hash) VALUES (X'0102', ?1, ?2, ?3)",
                [&hashes[2], &hashes[0], &hashes[3]],
            )
            .unwrap();
            conn.execute_batch("PRAGMA foreign_keys = ON").unwrap();
        }
        for kept in [0, 2, 3] {
            let refused = dispatcher.dispatch_cas(&["rm".to_string(), hashes[kept].clone()], &caller).await;
            assert!(!refused.is_ok(), "{refused:?}");
            assert!(refused.message().contains("council_evidence") && refused.message().contains("0102"), "{refused:?}");
            let got = dispatcher.dispatch_cas(&["get".to_string(), hashes[kept].clone()], &caller).await;
            assert!(got.is_ok(), "the referenced object is still there: {got:?}");
        }
        let removed = dispatcher.dispatch_cas(&["rm".to_string(), hashes[1].clone()], &caller).await;
        assert!(removed.is_ok(), "{removed:?}");
    }

    // ── Open reads, the per-character switch and the read record ────────

    use crate::kernel_db::{CasReadRoute, CasReadRow, CharacterRow};
    use kaijutsu_types::{ContextId, PrincipalId};

    /// A model character that is not a person.
    fn seed_character(d: &super::KjDispatcher, name: &str) -> PrincipalId {
        let principal_id = PrincipalId::new();
        d.kernel_db().lock().insert_character(&CharacterRow { rc_dir: Some("kohai".into()), ..character_row(principal_id, name) }).unwrap();
        principal_id
    }

    /// `principal` performing its own work in `context`.
    fn acting_as(principal: PrincipalId, context: ContextId) -> super::KjCaller {
        let mut caller = test_caller();
        caller.inv.principal_id = principal;
        caller.inv.actor_id = principal;
        caller.inv.context_id = Some(context);
        caller
    }

    fn person() -> super::KjCaller {
        acting_as(crate::kj::test_helpers::test_reviewer_principal(), ContextId::new())
    }

    async fn stored(d: &super::KjDispatcher, text: &str) -> String {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("object.bin");
        std::fs::write(&src, text).unwrap();
        let put = d.dispatch_cas(&argv(&["put", &src.to_string_lossy()]), &test_caller()).await;
        assert!(put.is_ok(), "{put:?}");
        put.message().to_string()
    }

    /// `kj cas get --out` writes a host path without the VFS, so it meets
    /// the VFS's judgment: the kernel's own state is refused to every caller,
    /// by any spelling or link; a `/config` tree is refused to a character
    /// with no grant and written by the rc lifecycle; elsewhere is written.
    /// `kj cas put` refuses to read the kernel's state or a grant file.
    ///
    /// Falsified by dropping either check from `dispatch_cas`.
    #[tokio::test]
    async fn cas_host_paths_meet_the_vfs_judgment() {
        use crate::vfs::VfsOps;
        let d = crate::kj::test_helpers::test_dispatcher_rc().await;
        let hash = stored(&d, "payload").await;
        let state = d.kernel().vfs().kernel_state();
        let data_dir = state.first().expect("the kernel records its data dir").clone();
        let config = d.kernel().vfs().real_path(std::path::Path::new("/config/kernel")).await.unwrap().unwrap();
        let rc = d.kernel().vfs().real_path(std::path::Path::new("/config/rc")).await.unwrap().unwrap();
        let elsewhere = tempfile::tempdir().unwrap();
        std::os::unix::fs::symlink(&data_dir, elsewhere.path().join("into-state")).unwrap();
        let character = seed_character(&d, "cas-out-tester");
        let mut agent = acting_as(character, ContextId::new());
        agent.privileged = false;
        let rc_lifecycle = test_caller();

        let state_spellings = [
            data_dir.join("stolen.bin"),
            data_dir.join("cas").join("..").join("stolen.bin"),
            elsewhere.path().join("into-state").join("stolen.bin"),
            data_dir.clone(),
        ];
        for caller in [&agent, &rc_lifecycle] {
            for out in &state_spellings {
                let got = d.dispatch_cas(&argv(&["get", &hash, "--out", &out.to_string_lossy()]), caller).await;
                assert!(!got.is_ok() && got.message().contains("kernel's own state"), "{out:?}: {got:?}");
            }
        }
        assert!(!data_dir.join("stolen.bin").exists());

        let in_config = config.join("dropped.toml");
        let got = d.dispatch_cas(&argv(&["get", &hash, "--out", &in_config.to_string_lossy()]), &agent).await;
        assert!(!got.is_ok() && got.message().contains("read-only for cas-out-tester"), "{got:?}");
        assert!(!in_config.exists());
        let got = d.dispatch_cas(&argv(&["get", &hash, "--out", &in_config.to_string_lossy()]), &rc_lifecycle).await;
        assert!(got.is_ok(), "the rc lifecycle writes config: {got:?}");
        let out = elsewhere.path().join("plain.bin");
        let got = d.dispatch_cas(&argv(&["get", &hash, "--out", &out.to_string_lossy()]), &agent).await;
        assert!(got.is_ok(), "outside every tree: {got:?}");

        std::fs::write(data_dir.join("secret.bin"), "kernel").unwrap();
        d.kernel().vfs().write_all(std::path::Path::new("/config/rc/kohai/config-writes.toml"), b"version = 1\n").await.unwrap();
        for source in [data_dir.join("secret.bin"), rc.join("kohai").join("config-writes.toml"), rc.join("kohai").join("AUTHORITY.toml")] {
            let put = d.dispatch_cas(&argv(&["put", &source.to_string_lossy()]), &rc_lifecycle).await;
            assert!(!put.is_ok(), "{source:?}: {put:?}");
        }
    }

    fn reads_of(d: &super::KjDispatcher, performer: PrincipalId) -> Vec<CasReadRow> {
        d.kernel_db().lock().cas_reads(Some(performer), None, 100).unwrap()
    }

    fn data(result: &super::KjResult) -> serde_json::Value {
        match result {
            super::KjResult::Ok { data: Some(data), .. } => data.clone(),
            other => panic!("expected data: {other:?}"),
        }
    }

    /// A character reads an object from a context it neither owns nor
    /// performs, and each read leaves one record naming it, the object, the
    /// route and the context.
    #[tokio::test]
    async fn cas_info_does_not_name_the_host_path() {
        let d = Arc::new(test_dispatcher().await);
        d.set_self_arc();
        let hash = stored(&d, "where it lives is the host's business").await;
        let parsed: kaijutsu_cas::ContentHash = hash.parse().unwrap();
        let on_disk = d.kernel().cas().inspect(&parsed).unwrap().unwrap().local_path.expect("a file store records its path");
        for caller in [acting_as(seed_character(&d, "reader"), ContextId::new()), person()] {
            let info = d.dispatch(&argv(&["cas", "info", &hash]), &caller).await;
            assert!(info.is_ok(), "{info:?}");
            assert!(info.message().contains(&hash) && !format!("{info:?}").contains(&on_disk), "{info:?}");
        }
    }

    #[tokio::test]
    async fn any_character_reads_objects_and_each_read_is_recorded() {
        let d = Arc::new(test_dispatcher().await);
        d.set_self_arc();
        let reader = seed_character(&d, "reader");
        let hash = stored(&d, "open to any character").await;
        let elsewhere = ContextId::new();
        let caller = acting_as(reader, elsewhere);
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("out.bin");
        for argv in [
            argv(&["cas", "get", &hash]),
            argv(&["cas", "get", &hash, "--out", &out.to_string_lossy()]),
            argv(&["cas", "info", &hash]),
            argv(&["cas", "ls"]),
        ] {
            let res = d.dispatch(&argv, &caller).await;
            assert!(res.is_ok(), "{argv:?}: {res:?}");
        }
        assert_eq!(std::fs::read(&out).unwrap(), b"open to any character");
        let reads = reads_of(&d, reader);
        let seen: Vec<_> = reads.iter().map(|r| (r.route.as_str(), r.hash.as_deref(), r.allowed)).collect();
        assert_eq!(seen, [
            (CasReadRoute::KjLs.as_str(), None, true),
            (CasReadRoute::KjInfo.as_str(), Some(hash.as_str()), true),
            (CasReadRoute::KjGet.as_str(), Some(hash.as_str()), true),
            (CasReadRoute::KjGet.as_str(), Some(hash.as_str()), true),
        ]);
        for read in &reads {
            assert_eq!((read.requester, read.performer, read.context), (reader, reader, Some(elsewhere)), "{read:?}");
        }
    }

    /// A person turns one character's reads off: that character is refused,
    /// every refusal is recorded, and turning reads back on restores them.
    #[tokio::test]
    async fn a_person_turns_a_characters_reads_off_and_refusals_are_recorded() {
        let d = Arc::new(test_dispatcher().await);
        d.set_self_arc();
        let reader = seed_character(&d, "reader");
        let other = seed_character(&d, "other");
        let hash = stored(&d, "private media").await;
        let off = d.dispatch(&argv(&["character", "set", "reader", "--no-cas"]), &person()).await;
        assert!(off.is_ok(), "{off:?}");
        let shown = d.dispatch(&argv(&["character", "show", "reader"]), &person()).await;
        assert_eq!(data(&shown)["reads_cas"], serde_json::json!(false), "{shown:?}");
        assert!(shown.message().contains("CAS reads:       no"), "{}", shown.message());

        let ctx = ContextId::new();
        for argv in [argv(&["cas", "get", &hash]), argv(&["cas", "info", &hash]), argv(&["cas", "ls"])] {
            let res = d.dispatch(&argv, &acting_as(reader, ctx)).await;
            assert!(!res.is_ok(), "{argv:?} read with reads off: {res:?}");
            assert!(res.message().contains("'reader' does not read stored objects"), "{}", res.message());
            assert!(res.message().contains("kj character set 'reader' --cas"), "{}", res.message());
        }
        let refused = reads_of(&d, reader);
        assert_eq!(refused.len(), 3, "{refused:?}");
        assert!(refused.iter().all(|r| !r.allowed && r.context == Some(ctx)), "{refused:?}");
        assert_eq!(refused[2].hash.as_deref(), Some(hash.as_str()));

        let unaffected = d.dispatch(&argv(&["cas", "get", &hash]), &acting_as(other, ctx)).await;
        assert!(unaffected.is_ok(), "another character still reads: {unaffected:?}");

        let on = d.dispatch(&argv(&["character", "set", "reader", "--cas"]), &person()).await;
        assert!(on.is_ok(), "{on:?}");
        let res = d.dispatch(&argv(&["cas", "get", &hash]), &acting_as(reader, ctx)).await;
        assert!(res.is_ok(), "{res:?}");
        assert_eq!(reads_of(&d, reader).len(), 4);
    }

    /// Only a person changes the switch; a character cannot turn its own
    /// reads back on, nor another's off.
    #[tokio::test]
    async fn only_a_person_changes_cas_reads() {
        let d = Arc::new(test_dispatcher().await);
        d.set_self_arc();
        let reader = seed_character(&d, "reader");
        seed_character(&d, "other");
        d.kernel_db().lock().set_character_reads_cas(reader, false).unwrap();
        for argv in [argv(&["character", "set", "reader", "--cas"]), argv(&["character", "set", "other", "--no-cas"])] {
            let res = d.dispatch(&argv, &acting_as(reader, ContextId::new())).await;
            assert!(!res.is_ok(), "{argv:?}: {res:?}");
            assert!(res.message().contains("only a person"), "{}", res.message());
        }
        let db = d.kernel_db().lock();
        assert_eq!(db.character_reads_cas(reader).unwrap(), Some(false));
        let other = db.get_character_by_name("other").unwrap().unwrap().principal_id;
        assert_eq!(db.character_reads_cas(other).unwrap(), Some(true));
    }

    /// `kj cas log` lists the record newest first, narrows by character and
    /// by object, and reading it records nothing.
    #[tokio::test]
    async fn cas_log_lists_reads_and_filters_by_character_and_object() {
        let d = Arc::new(test_dispatcher().await);
        d.set_self_arc();
        let reader = seed_character(&d, "reader");
        let other = seed_character(&d, "other");
        let first = stored(&d, "first").await;
        let second = stored(&d, "second").await;
        let ctx = ContextId::new();
        for (who, argv) in [
            (reader, argv(&["cas", "get", &first])),
            (reader, argv(&["cas", "info", &second])),
            (other, argv(&["cas", "get", &first])),
        ] {
            assert!(d.dispatch(&argv, &acting_as(who, ctx)).await.is_ok());
        }
        let all = d.dispatch(&argv(&["cas", "log"]), &acting_as(reader, ctx)).await;
        let rows = data(&all);
        let rows = rows.as_array().unwrap();
        assert_eq!(rows.len(), 3, "{all:?}");
        assert_eq!(rows[0]["character"], "other");
        assert_eq!(rows[0]["hash"], serde_json::json!(first));
        assert_eq!(rows[0]["route"], "kj cas get");
        assert_eq!(rows[0]["allowed"], true);
        assert_eq!(rows[0]["context"], serde_json::json!(ctx.to_hex()));
        assert_eq!(rows[0]["performer"], serde_json::json!(other.to_hex()));
        assert_eq!(rows[0]["requester"], serde_json::json!(other.to_hex()));
        assert!(rows[0]["at"].is_i64(), "{}", rows[0]);
        assert!(all.message().contains("other") && all.message().contains(&first), "{}", all.message());

        let by_reader = data(&d.dispatch(&argv(&["cas", "log", "--character", "reader"]), &person()).await);
        let by_reader = by_reader.as_array().unwrap();
        assert_eq!(by_reader.len(), 2);
        assert!(by_reader.iter().all(|r| r["character"] == "reader"), "{by_reader:?}");
        let of_first = data(&d.dispatch(&argv(&["cas", "log", "--hash", &first]), &person()).await);
        let of_first = of_first.as_array().unwrap();
        assert_eq!(of_first.iter().map(|r| r["character"].as_str().unwrap()).collect::<Vec<_>>(), ["other", "reader"]);
        let limited = data(&d.dispatch(&argv(&["cas", "log", "--limit", "1"]), &person()).await);
        assert_eq!(limited.as_array().unwrap().len(), 1);

        let nobody = d.dispatch(&argv(&["cas", "log", "--character", "nobody"]), &person()).await;
        assert!(!nobody.is_ok() && nobody.message().contains("no character named 'nobody'"), "{nobody:?}");
        let bad = d.dispatch(&argv(&["cas", "log", "--hash", "zz"]), &person()).await;
        assert!(!bad.is_ok() && bad.message().contains("invalid hash"), "{bad:?}");
        assert_eq!(d.kernel_db().lock().cas_reads(None, None, 100).unwrap().len(), 3, "reading the log records nothing");
    }

    /// A read whose record cannot be written does not happen: no bytes, no
    /// metadata, no listing.
    #[tokio::test]
    async fn a_read_that_cannot_be_recorded_does_not_happen() {
        let d = Arc::new(test_dispatcher().await);
        d.set_self_arc();
        let reader = seed_character(&d, "reader");
        let hash = stored(&d, "unrecorded").await;
        d.kernel_db().lock().conn_for_ledger().execute_batch("DROP TABLE cas_reads").unwrap();
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("out.bin");
        for argv in [
            argv(&["cas", "get", &hash, "--out", &out.to_string_lossy()]),
            argv(&["cas", "info", &hash]),
            argv(&["cas", "ls"]),
        ] {
            let res = d.dispatch(&argv, &acting_as(reader, ContextId::new())).await;
            assert!(!res.is_ok(), "{argv:?} read without a record: {res:?}");
            assert!(res.message().contains("not recorded"), "{}", res.message());
            assert!(!res.message().contains("unrecorded") && !res.message().contains("bytes"), "{}", res.message());
        }
        assert!(!out.exists(), "no bytes were written");
    }

    /// A read that writes nothing but its record is a quiet read: a caller
    /// who does not hold the named context may run it. `get --out` writes a
    /// host file and is not.
    #[test]
    fn cas_reads_are_quiet_reads() {
        use crate::kj::effect::needs_no_context_authority;
        for argv in [&["cas", "ls"][..], &["cas", "info", "h"][..], &["cas", "get", "h"][..], &["cas", "log"][..]] {
            assert!(needs_no_context_authority(&super::super::test_helpers::argv(argv)), "{argv:?}");
        }
        for argv in [&["cas", "get", "h", "--out", "/work/x"][..], &["cas", "put", "/work/x"][..], &["cas", "rm", "h"][..]] {
            assert!(!needs_no_context_authority(&super::super::test_helpers::argv(argv)), "{argv:?}");
        }
    }

    // ── Image byte sniffing (docs/issues.md, "block-tool contracts") ────
    //
    // A 1x1 real PNG and a 1x1 real JPEG (generated once via Pillow), kept
    // as raw bytes so these tests exercise the same magic-number path a
    // real upload would.
    const REAL_PNG: &[u8] = &[
        0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x48,
        0x44, 0x52, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00,
        0x00, 0x1F, 0x15, 0xC4, 0x89, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x44, 0x41, 0x54, 0x78,
        0x9C, 0x63, 0x00, 0x01, 0x00, 0x00, 0x05, 0x00, 0x01, 0x0D, 0x0A, 0x2D, 0xB4, 0x00,
        0x00, 0x00, 0x00, 0x49, 0x45, 0x4E, 0x44, 0xAE, 0x42, 0x60, 0x82,
    ];
    const REAL_JPEG: &[u8] = &[
        0xFF, 0xD8, 0xFF, 0xE0, 0x00, 0x10, 0x4A, 0x46, 0x49, 0x46, 0x00, 0x01,
        0x01, 0x00, 0x00, 0x01, 0x00, 0x01, 0x00, 0x00, 0xFF, 0xDB, 0x00, 0x43,
        0x00, 0x10, 0x0B, 0x0C, 0x0E, 0x0C, 0x0A, 0x10, 0x0E, 0x0D, 0x0E, 0x12,
        0x11, 0x10, 0x13, 0x18, 0x28, 0x1A, 0x18, 0x16, 0x16, 0x18, 0x31, 0x23,
        0x25, 0x1D, 0x28, 0x3A, 0x33, 0x3D, 0x3C, 0x39, 0x33, 0x38, 0x37, 0x40,
        0x48, 0x5C, 0x4E, 0x40, 0x44, 0x57, 0x45, 0x37, 0x38, 0x50, 0x6D, 0x51,
        0x57, 0x5F, 0x62, 0x67, 0x68, 0x67, 0x3E, 0x4D, 0x71, 0x79, 0x70, 0x64,
        0x78, 0x5C, 0x65, 0x67, 0x63, 0xFF, 0xDB, 0x00, 0x43, 0x01, 0x11, 0x12,
        0x12, 0x18, 0x15, 0x18, 0x2F, 0x1A, 0x1A, 0x2F, 0x63, 0x42, 0x38, 0x42,
        0x63, 0x63, 0x63, 0x63, 0x63, 0x63, 0x63, 0x63, 0x63, 0x63, 0x63, 0x63,
        0x63, 0x63, 0x63, 0x63, 0x63, 0x63, 0x63, 0x63, 0x63, 0x63, 0x63, 0x63,
        0x63, 0x63, 0x63, 0x63, 0x63, 0x63, 0x63, 0x63, 0x63, 0x63, 0x63, 0x63,
        0x63, 0x63, 0x63, 0x63, 0x63, 0x63, 0x63, 0x63, 0x63, 0x63, 0x63, 0x63,
        0x63, 0x63, 0xFF, 0xC0, 0x00, 0x11, 0x08, 0x00, 0x01, 0x00, 0x01, 0x03,
        0x01, 0x22, 0x00, 0x02, 0x11, 0x01, 0x03, 0x11, 0x01, 0xFF, 0xC4, 0x00,
        0x1F, 0x00, 0x00, 0x01, 0x05, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x01, 0x02, 0x03, 0x04, 0x05,
        0x06, 0x07, 0x08, 0x09, 0x0A, 0x0B, 0xFF, 0xC4, 0x00, 0xB5, 0x10, 0x00,
        0x02, 0x01, 0x03, 0x03, 0x02, 0x04, 0x03, 0x05, 0x05, 0x04, 0x04, 0x00,
        0x00, 0x01, 0x7D, 0x01, 0x02, 0x03, 0x00, 0x04, 0x11, 0x05, 0x12, 0x21,
        0x31, 0x41, 0x06, 0x13, 0x51, 0x61, 0x07, 0x22, 0x71, 0x14, 0x32, 0x81,
        0x91, 0xA1, 0x08, 0x23, 0x42, 0xB1, 0xC1, 0x15, 0x52, 0xD1, 0xF0, 0x24,
        0x33, 0x62, 0x72, 0x82, 0x09, 0x0A, 0x16, 0x17, 0x18, 0x19, 0x1A, 0x25,
        0x26, 0x27, 0x28, 0x29, 0x2A, 0x34, 0x35, 0x36, 0x37, 0x38, 0x39, 0x3A,
        0x43, 0x44, 0x45, 0x46, 0x47, 0x48, 0x49, 0x4A, 0x53, 0x54, 0x55, 0x56,
        0x57, 0x58, 0x59, 0x5A, 0x63, 0x64, 0x65, 0x66, 0x67, 0x68, 0x69, 0x6A,
        0x73, 0x74, 0x75, 0x76, 0x77, 0x78, 0x79, 0x7A, 0x83, 0x84, 0x85, 0x86,
        0x87, 0x88, 0x89, 0x8A, 0x92, 0x93, 0x94, 0x95, 0x96, 0x97, 0x98, 0x99,
        0x9A, 0xA2, 0xA3, 0xA4, 0xA5, 0xA6, 0xA7, 0xA8, 0xA9, 0xAA, 0xB2, 0xB3,
        0xB4, 0xB5, 0xB6, 0xB7, 0xB8, 0xB9, 0xBA, 0xC2, 0xC3, 0xC4, 0xC5, 0xC6,
        0xC7, 0xC8, 0xC9, 0xCA, 0xD2, 0xD3, 0xD4, 0xD5, 0xD6, 0xD7, 0xD8, 0xD9,
        0xDA, 0xE1, 0xE2, 0xE3, 0xE4, 0xE5, 0xE6, 0xE7, 0xE8, 0xE9, 0xEA, 0xF1,
        0xF2, 0xF3, 0xF4, 0xF5, 0xF6, 0xF7, 0xF8, 0xF9, 0xFA, 0xFF, 0xC4, 0x00,
        0x1F, 0x01, 0x00, 0x03, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01,
        0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x01, 0x02, 0x03, 0x04, 0x05,
        0x06, 0x07, 0x08, 0x09, 0x0A, 0x0B, 0xFF, 0xC4, 0x00, 0xB5, 0x11, 0x00,
        0x02, 0x01, 0x02, 0x04, 0x04, 0x03, 0x04, 0x07, 0x05, 0x04, 0x04, 0x00,
        0x01, 0x02, 0x77, 0x00, 0x01, 0x02, 0x03, 0x11, 0x04, 0x05, 0x21, 0x31,
        0x06, 0x12, 0x41, 0x51, 0x07, 0x61, 0x71, 0x13, 0x22, 0x32, 0x81, 0x08,
        0x14, 0x42, 0x91, 0xA1, 0xB1, 0xC1, 0x09, 0x23, 0x33, 0x52, 0xF0, 0x15,
        0x62, 0x72, 0xD1, 0x0A, 0x16, 0x24, 0x34, 0xE1, 0x25, 0xF1, 0x17, 0x18,
        0x19, 0x1A, 0x26, 0x27, 0x28, 0x29, 0x2A, 0x35, 0x36, 0x37, 0x38, 0x39,
        0x3A, 0x43, 0x44, 0x45, 0x46, 0x47, 0x48, 0x49, 0x4A, 0x53, 0x54, 0x55,
        0x56, 0x57, 0x58, 0x59, 0x5A, 0x63, 0x64, 0x65, 0x66, 0x67, 0x68, 0x69,
        0x6A, 0x73, 0x74, 0x75, 0x76, 0x77, 0x78, 0x79, 0x7A, 0x82, 0x83, 0x84,
        0x85, 0x86, 0x87, 0x88, 0x89, 0x8A, 0x92, 0x93, 0x94, 0x95, 0x96, 0x97,
        0x98, 0x99, 0x9A, 0xA2, 0xA3, 0xA4, 0xA5, 0xA6, 0xA7, 0xA8, 0xA9, 0xAA,
        0xB2, 0xB3, 0xB4, 0xB5, 0xB6, 0xB7, 0xB8, 0xB9, 0xBA, 0xC2, 0xC3, 0xC4,
        0xC5, 0xC6, 0xC7, 0xC8, 0xC9, 0xCA, 0xD2, 0xD3, 0xD4, 0xD5, 0xD6, 0xD7,
        0xD8, 0xD9, 0xDA, 0xE2, 0xE3, 0xE4, 0xE5, 0xE6, 0xE7, 0xE8, 0xE9, 0xEA,
        0xF2, 0xF3, 0xF4, 0xF5, 0xF6, 0xF7, 0xF8, 0xF9, 0xFA, 0xFF, 0xDA, 0x00,
        0x0C, 0x03, 0x01, 0x00, 0x02, 0x11, 0x03, 0x11, 0x00, 0x3F, 0x00, 0xC5,
        0xA2, 0x8A, 0x2B, 0xCB, 0x3E, 0xF0, 0xFF, 0xD9,
    ];

    #[test]
    fn sniff_image_format_recognizes_declared_formats() {
        assert_eq!(sniff_image_format(REAL_PNG), Some(SniffedImageFormat::Png));
        assert_eq!(sniff_image_format(REAL_JPEG), Some(SniffedImageFormat::Jpeg));
        assert_eq!(sniff_image_format(b"not an image at all"), None);
        assert_eq!(sniff_image_format(b""), None);
    }

    #[test]
    fn validate_image_bytes_accepts_matching_real_images() {
        assert!(validate_image_bytes("image/png", REAL_PNG).is_ok());
        assert!(validate_image_bytes("image/jpeg", REAL_JPEG).is_ok());
    }

    /// Regression (a): PNG bytes declared/named as JPEG must be refused, and
    /// the error must name both the declared and the detected type.
    #[test]
    fn validate_image_bytes_refuses_png_declared_as_jpeg() {
        let err = validate_image_bytes("image/jpeg", REAL_PNG)
            .expect_err("PNG bytes declared as JPEG must be refused");
        assert!(err.contains("image/jpeg"), "must name the declared type: {err}");
        assert!(err.contains("image/png"), "must name the detected type: {err}");
    }

    /// Regression (b): non-image bytes named as an image type must be
    /// refused, not silently accepted or re-labeled.
    #[test]
    fn validate_image_bytes_refuses_text_declared_as_png() {
        let err = validate_image_bytes("image/png", b"just some plain text, not an image")
            .expect_err("text bytes declared as PNG must be refused");
        assert!(err.contains("image/png"), "must name the declared type: {err}");
    }

    /// Regression (c): genuine PNG and JPEG bytes, correctly declared, are
    /// accepted — companion to (a)/(b) so the check isn't just refusing
    /// everything.
    #[test]
    fn validate_image_bytes_accepts_genuine_png_and_jpeg() {
        assert!(validate_image_bytes("image/png", REAL_PNG).is_ok());
        assert!(validate_image_bytes("image/jpeg", REAL_JPEG).is_ok());
    }

    /// `kj cas put` end-to-end: a file with a `.jpg` extension but real PNG
    /// bytes must be refused before anything lands in the CAS.
    #[tokio::test]
    async fn cas_put_refuses_extension_mismatched_bytes() {
        let dispatcher = Arc::new(test_dispatcher().await);
        dispatcher.set_self_arc();
        let caller = test_caller();

        let dir = tempfile::tempdir().expect("tmpdir");
        let src = dir.path().join("mislabeled.jpg");
        std::fs::write(&src, REAL_PNG).expect("write src");

        let res = dispatcher.dispatch_cas(
            &["put".to_string(), src.to_string_lossy().into_owned()],
            &caller,
        ).await;
        assert!(!res.is_ok(), "extension/bytes mismatch must be refused: {res:?}");
        assert!(res.message().contains("image/jpeg"), "msg: {}", res.message());
        assert!(res.message().contains("image/png"), "msg: {}", res.message());

        // Nothing should have landed in the CAS.
        let hash = kaijutsu_cas::ContentHash::from_data(REAL_PNG);
        assert!(
            dispatcher.kernel().cas().retrieve(&hash).unwrap().is_none(),
            "rejected bytes must not be stored"
        );
    }

    /// `kj cas put` end-to-end: text content named with an image extension
    /// must be refused.
    #[tokio::test]
    async fn cas_put_refuses_text_named_as_image() {
        let dispatcher = Arc::new(test_dispatcher().await);
        dispatcher.set_self_arc();
        let caller = test_caller();

        let dir = tempfile::tempdir().expect("tmpdir");
        let src = dir.path().join("not-a-real-image.png");
        std::fs::write(&src, b"just some plain text, not an image").expect("write src");

        let res = dispatcher.dispatch_cas(
            &["put".to_string(), src.to_string_lossy().into_owned()],
            &caller,
        ).await;
        assert!(!res.is_ok(), "text named as .png must be refused: {res:?}");
        assert!(res.message().contains("image/png"), "msg: {}", res.message());
    }

    /// `kj cas put` end-to-end: genuine PNG and JPEG files, correctly named,
    /// are accepted and land in the CAS under their declared mime.
    #[tokio::test]
    async fn cas_put_accepts_genuine_png_and_jpeg() {
        let dispatcher = Arc::new(test_dispatcher().await);
        dispatcher.set_self_arc();
        let caller = test_caller();
        let dir = tempfile::tempdir().expect("tmpdir");

        let png_src = dir.path().join("real.png");
        std::fs::write(&png_src, REAL_PNG).expect("write png");
        let res = dispatcher.dispatch_cas(
            &["put".to_string(), png_src.to_string_lossy().into_owned()],
            &caller,
        ).await;
        assert!(res.is_ok(), "genuine PNG put failed: {}", res.message());
        let hash: kaijutsu_cas::ContentHash = res.message().trim().parse().expect("valid hash");
        let info = dispatcher.kernel().cas().inspect(&hash).unwrap().expect("stored");
        assert_eq!(info.mime_type, "image/png");

        let jpeg_src = dir.path().join("real.jpg");
        std::fs::write(&jpeg_src, REAL_JPEG).expect("write jpeg");
        let res = dispatcher.dispatch_cas(
            &["put".to_string(), jpeg_src.to_string_lossy().into_owned()],
            &caller,
        ).await;
        assert!(res.is_ok(), "genuine JPEG put failed: {}", res.message());
        let hash: kaijutsu_cas::ContentHash = res.message().trim().parse().expect("valid hash");
        let info = dispatcher.kernel().cas().inspect(&hash).unwrap().expect("stored");
        assert_eq!(info.mime_type, "image/jpeg");
    }

    /// Non-image `kj cas put` traffic is untouched by the new check — an
    /// arbitrary binary blob with no image extension still round-trips.
    #[tokio::test]
    async fn cas_put_non_image_extension_is_unaffected() {
        let dispatcher = Arc::new(test_dispatcher().await);
        dispatcher.set_self_arc();
        let caller = test_caller();

        let dir = tempfile::tempdir().expect("tmpdir");
        let src = dir.path().join("blob.bin");
        std::fs::write(&src, b"arbitrary non-image bytes").expect("write src");
        let res = dispatcher.dispatch_cas(
            &["put".to_string(), src.to_string_lossy().into_owned()],
            &caller,
        ).await;
        assert!(res.is_ok(), "non-image put must be unaffected: {}", res.message());
    }

    const VALID_SMF_FMT0: &[u8] = &[
        b'M', b'T', b'h', b'd', 0, 0, 0, 6, 0, 0, 0, 1, 0x01, 0xE0, // MThd: fmt 0, 1 track, 480 ppqn
        b'M', b'T', b'r', b'k', 0, 0, 0, 12, // MTrk (12 bytes)
        0x00, 0x90, 60, 96, // Note On C4
        0x60, 0x80, 60, 0,  // Note Off C4
        0x00, 0xFF, 0x2F, 0x00, // End of track
    ];

    const VALID_SMF_FMT1: &[u8] = &[
        b'M', b'T', b'h', b'd', 0, 0, 0, 6, 0, 1, 0, 2, 0x00, 0x60, // MThd: fmt 1, 2 tracks, 96 ppqn
        b'M', b'T', b'r', b'k', 0, 0, 0, 4, 0x00, 0xFF, 0x2F, 0x00,
        b'M', b'T', b'r', b'k', 0, 0, 0, 4, 0x00, 0xFF, 0x2F, 0x00,
    ];

    #[test]
    fn validate_midi_smf_accepts_valid_smf_and_refuses_raw_or_malformed() {
        assert_eq!(mime_from_extension("take.mid"), "audio/midi");
        for (path, mime) in [("a.m4a", "audio/mp4"), ("a.OGG", "audio/ogg"), ("a.flac", "audio/flac")] {
            assert_eq!(mime_from_extension(path), mime);
        }
        assert_eq!(mime_from_extension("TAKE.MIDI"), "audio/midi");

        assert!(validate_midi_smf_bytes("audio/midi", VALID_SMF_FMT0).is_ok());
        assert!(validate_midi_smf_bytes("audio/midi", VALID_SMF_FMT1).is_ok());

        // Raw MIDI 1.0 byte stream (no MThd wrapper) must never be tagged as SMF.
        let raw_stream = [0x90u8, 60, 100, 0x80, 60, 0, 0x90, 64, 90, 0x80, 64, 0, 0xB0, 64, 127, 0xB0, 64, 0];
        let err = validate_midi_smf_bytes("audio/midi", &raw_stream)
            .expect_err("raw MIDI byte stream must be refused");
        assert!(err.contains("MThd"), "{err}");

        // Truncated header.
        assert!(validate_midi_smf_bytes("audio/midi", b"MThd\x00\x00\x00\x06").is_err());

        // Invalid SMF format (3).
        let mut bad_fmt = VALID_SMF_FMT0.to_vec();
        bad_fmt[9] = 3;
        assert!(validate_midi_smf_bytes("audio/midi", &bad_fmt).is_err());

        // Format 0 with 2 tracks is invalid.
        let mut bad_tracks = VALID_SMF_FMT0.to_vec();
        bad_tracks[11] = 2;
        assert!(validate_midi_smf_bytes("audio/midi", &bad_tracks).is_err());

        // Missing MTrk header.
        let mut missing_mtrk = VALID_SMF_FMT0.to_vec();
        missing_mtrk[14..18].copy_from_slice(b"NOPE");
        assert!(validate_midi_smf_bytes("audio/midi", &missing_mtrk).is_err());
    }

    #[tokio::test]
    async fn cas_put_accepts_valid_mid_and_midi_and_refuses_raw_or_empty() {
        let dispatcher = Arc::new(test_dispatcher().await);
        dispatcher.set_self_arc();
        let caller = test_caller();
        let dir = tempfile::tempdir().expect("tmpdir");

        // Valid .mid and .midi land in CAS as `audio/midi`.
        for (name, bytes) in [("clip.mid", VALID_SMF_FMT0), ("duet.midi", VALID_SMF_FMT1)] {
            let src = dir.path().join(name);
            std::fs::write(&src, bytes).expect("write smf");
            let res = dispatcher.dispatch_cas(
                &["put".to_string(), src.to_string_lossy().into_owned()],
                &caller,
            ).await;
            assert!(res.is_ok(), "{name} put failed: {}", res.message());
            let hash: kaijutsu_cas::ContentHash = res.message().trim().parse().expect("valid hash");
            let info = dispatcher.kernel().cas().inspect(&hash).unwrap().expect("stored");
            assert_eq!(info.mime_type, "audio/midi");
        }

        // Raw MIDI stream renamed .mid is refused and never stored.
        let raw_bytes = [0x90u8, 60, 100, 0x80, 60, 0, 0xB0, 64, 127, 0xB0, 64, 0, 0x90, 67, 90, 0x80, 67, 0];
        let raw_src = dir.path().join("raw.mid");
        std::fs::write(&raw_src, raw_bytes).expect("write raw");
        let res = dispatcher.dispatch_cas(
            &["put".to_string(), raw_src.to_string_lossy().into_owned()],
            &caller,
        ).await;
        assert!(!res.is_ok(), "raw MIDI stream must be refused: {res:?}");
        assert!(res.message().contains("audio/midi"), "msg: {}", res.message());
        let raw_hash = kaijutsu_cas::ContentHash::from_data(&raw_bytes);
        assert!(
            dispatcher.kernel().cas().retrieve(&raw_hash).unwrap().is_none(),
            "rejected raw MIDI bytes must not be stored"
        );

        // Empty .mid is refused.
        let empty_src = dir.path().join("empty.mid");
        std::fs::write(&empty_src, b"").expect("write empty");
        let res = dispatcher.dispatch_cas(
            &["put".to_string(), empty_src.to_string_lossy().into_owned()],
            &caller,
        ).await;
        assert!(!res.is_ok(), "empty .mid must be refused: {res:?}");
    }

    #[tokio::test]
    async fn cas_gc_dry_run_and_sweep_respects_pins_and_grace() {
        let d = Arc::new(test_dispatcher().await);
        d.set_self_arc();
        let op = test_caller();
        let orphan = stored(&d, "orphan-blob").await;
        let kept_put = d
            .dispatch(
                &argv(&["artifact", "put", "--text", "kept-blob", "--subject", "Kept"]),
                &op,
            )
            .await;
        assert!(kept_put.is_ok(), "{kept_put:?}");
        let kept_hash = match &kept_put {
            crate::kj::KjResult::Ok { data: Some(v), .. } => v["hash"].as_str().unwrap().to_string(),
            other => panic!("expected Ok with data: {other:?}"),
        };

        // Dry-run with --grace-secs 0 by non-owner operator+house reports count
        // WITHOUT leaking raw candidate_hashes (M5).
        let dry_non_owner = d
            .dispatch(&argv(&["cas", "gc", "--dry-run", "--grace-secs", "0"]), &op)
            .await;
        assert!(dry_non_owner.is_ok(), "{dry_non_owner:?}");
        let non_owner_data = match &dry_non_owner {
            crate::kj::KjResult::Ok { data: Some(v), .. } => v,
            other => panic!("{other:?}"),
        };
        assert_eq!(non_owner_data["dry_run"], true);
        assert_eq!(non_owner_data["candidate_count"], 1);
        assert!(
            non_owner_data.get("candidate_hashes").is_none(),
            "non-owner GC output must omit raw candidate_hashes: {non_owner_data}"
        );

        // Verified owner/host-admin dry-run (live root person + verified user key)
        // DOES include candidate_hashes.
        let mut owner_row = character_row(op.inv.principal_id, "owner-op");
        owner_row.root = true;
        d.kernel_db().lock().insert_character(&owner_row).unwrap();
        d.kernel().register_host_admin_session(op.inv.session_id);
        let dry = d
            .dispatch(&argv(&["cas", "gc", "--dry-run", "--grace-secs", "0"]), &op)
            .await;
        assert!(dry.is_ok(), "{dry:?}");
        let dry_data = match &dry {
            crate::kj::KjResult::Ok { data: Some(v), .. } => v,
            other => panic!("{other:?}"),
        };
        assert_eq!(dry_data["dry_run"], true);
        assert_eq!(dry_data["removed_objects"], 0);
        assert!(dry_data["candidate_hashes"].as_array().unwrap().iter().any(|h| h == &orphan));
        assert!(!dry_data["candidate_hashes"].as_array().unwrap().iter().any(|h| h == &kept_hash));
        assert!(d.kernel().cas().exists(&orphan.parse().unwrap()));

        // Real GC removes orphan and keeps the live artifact blob.
        let real = d
            .dispatch(&argv(&["cas", "gc", "--grace-secs", "0"]), &op)
            .await;
        assert!(real.is_ok(), "{real:?}");
        assert!(!d.kernel().cas().exists(&orphan.parse().unwrap()));
        assert!(d.kernel().cas().exists(&kept_hash.parse().unwrap()));
    }
}
