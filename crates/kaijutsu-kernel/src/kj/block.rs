//! `kj block` — read and edit kernel-sequenced blocks.

use clap::{Args, Parser, Subcommand};
use kaijutsu_cas::ContentStore;
use kaijutsu_types::{BlockKind, ContentType, Role, Status, KIND_NAMES, ROLE_NAMES, STATUS_NAMES};

use crate::block_tools::{CommitEditError, EditError, EditOp as LineEdit, commit_block_edit};
use super::effect::{Classify, Effect};
use super::refs::resolve_context_arg;
use super::{KjCaller, KjDispatcher, KjResult};

#[derive(Parser, Debug)]
#[command(
    name = "block",
    about = "Read and edit blocks in a context",
    disable_help_subcommand = true,
    no_binary_name = true
)]
pub(crate) struct BlockArgs {
    #[command(subcommand)]
    command: BlockCommand,
}

#[derive(Subcommand, Debug)]
enum EditOp {
    /// Insert text before 1-indexed line N (`1` inserts at start; `line_count + 1` appends).
    Insert {
        /// 1-indexed line to insert before (`line_count + 1` appends at end)
        #[arg(long)]
        line: u32,
        /// Text to insert. A trailing newline is added if missing.
        #[arg(long)]
        content: String,
    },
    /// Delete 1-indexed lines `start..=end` (inclusive).
    Delete {
        /// First line to delete (1-indexed, inclusive)
        #[arg(long = "start")]
        start_line: u32,
        /// Last line to delete (1-indexed, inclusive)
        #[arg(long = "end")]
        end_line: u32,
    },
    /// Replace 1-indexed lines `start..=end` (inclusive) with new content.
    /// `--expected` checks the current text in that range before writing.
    Replace {
        /// First line to replace (1-indexed, inclusive)
        #[arg(long = "start")]
        start_line: u32,
        /// Last line to replace (1-indexed, inclusive)
        #[arg(long = "end")]
        end_line: u32,
        /// Replacement content. A trailing newline is added if missing.
        #[arg(long)]
        content: String,
        /// Fail unless the current range matches this text
        #[arg(long)]
        expected: Option<String>,
    },
}

#[derive(Subcommand, Debug)]
enum BlockCommand {
    /// List blocks in a context with optional filters.
    #[command(alias = "ls")]
    List {
        /// Target context: . (default) | .parent | <label> | <hex prefix>
        #[arg(long, short = 'c')]
        context: Option<String>,
        /// Filter by kind: text|thinking|tool_call|tool_result|drift|file|error|notification|resource|trace|task
        #[arg(long)]
        kind: Option<String>,
        /// Filter by role: user|model|system|tool|asset
        #[arg(long)]
        role: Option<String>,
        /// Filter by status: pending|running|waiting|done|error|draft
        #[arg(long)]
        status: Option<String>,
        /// Filter by content type: a MIME type (e.g. text/plain, audio/wav) or plain|markdown|svg|abc|diff|media
        #[arg(long, value_name = "MIME")]
        content_type: Option<String>,
        /// Show only non-excluded blocks
        #[arg(long)]
        included: bool,
        /// Show only the newest N blocks that pass the filters, in log order
        #[arg(long, value_name = "N")]
        tail: Option<usize>,
    },
    /// Inspect a single block's metadata, including whether it is excluded.
    Inspect {
        /// Block id: context_hex_principal_hex_seq (or legacy : form)
        block_id: String,
        /// Context a short block id resolves against: . (default) | .parent
        /// | <label> | <hex prefix>. Ignored for the full form, which
        /// already names its own context.
        #[arg(long, short = 'c')]
        context: Option<String>,
    },
    /// Count blocks matching filters.
    Count {
        /// Target context: . (default) | .parent | <label> | <hex prefix>
        #[arg(long, short = 'c')]
        context: Option<String>,
        /// Filter by kind: text|thinking|tool_call|tool_result|drift|file|error|notification|resource|trace|task
        #[arg(long)]
        kind: Option<String>,
        /// Filter by role: user|model|system|tool|asset
        #[arg(long)]
        role: Option<String>,
    },
    /// Read a block's content. Shows 1-indexed line numbers by default; `--range 'start:end'` reads a 1-indexed inclusive slice.
    Read {
        /// Block id
        block_id: String,
        /// Context a short block id resolves against: . (default) | .parent
        /// | <label> | <hex prefix>. Ignored for the full form, which
        /// already names its own context.
        #[arg(long, short = 'c')]
        context: Option<String>,
        /// Suppress line numbers (default: show them)
        #[arg(long = "no-line-numbers")]
        no_line_numbers: bool,
        /// 1-indexed inclusive line range `'start:end'` (e.g. `'1:20'`, `':10'`, `'5:'`). Omit to read all.
        #[arg(long)]
        range: Option<String>,
    },
    /// Engrave an ABC block into a standalone SVG score and print it.
    /// Refuses a block that is not `text/vnd.abc`, and refuses one holding
    /// more than one tune. Nothing is stored.
    Render {
        /// Block id
        block_id: String,
        /// Context a short block id resolves against: . (default) | .parent
        /// | <label> | <hex prefix>. Ignored for the full form, which
        /// already names its own context.
        #[arg(long, short = 'c')]
        context: Option<String>,
        /// CSS color for every notation element. The default suits a dark
        /// background.
        #[arg(long, default_value = "#ffffff")]
        color: String,
        /// Distance between adjacent staff lines, in SVG units. Scales the
        /// whole score, so this is the size dial.
        #[arg(long, default_value_t = 10.0)]
        staff_spacing: f64,
        /// Blank margin around the whole score, in SVG units.
        #[arg(long, default_value_t = 20.0)]
        margin: f64,
    },
    /// Read back the blob payload of a block, following CAS references when derived. Textual payloads print to stdout; binary payloads require `--out`.
    Cat {
        /// Block id to read (mutually exclusive with `--latest`)
        block_id: Option<String>,
        /// Select the newest block whose resolved mime matches this value
        /// (timeline order), instead of naming a specific id — e.g.
        /// `--latest audio/midi` for "the rendered artifact for this turn".
        #[arg(long, conflicts_with = "block_id")]
        latest: Option<String>,
        /// Context a short block id resolves against, or that `--latest`
        /// searches: . (default) | .parent | <label> | <hex prefix>. A full
        /// block id already names its own context.
        #[arg(long, short = 'c')]
        context: Option<String>,
        /// Write the payload to this path instead of stdout
        #[arg(long)]
        out: Option<String>,
    },
    /// Read back the byte-exact original an ingest transform consumed for this block.
    Original {
        /// Block id
        block_id: String,
        /// Which ingest transform's original to read (default: ansi-strip)
        #[arg(long, default_value = kaijutsu_ansi::TRANSFORM_NAME)]
        transform: String,
        /// Write the original bytes to this path instead of stdout
        #[arg(long)]
        out: Option<String>,
    },
    /// Re-run the current ingest parser over this block's stored original and re-emit style spans.
    Reproject {
        /// Block id
        block_id: String,
    },
    /// Append text to a block.
    Append {
        /// Block id to append to
        block_id: String,
        /// Context a short block id resolves against: . (default) | .parent
        /// | <label> | <hex prefix>. Ignored for the full form, which
        /// already names its own context.
        #[arg(long, short = 'c')]
        context: Option<String>,
        /// Text to append
        #[arg(long)]
        text: String,
    },
    /// Show creation and version info for a block.
    History {
        /// Block id
        block_id: String,
        /// Context a short block id resolves against: . (default) | .parent
        /// | <label> | <hex prefix>. Ignored for the full form, which
        /// already names its own context.
        #[arg(long, short = 'c')]
        context: Option<String>,
    },
    /// Show a line-by-line diff of block content against original text.
    Diff {
        /// Block id
        block_id: String,
        /// Original text to diff against (omit for current-content view)
        #[arg(long)]
        original: Option<String>,
    },
    /// Set the status field on a block.
    Status {
        /// Block id
        block_id: String,
        /// New status: pending|running|waiting|done|error
        new_status: String,
    },
    /// Edit a block via line-based operations.
    Edit {
        /// Block id
        block_id: String,
        #[command(subcommand)]
        op: EditOp,
    },
    /// Create a Done block, authored by the invoking performer.
    Create(BlockCreateArgs),
}

#[derive(Args, Debug)]
struct BlockCreateArgs {
    /// Role: user|model|system|tool
    #[arg(long)]
    role: String,
    /// Kind: text|thinking|tool_call|tool_result|drift|file|error|notification|resource|trace
    #[arg(long)]
    kind: String,
    /// Initial text. When omitted, reads stdin in kaish; empty without input.
    #[arg(long, allow_hyphen_values = true)]
    content: Option<String>,
    /// Content MIME type. Image, audio, and video content must be a CAS hash.
    #[arg(long, default_value = "text/plain", value_parser = [
        "text/plain", "text/markdown", "image/svg+xml", "text/vnd.abc", "text/x-diff",
        "image/png", "image/jpeg", "image/webp", "image/gif", "image/avif",
        "audio/wav", "audio/mpeg", "audio/mp4", "audio/webm", "audio/ogg", "audio/flac", "video/mp4", "video/webm",
    ])]
    content_type: String,
    /// Parent block id for DAG relationship (omit for root)
    #[arg(long)]
    parent: Option<String>,
    /// Block id to insert after (for ordering)
    #[arg(long)]
    after: Option<String>,
    /// Target context: . (default) | .parent | <label> | <hex prefix>
    #[arg(long, short = 'c')]
    context: Option<String>,
    /// Make a system notification serve only the turn it precedes, such as
    /// a per-turn reminder. A model that supports it stops reading the block
    /// at the next user message; others keep it. Requires --role system
    /// --kind notification
    #[arg(long)]
    turn_scoped: bool,
    /// Store a screen-only system notification that never enters LLM
    /// hydration, such as a cold-cache tooltip. Requires --role system
    /// --kind notification
    #[arg(long)]
    ephemeral: bool,
}

impl KjDispatcher {
    pub(crate) async fn dispatch_block(&self, argv: &[String], caller: &KjCaller) -> KjResult {
        // No argv → render help (clap reports DisplayHelp from `--help`; this
        // covers bare `kj block` for parity with the old hand-rolled path).
        let parsed = match super::parse_or_help::<BlockArgs>("block", argv) {
            Ok(parsed) => parsed,
            Err(answer) => return answer,
        };
        // Block mutations are gated on the matching `builtin.block` tool cap —
        // the kj surface checks the same capability the MCP tool would, so a
        // read-only loadout can't write blocks by routing through kj. Reads
        // (list/inspect/count/read/history/diff) stay ungated.
        let block_write_tool = match &parsed.command {
            BlockCommand::Append { .. } => Some("block_append"),
            BlockCommand::Edit { .. } => Some("block_edit"),
            BlockCommand::Create(_) => Some("block_create"),
            BlockCommand::Status { .. } => Some("block_status"),
            // `reproject` rewrites a block's spans through the ordinary
            // sequenced mutation path, so it is gated exactly like the other
            // writers. The name matches the `block_reproject` MCP tool on
            // `builtin.block` — the gate itself is name-based against the
            // loadout, but keeping the two surfaces on one name is what makes
            // `kj binding allow "builtin.block:block_reproject"` mean the same
            // thing wherever it is written.
            BlockCommand::Reproject { .. } => Some("block_reproject"),
            _ => None,
        };
        if let Some(tool) = block_write_tool {
            let cap = crate::mcp::Capability::Tool {
                instance: crate::mcp::InstanceId::new("builtin.block"),
                tool: tool.to_string(),
            };
            if let Err(denied) = self.require_cap(caller, cap, "block") {
                return denied;
            }
        }
        // `--out` writes a host path without the VFS, so it meets the same
        // judgment a VFS write does (`vfs::config_writes`).
        if let BlockCommand::Cat { out: Some(out), .. } | BlockCommand::Original { out: Some(out), .. } = &parsed.command
            && let Err(e) = self.refuse_host_write(caller, out).await
        {
            return KjResult::Err(format!("kj block: --out {e}"));
        }
        match parsed.command {
            BlockCommand::List {
                context,
                kind,
                role,
                status,
                content_type,
                included,
                tail,
            } => self.block_list(
                context.as_deref(),
                kind.as_deref(),
                role.as_deref(),
                status.as_deref(),
                content_type.as_deref(),
                included,
                tail,
                caller,
            ),
            BlockCommand::Inspect {
                block_id,
                context,
            } => self.block_inspect(&block_id, context.as_deref(), caller),
            BlockCommand::Count {
                context,
                kind,
                role,
            } => self.block_count(context.as_deref(), kind.as_deref(), role.as_deref(), caller),
            BlockCommand::Read {
                block_id,
                context,
                no_line_numbers,
                range,
            } => self.block_read(
                &block_id,
                context.as_deref(),
                !no_line_numbers,
                range.as_deref(),
                caller,
            ),
            BlockCommand::Render {
                block_id,
                context,
                color,
                staff_spacing,
                margin,
            } => self.block_render(
                &block_id,
                context.as_deref(),
                &kaijutsu_abc::engrave::EngravingOptions {
                    staff_spacing,
                    margin,
                    color,
                },
                caller,
            ),
            BlockCommand::Cat {
                block_id,
                latest,
                context,
                out,
            } => self.block_cat(
                block_id.as_deref(),
                latest.as_deref(),
                context.as_deref(),
                out.as_deref(),
                caller,
            ),
            BlockCommand::Original {
                block_id,
                transform,
                out,
            } => self.block_original(&block_id, &transform, out.as_deref(), caller),
            BlockCommand::Reproject { block_id } => self.block_reproject(&block_id, caller),
            BlockCommand::Append {
                block_id,
                context,
                text,
            } => self.block_append(&block_id, context.as_deref(), &text, caller),
            BlockCommand::Edit { block_id, op } => self.block_edit(&block_id, op, caller),
            BlockCommand::Status {
                block_id,
                new_status,
            } => self.block_status(&block_id, &new_status, caller),
            BlockCommand::History { block_id, context } => {
                self.block_history(&block_id, context.as_deref(), caller)
            }
            BlockCommand::Diff {
                block_id,
                original,
            } => self.block_diff(&block_id, original.as_deref(), caller),
            BlockCommand::Create(args) => self.block_create(args, caller),
        }
    }

    /// Resolve a block id argument (`BlockId::to_key()` full key, or short
    /// `<principal8>#<seq>` resolved against `ctx_ref` or caller context). Errors
    /// loudly on ambiguity.
    pub(crate) fn resolve_block_id(
        &self,
        id_str: &str,
        ctx_ref: Option<&str>,
        caller: &KjCaller,
    ) -> Result<kaijutsu_types::BlockId, String> {
        if let Some(id) = kaijutsu_types::BlockId::from_key(id_str) {
            // A block of a private context reads as a block that is not there.
            if super::refs::gate_block_context(&self.kernel_db().lock(), caller, id.context_id).is_err() {
                return Err(format!("block not found: {id_str}"));
            }
            if self.blocks.get(id.context_id)
                .and_then(|entry| entry.doc.get_block_header(&id))
                .is_some_and(|header| header.status == Status::Draft)
            {
                return Err(format!("block not found: {id_str}"));
            }
            // A held drift's body is private to its person's user key, which
            // kj does not hold: say where to read it rather than nothing.
            if self.blocks.is_held_private_block(id.context_id, &id) {
                return Err(format!("block {id_str}: {}", crate::runtime::console_assist::HELD_KJ_NOTE));
            }
            return Ok(id);
        }

        // Quotes around the whole id mean the caller's client passed them
        // through as text (kaish strips them), so advice to quote it would
        // send the person in a circle.
        if let Some(inner) = ['\'', '"'].iter().find_map(|q| id_str.strip_prefix(*q).and_then(|rest| rest.strip_suffix(*q))) {
            return Err(format!(
                "malformed id {id_str}: its quotes reached kj, because this client passes \
                 quotes through as text; give the id without them: {inner}"
            ));
        }

        let Some((prefix, seq_str)) = id_str.split_once('#') else {
            if prefix_looks_like_a_principal_short(id_str) {
                return Err(format!(
                    "malformed id '{id_str}': a short id needs the sequence number from `kj block list`; \
                     use `kj block read '{id_str}#<seq>'`"
                ));
            }
            return Err(format!(
                "malformed id '{id_str}' (expected context_hex_principal_hex_seq, \
                 or the short '<principal8>#<seq>' form `kj block list` prints)"
            ));
        };
        let Ok(seq) = seq_str.parse::<u64>() else {
            return Err(format!(
                "malformed id '{id_str}': '{seq_str}' is not a valid sequence number"
            ));
        };
        let ctx_id = {
            let db = self.kernel_db().lock();
            resolve_context_arg(ctx_ref, caller, &db)
                .map_err(|e| format!("resolving short id '{id_str}': {e}"))?
        };
        let snapshots = self
            .blocks
            .non_draft_snapshots(ctx_id)
            .map_err(|e| format!("resolving short id '{id_str}': {e}"))?;
        let matches: Vec<kaijutsu_types::BlockId> = snapshots
            .iter()
            .filter(|b| b.id.seq == seq && b.id.principal_id.matches_short(prefix))
            .map(|b| b.id)
            .collect();
        match matches.len() {
            0 if self.blocks.block_snapshots(ctx_id).is_ok_and(|all| all.iter().any(|b| {
                b.id.seq == seq && b.id.principal_id.matches_short(prefix) && self.blocks.is_held_private_block(ctx_id, &b.id)
            })) => Err(format!("block {id_str}: {}", crate::runtime::console_assist::HELD_KJ_NOTE)),
            0 => Err(format!(
                "no block matches '{id_str}' in context {} (short ids resolve against -c/\
                 --context, defaulting to the caller's current context — pass -c to target \
                 a different one, or the full id from `--json`/the for-loop payload)",
                ctx_id.short()
            )),
            1 => Ok(matches[0]),
            _ => Err(format!(
                "ambiguous short id '{id_str}': matches {} — use the full id",
                matches
                    .iter()
                    .map(|id| id.to_key())
                    .collect::<Vec<_>>()
                    .join(", ")
            )),
        }
    }

    /// A content-free note saying how many drifts of `ctx` this listing leaves
    /// out because they are held for their person's review (`kj` holds no key
    /// to read them, so it counts and says where to open them). Only drifts
    /// still pending count: a dismissed drift is concealed too but awaits no
    /// review. `None` when none are held, or when the blocks cannot be read:
    /// the note only adds, so a read fault leaves the listing as the generic
    /// reader sees it.
    fn held_concealed_note(&self, ctx: kaijutsu_types::ContextId) -> Option<String> {
        let held = self.blocks.block_snapshots(ctx).ok()?.iter().filter(|b| b.is_held_drift()).count();
        (held > 0).then(|| format!("({held} held for review; open them in the TUI or app with your user key)"))
    }

    #[allow(clippy::too_many_arguments)]
    fn block_list(
        &self,
        ctx_ref: Option<&str>,
        kind_arg: Option<&str>,
        role_arg: Option<&str>,
        status_arg: Option<&str>,
        content_type_arg: Option<&str>,
        included: bool,
        tail: Option<usize>,
        caller: &KjCaller,
    ) -> KjResult {
        let ctx_id = {
            let db = self.kernel_db().lock();
            match resolve_context_arg(ctx_ref, caller, &db) {
                Ok(id) => id,
                Err(e) => return KjResult::Err(format!("kj block list: {e}")),
            }
        };

        let snapshots = match self.blocks.non_draft_snapshots(ctx_id) {
            Ok(s) => s,
            Err(e) => return KjResult::Err(format!("kj block list: {e}")),
        };

        let kf = match parse_filter("list", kind_arg, BlockKind::from_str, "kind", KIND_NAMES) {
            Ok(v) => v,
            Err(e) => return KjResult::Err(e),
        };
        let rf = match parse_filter("list", role_arg, Role::from_str, "role", ROLE_NAMES) {
            Ok(v) => v,
            Err(e) => return KjResult::Err(e),
        };
        let sf = match parse_filter("list", status_arg, Status::from_str, "status", STATUS_NAMES) {
            Ok(v) => v,
            Err(e) => return KjResult::Err(e),
        };
        let ctf = match parse_filter(
            "list",
            content_type_arg,
            parse_content_type_filter,
            "content-type",
            "plain|markdown|svg|abc|diff|media or <type>/<subtype>",
        ) {
            Ok(v) => v,
            Err(e) => return KjResult::Err(e),
        };
        if matches!(ctf, Some(ContentTypeFilter::Mime(_))) {
            if let Err(stop) = self.admit_mime_scan(&snapshots, caller) {
                return KjResult::Err(format!("kj block list: {stop}"));
            }
        }

        let mut filtered: Vec<_> = snapshots
            .iter()
            .filter(|b| {
                (!included || !b.excluded)
                    && kf.is_none_or(|k| b.kind == k)
                    && rf.is_none_or(|r| b.role == r)
                    && sf.is_none_or(|s| b.status == s)
                    && ctf.as_ref().is_none_or(|ct| match ct {
                        ContentTypeFilter::Kind(kind) => b.content_type == *kind,
                        ContentTypeFilter::Mime(mime) => {
                            self.block_resolved_mime(b, caller).as_deref() == Some(mime.as_str())
                        }
                    })
            })
            .collect();
        let matched = filtered.len();
        if let Some(n) = tail {
            filtered.drain(..matched.saturating_sub(n));
        }

        // For-loop iteration payload: JSON array of block id strings so
        // `for b in $(kj block list); do echo $b; done` walks ids directly.
        let id_array: serde_json::Value = serde_json::Value::Array(
            filtered
                .iter()
                .map(|b| serde_json::Value::String(b.id.to_key()))
                .collect(),
        );

        if filtered.is_empty() {
            let msg = if snapshots.is_empty() {
                "(no blocks)".to_string()
            } else if matched > 0 {
                format!("(showing the last 0 of {matched})")
            } else {
                format!("(no blocks match the filter — {} total)", snapshots.len())
            };
            let msg = match self.held_concealed_note(ctx_id) {
                Some(note) => format!("{msg}\n{note}"),
                None => msg,
            };
            return KjResult::ok_with_data(msg, id_array);
        }
        // A filter that narrows the result must say so — a short listing and
        // a filtered listing must not look identical (same disclosure rule
        // `kj roster list` follows for hidden rows).
        let mut out = if matched != snapshots.len() {
            format!("{} of {} blocks matched the filter\n", matched, snapshots.len())
        } else {
            String::new()
        };
        if filtered.len() != matched {
            out.push_str(&format!("showing the last {} of {}\n", filtered.len(), matched));
        }
        for b in &filtered {
            let mut line = format!(
                "{}  {}/{}  [{}]  {}",
                short_key(&b.id),
                b.role.as_str(),
                b.kind.as_str(),
                b.status.as_str(),
                first_line_trunc(&b.content, 60),
            );
            line.push_str(&format!("  len={}", b.content.len()));
            if let Some(parent) = b.parent_id {
                line.push_str(&format!("  parent={}", short_key(&parent)));
            }
            out.push_str(&line);
            out.push('\n');
        }
        if let Some(note) = self.held_concealed_note(ctx_id) {
            out.push_str(&note);
            out.push('\n');
        }
        KjResult::ok_with_data(out, id_array)
    }

    fn block_inspect(
        &self,
        id_str: &str,
        ctx_ref: Option<&str>,
        caller: &KjCaller,
    ) -> KjResult {
        // Round-trip with the keys `block list` emits: `BlockId::to_key()`
        // uses `_` (legacy `:` still accepted by from_key), and now also the
        // short `<principal8>#<seq>` form the plain-text table prints — see
        // `resolve_block_id`. Without this, `for b in $(kj block list); do
        // kj block inspect $b; done` would reject every iteration as
        // malformed.
        let block_id = match self.resolve_block_id(id_str, ctx_ref, caller) {
            Ok(id) => id,
            Err(e) => return KjResult::Err(format!("kj block inspect: {e}")),
        };
        let ctx_id = block_id.context_id;

        let snapshots = match self.blocks.non_draft_snapshots(ctx_id) {
            Ok(s) => s,
            Err(e) => return KjResult::Err(format!("kj block inspect: {e}")),
        };
        let block_count = snapshots.len();
        let snap = match snapshots.iter().find(|b| b.id == block_id) {
            Some(s) => s,
            None => {
                return KjResult::Err(format!(
                    "kj block inspect: block '{id_str}' not found in {}",
                    ctx_id.to_hex()
                ));
            }
        };

        // Single-record inspect: the structured payload is the same JSON
        // object that `--json` prints, so `kaish-last` exposes the full
        // record after a plain `kj block inspect <id>`.
        let record = serde_json::json!({
            "block_id": id_str,
            "context_id": ctx_id.to_hex(),
            "context_block_count": block_count,
            "author": snap.author().to_hex(),
            "tick": snap.tick.map(|tick| tick.get()),
            "track": snap.track.as_ref().map(|track| track.as_str()),
            "role": snap.role.as_str(),
            "kind": snap.kind.as_str(),
            "status": snap.status.as_str(),
            "parent_id": snap.parent_id.map(|id| id.to_key()),
            "content_length": snap.content.len(),
            "excluded": snap.excluded,
            "ephemeral": snap.ephemeral,
            "tool_name": snap.tool_name,
            "tool_call_id": snap.tool_call_id.map(|id| id.to_key()),
            "is_error": snap.is_error,
            "exit_code": snap.exit_code,
            "summary": snap.summary,
            "edge_block": snap.edge_block.map(|id| id.to_key()),
            "edge_shown": snap.edge_shown,
            "input_source": snap.input_source,
        });

        let parent = snap
            .parent_id
            .map(|i| i.to_key())
            .unwrap_or_else(|| "-".into());
        let mut out = format!(
            "id:        {}\nctx:       {}\nctx_count: {}\nrole:      {}\nkind:      {}\nstatus:    {}\nparent:    {}\ncontent:   {} chars\nexcluded:  {}\n",
            id_str,
            ctx_id.to_hex(),
            block_count,
            snap.role.as_str(),
            snap.kind.as_str(),
            snap.status.as_str(),
            parent,
            snap.content.len(),
            snap.excluded,
        );
        if snap.ephemeral {
            out.push_str("ephemeral: true\n");
        }
        if let Some(tool_name) = &snap.tool_name {
            out.push_str(&format!("tool:      {tool_name}\n"));
        }
        if let Some(tool_call_id) = snap.tool_call_id {
            out.push_str(&format!("tool_call: {}\n", tool_call_id.to_key()));
        }
        if snap.is_error {
            out.push_str("error:     true\n");
        }
        if let Some(exit_code) = snap.exit_code {
            out.push_str(&format!("exit_code: {exit_code}\n"));
        }
        if let Some(summary) = &snap.summary {
            out.push_str(&format!("summary:   {summary}\n"));
        }
        if let Some(edge_block) = snap.edge_block {
            out.push_str(&format!(
                "edge:      {}{}\n",
                edge_block.to_key(),
                match snap.edge_shown {
                    Some(shown) => format!(" ({shown} chars shown)"),
                    None => String::new(),
                }
            ));
        }
        KjResult::ok_with_data(out, record)
    }

    fn block_count(
        &self,
        ctx_ref: Option<&str>,
        kind_arg: Option<&str>,
        role_arg: Option<&str>,
        caller: &KjCaller,
    ) -> KjResult {
        let ctx_id = {
            let db = self.kernel_db().lock();
            match resolve_context_arg(ctx_ref, caller, &db) {
                Ok(id) => id,
                Err(e) => return KjResult::Err(format!("kj block count: {e}")),
            }
        };

        let snapshots = match self.blocks.non_draft_snapshots(ctx_id) {
            Ok(s) => s,
            Err(e) => return KjResult::Err(format!("kj block count: {e}")),
        };
        let kf = match parse_filter("count", kind_arg, BlockKind::from_str, "kind", KIND_NAMES) {
            Ok(v) => v,
            Err(e) => return KjResult::Err(e),
        };
        let rf = match parse_filter("count", role_arg, Role::from_str, "role", ROLE_NAMES) {
            Ok(v) => v,
            Err(e) => return KjResult::Err(e),
        };
        let n = snapshots
            .iter()
            .filter(|b| kf.is_none_or(|k| b.kind == k) && rf.is_none_or(|r| b.role == r))
            .count();
        KjResult::ok_with_data(n.to_string(), serde_json::json!(n))
    }

    /// Read a block's content. Closes the MCP `block_read` parity gap
    /// (line numbers + range filtering) — kj inspect only shows metadata,
    /// this returns the body.
    fn block_read(
        &self,
        id_str: &str,
        ctx_ref: Option<&str>,
        line_numbers: bool,
        range: Option<&str>,
        caller: &KjCaller,
    ) -> KjResult {
        let block_id = match self.resolve_block_id(id_str, ctx_ref, caller) {
            Ok(id) => id,
            Err(e) => return KjResult::Err(format!("kj block read: {e}")),
        };
        let ctx_id = block_id.context_id;

        let snapshots = match self.blocks.non_draft_snapshots(ctx_id) {
            Ok(s) => s,
            Err(e) => return KjResult::Err(format!("kj block read: {e}")),
        };
        let snap = match snapshots.iter().find(|b| b.id == block_id) {
            Some(s) => s,
            None => {
                return KjResult::Err(format!(
                    "kj block read: block '{id_str}' not found in {}",
                    ctx_id.to_hex()
                ));
            }
        };

        // Range parse: "start:end" — 1-indexed, inclusive on both ends.
        let (start, end) = match range {
            None => (1usize, usize::MAX),
            Some(spec) => match parse_range_spec(spec) {
                Ok(pair) => pair,
                Err(e) => return KjResult::Err(format!("kj block read: {e}")),
            },
        };

        let all_lines: Vec<&str> = snap.content.split('\n').collect();
        let total = all_lines.len();
        let end_clamped = end.min(total);
        if start > end_clamped {
            return KjResult::Err(format!(
                "kj block read: range start {start} > clamped end {end_clamped} (block has {total} lines)"
            ));
        }
        let slice = &all_lines[(start - 1)..end_clamped];

        let mut out = String::new();
        for (i, line) in slice.iter().enumerate() {
            if line_numbers {
                let lineno = start + i;
                out.push_str(&format!("{:>5}  {}\n", lineno, line));
            } else {
                out.push_str(line);
                out.push('\n');
            }
        }

        let record = serde_json::json!({
            "block_id": id_str,
            "context_id": ctx_id.to_hex(),
            "kind": snap.kind.as_str(),
            "role": snap.role.as_str(),
            "total_lines": total,
            "range_start": start,
            "range_end": end_clamped,
            "content_length": snap.content.len(),
        });
        KjResult::ok_with_data(out, record)
    }

    /// Engrave an ABC block to a standalone SVG score (`kj block render`).
    ///
    /// The content type must be `text/vnd.abc`. The ABC parser is generous
    /// and returns a tune for almost any input, so engraving a block that
    /// never claimed to be notation yields a staff that looks authoritative
    /// and means nothing — this refuses by declared type instead.
    ///
    /// One SVG document carries one score, so a block holding several tunes
    /// is refused by count rather than having all but the first silently
    /// dropped.
    ///
    /// The SVG is ephemeral: it is a rendering for a human's screen, and a
    /// model asked to read a few thousand path commands learns nothing the
    /// ABC source did not already say.
    fn block_render(
        &self,
        id_str: &str,
        ctx_ref: Option<&str>,
        options: &kaijutsu_abc::engrave::EngravingOptions,
        caller: &KjCaller,
    ) -> KjResult {
        let block_id = match self.resolve_block_id(id_str, ctx_ref, caller) {
            Ok(id) => id,
            Err(e) => return KjResult::Err(format!("kj block render: {e}")),
        };
        let ctx_id = block_id.context_id;

        let snapshots = match self.blocks.non_draft_snapshots(ctx_id) {
            Ok(s) => s,
            Err(e) => return KjResult::Err(format!("kj block render: {e}")),
        };
        let snap = match snapshots.iter().find(|b| b.id == block_id) {
            Some(s) => s,
            None => {
                return KjResult::Err(format!(
                    "kj block render: block '{id_str}' not found in {}",
                    ctx_id.to_hex()
                ));
            }
        };

        if snap.content_type != ContentType::Abc {
            return KjResult::Err(format!(
                "kj block render: block '{id_str}' is {}, not {}. Only ABC notation engraves to a score.",
                snap.content_type.as_mime(),
                ContentType::Abc.as_mime()
            ));
        }

        let tunes = kaijutsu_abc::parse(&snap.content).value;
        let tune = match tunes.as_slice() {
            [one] => one,
            [] => {
                return KjResult::Err(format!(
                    "kj block render: block '{id_str}' holds no tune to engrave"
                ));
            }
            many => {
                return KjResult::Err(format!(
                    "kj block render: block '{id_str}' holds {} tunes and one SVG carries one score. Put each tune in its own block.",
                    many.len()
                ));
            }
        };

        let svg = kaijutsu_abc::engrave::engrave_to_svg(tune, options);
        let record = serde_json::json!({
            "block_id": id_str,
            "context_id": ctx_id.to_hex(),
            "svg_bytes": svg.len(),
        });
        KjResult::ok_ephemeral_with_data(svg, ContentType::Svg, record)
    }

    /// The CAS hash a block's content references, if it's a CAS-ref block by
    /// the `img_block`/materialize convention (`kaijutsu-hyoushigi::materialize`,
    /// `beat.rs::materialize_committed`): `Role::Asset` + a literal content
    /// string that parses as a 32-hex [`kaijutsu_cas::ContentHash`]. Any other
    /// block's `content` IS the payload, never a pointer — this returns `None`
    /// for it even if the text happens to look hex-ish, because `Role::Asset`
    /// is the load-bearing signal, not the string shape alone.
    fn block_cas_hash(
        &self,
        snap: &kaijutsu_types::BlockSnapshot,
    ) -> Option<kaijutsu_cas::ContentHash> {
        if snap.role != Role::Asset {
            return None;
        }
        snap.content.parse::<kaijutsu_cas::ContentHash>().ok()
    }

    /// The block's "real" mime for `--latest` matching: for a CAS-ref block,
    /// the mime recorded in the CAS sidecar (the actual bytes' type: a media
    /// block's `content_type` is the generic `Media`, and a capture record's
    /// is `Plain`); for a literal-content block, the block's own declared
    /// content_type mime. `None` for a dangling CAS hash — never silently
    /// treated as a match.
    /// Admit the stored-object metadata a mime filter reads: one record per
    /// command, naming no object, as a listing does. A scan over no stored
    /// object reads nothing and records nothing.
    fn admit_mime_scan(&self, snapshots: &[kaijutsu_types::BlockSnapshot], caller: &KjCaller) -> Result<(), crate::kernel_db::CasReadStop> {
        if !snapshots.iter().any(|b| self.block_cas_hash(b).is_some()) {
            return Ok(());
        }
        let reader = self.artifact_reader(caller);
        let read = crate::kernel_db::CasRead {
            requester: reader.requester,
            performer: reader.performer,
            context: reader.context,
            hash: None,
            route: crate::kernel_db::CasReadRoute::KjBlockMime,
            owner_user_key: reader.owner_user_key,
        };
        self.kernel_db().lock().cas_read_allowed(&read)
    }

    fn block_resolved_mime(&self, snap: &kaijutsu_types::BlockSnapshot, caller: &KjCaller) -> Option<String> {
        match self.block_cas_hash(snap) {
            Some(hash) => {
                let reader = self.artifact_reader(caller);
                let allowed = self
                    .kernel_db()
                    .lock()
                    .can_read_cas_hash(hash.as_str(), &reader)
                    .unwrap_or(false);
                if !allowed {
                    return None;
                }
                self.kernel()
                    .cas()
                    .inspect(&hash)
                    .ok()
                    .flatten()
                    .map(|r| r.mime_type)
            }
            None => Some(snap.content_type.as_mime().to_string()),
        }
    }

    /// One-step blob readback (`kj block cat`). Resolves either a named block
    /// or (with `--latest <mime>`) the newest block in `context` whose
    /// resolved mime matches, in timeline order (`block_snapshots` already
    /// returns `blocks_ordered()` — document/timeline order, never the
    /// principal-major `BlockId` order). A CAS-ref block (see
    /// [`Self::block_cas_hash`]) is resolved through CAS; everything else's
    /// `content` IS the payload. Textual payloads (mime starting `text/`)
    /// print directly; binary payloads refuse to dump to the terminal and
    /// require `--out`, mirroring `kj cas get`.
    fn block_cat(
        &self,
        block_id_arg: Option<&str>,
        latest_mime: Option<&str>,
        ctx_ref: Option<&str>,
        out: Option<&str>,
        caller: &KjCaller,
    ) -> KjResult {
        let (ctx_id, snap) = match (block_id_arg, latest_mime) {
            (Some(id_str), None) => {
                let block_id = match self.resolve_block_id(id_str, ctx_ref, caller) {
                    Ok(id) => id,
                    Err(e) => return KjResult::Err(format!("kj block cat: {e}")),
                };
                let ctx_id = block_id.context_id;
                let snapshots = match self.blocks.non_draft_snapshots(ctx_id) {
                    Ok(s) => s,
                    Err(e) => return KjResult::Err(format!("kj block cat: {e}")),
                };
                let snap = match snapshots.into_iter().find(|b| b.id == block_id) {
                    Some(s) => s,
                    None => {
                        return KjResult::Err(format!(
                            "kj block cat: block '{id_str}' not found in {}",
                            ctx_id.to_hex()
                        ));
                    }
                };
                (ctx_id, snap)
            }
            (None, Some(mime)) => {
                let ctx_id = {
                    let db = self.kernel_db().lock();
                    match resolve_context_arg(ctx_ref, caller, &db) {
                        Ok(id) => id,
                        Err(e) => return KjResult::Err(format!("kj block cat --latest: {e}")),
                    }
                };
                let snapshots = match self.blocks.non_draft_snapshots(ctx_id) {
                    Ok(s) => s,
                    Err(e) => return KjResult::Err(format!("kj block cat --latest: {e}")),
                };
                if let Err(stop) = self.admit_mime_scan(&snapshots, caller) {
                    return KjResult::Err(format!("kj block cat --latest: {stop}"));
                }
                // Newest-first scan over timeline order (see doc comment);
                // stops at the first match, so a dangling-hash sibling before
                // the match is never resolved needlessly.
                let found = snapshots
                    .into_iter()
                    .rev()
                    .find(|b| self.block_resolved_mime(b, caller).as_deref() == Some(mime));
                let snap = match found {
                    Some(s) => s,
                    None => {
                        return KjResult::Err(format!(
                            "kj block cat --latest: no block with resolved mime '{mime}' in {}",
                            ctx_id.to_hex()
                        ));
                    }
                };
                (ctx_id, snap)
            }
            (Some(_), Some(_)) => {
                // Unreachable in practice — clap's `conflicts_with` rejects
                // this combination before dispatch ever calls this method.
                return KjResult::Err(
                    "kj block cat: a block id and --latest are mutually exclusive".to_string(),
                );
            }
            (None, None) => {
                return KjResult::Err(
                    "kj block cat: provide a block id, or --latest <mime> (with --context)"
                        .to_string(),
                );
            }
        };

        let cas_ref = self.block_cas_hash(&snap);
        let (bytes, mime): (Vec<u8>, String) = match &cas_ref {
            Some(hash) => {
                let hash_text = hash.to_string();
                let reader = self.artifact_reader(caller);
                let read = crate::kernel_db::CasRead {
                    requester: reader.requester,
                    performer: reader.performer,
                    context: reader.context,
                    hash: Some(&hash_text),
                    route: crate::kernel_db::CasReadRoute::KjBlockCat,
                    owner_user_key: reader.owner_user_key,
                };
                if let Err(stop) = self.kernel_db().lock().cas_read_allowed(&read) {
                    return KjResult::Err(format!("kj block cat: {stop}"));
                }
                let cas = self.kernel().cas();
                let info = match cas.inspect(hash) {
                    Ok(Some(r)) => r,
                    Ok(None) => {
                        return KjResult::Err(format!(
                            "kj block cat: block references CAS hash {hash} with no metadata \
                             (corruption — refusing to guess a mime)"
                        ));
                    }
                    Err(e) => return KjResult::Err(format!("kj block cat: {e}")),
                };
                let data = match cas.retrieve(hash) {
                    Ok(Some(d)) => d,
                    Ok(None) => {
                        return KjResult::Err(format!(
                            "kj block cat: block references CAS hash {hash} but the bytes are \
                             missing (corruption — never a dangling-hash silent skip)"
                        ));
                    }
                    Err(e) => return KjResult::Err(format!("kj block cat: {e}")),
                };
                (data, info.mime_type)
            }
            None => (
                snap.content.clone().into_bytes(),
                snap.content_type.as_mime().to_string(),
            ),
        };
        let is_text = mime.starts_with("text/");
        let block_key = snap.id.to_key();

        if let Some(out_path) = out {
            return match std::fs::write(out_path, &bytes) {
                Ok(()) => {
                    let record = serde_json::json!({
                        "block_id": block_key,
                        "context_id": ctx_id.to_hex(),
                        "cas_hash": cas_ref.as_ref().map(|h| h.to_string()),
                        "mime": mime,
                        "bytes": bytes.len(),
                        "out": out_path,
                    });
                    // Mirrors `kj cas get --out`: the write confirmation is a
                    // human status line, not content the model needs hydrated.
                    KjResult::ok_ephemeral_with_data(
                        format!("wrote {} bytes ({mime}) to {out_path}", bytes.len()),
                        ContentType::Plain,
                        record,
                    )
                }
                Err(e) => KjResult::Err(format!("kj block cat --out: {e}")),
            };
        }

        if !is_text {
            return KjResult::Err(format!(
                "kj block cat: '{block_key}' is binary ({mime}, {} bytes) — refusing to dump to \
                 the terminal; use --out <file>",
                bytes.len(),
            ));
        }

        let record = serde_json::json!({
            "block_id": block_key,
            "context_id": ctx_id.to_hex(),
            "cas_hash": cas_ref.as_ref().map(|h| h.to_string()),
            "mime": mime,
            "bytes": bytes.len(),
        });
        let text = String::from_utf8_lossy(&bytes).into_owned();
        KjResult::ok_typed_with_data(text, ContentType::from_mime(&mime), record)
    }

    /// Render provenance bytes for a terminal with escapes made visible (`␛`
    /// for ESC; debug escapes for other control chars except `\n`/`\t`). Use
    /// `--out` for byte-exact output.
    fn visible_escapes(bytes: &[u8]) -> String {
        let mut out = String::with_capacity(bytes.len() + bytes.len() / 8);
        for ch in String::from_utf8_lossy(bytes).chars() {
            match ch {
                '\x1b' => out.push('␛'),
                '\n' | '\t' => out.push(ch),
                c if c.is_control() => out.extend(c.escape_debug()),
                c => out.push(c),
            }
        }
        out
    }

    /// `kj block original` — read back the byte-exact original an ingest
    /// transform consumed for this block. Reports available transforms if a
    /// wrong transform is named; errors if provenance is missing.
    fn block_original(
        &self,
        id_str: &str,
        transform: &str,
        out: Option<&str>,
        caller: &KjCaller,
    ) -> KjResult {
        let block_id = match self.resolve_block_id(id_str, None, caller) {
            Ok(id) => id,
            Err(e) => return KjResult::Err(format!("kj block original: {e}")),
        };
        let ctx_id = block_id.context_id;

        let (found, available) = {
            let db = self.kernel_db().lock();
            let found = match db.get_block_provenance(&block_id, transform) {
                Ok(row) => row,
                Err(e) => return KjResult::Err(format!("kj block original: {e}")),
            };
            let available = match db.list_block_provenance(&block_id) {
                Ok(rows) => rows,
                Err(e) => return KjResult::Err(format!("kj block original: {e}")),
            };
            (found, available)
        };

        let (version, bytes) = match found {
            Some(row) => row,
            None if available.is_empty() => {
                return KjResult::Err(format!(
                    "kj block original: block '{id_str}' has no stored originals \
                     (nothing in this context was projected through an ingest transform, \
                     or the row was lost to a crash between the block write and the \
                     provenance write — see crates/kaijutsu-ansi/)"
                ));
            }
            None => {
                let listed = available
                    .iter()
                    .map(|(t, v, len)| format!("{t}@{v} ({len} bytes)"))
                    .collect::<Vec<_>>()
                    .join(", ");
                return KjResult::Err(format!(
                    "kj block original: block '{id_str}' has no original for transform \
                     '{transform}'; it does have: {listed}"
                ));
            }
        };

        let block_key = block_id.to_key();
        if let Some(out_path) = out {
            return match std::fs::write(out_path, &bytes) {
                Ok(()) => {
                    let record = serde_json::json!({
                        "block_id": block_key,
                        "context_id": ctx_id.to_hex(),
                        "transform": transform,
                        "version": version,
                        "bytes": bytes.len(),
                        "out": out_path,
                        "exact": true,
                    });
                    // Mirrors `kj block cat --out`: the confirmation is a human
                    // status line, not content the model needs hydrated.
                    KjResult::ok_ephemeral_with_data(
                        format!(
                            "wrote {} bytes ({transform}@{version}) to {out_path}",
                            bytes.len()
                        ),
                        ContentType::Plain,
                        record,
                    )
                }
                Err(e) => KjResult::Err(format!("kj block original --out: {e}")),
            };
        }

        let record = serde_json::json!({
            "block_id": block_key,
            "context_id": ctx_id.to_hex(),
            "transform": transform,
            "version": version,
            "bytes": bytes.len(),
            "exact": false,
        });
        let body = format!(
            "{transform}@{version}, {} bytes — ESC shown as ␛, other control bytes escaped; \
             use --out <file> for the exact bytes\n{}\n",
            bytes.len(),
            Self::visible_escapes(&bytes),
        );
        KjResult::ok_typed_with_data(body, ContentType::Plain, record)
    }

    /// `kj block reproject` — re-run the current parser over the stored
    /// original and re-emit style spans. Compares stripped text byte-for-byte
    /// against current block content first and refuses on mismatch (e.g., if
    /// edited since ingest).
    fn block_reproject(&self, id_str: &str, caller: &KjCaller) -> KjResult {
        // Only `ansi-strip` is implemented.
        let transform = kaijutsu_ansi::TRANSFORM_NAME;
        let block_id = match self.resolve_block_id(id_str, None, caller) {
            Ok(id) => id,
            Err(e) => return KjResult::Err(format!("kj block reproject: {e}")),
        };
        let ctx_id = block_id.context_id;

        let snapshots = match self.blocks.non_draft_snapshots(ctx_id) {
            Ok(s) => s,
            Err(e) => return KjResult::Err(format!("kj block reproject: {e}")),
        };
        let snap = match snapshots.into_iter().find(|b| b.id == block_id) {
            Some(s) => s,
            None => {
                return KjResult::Err(format!(
                    "kj block reproject: block '{id_str}' not found in {}",
                    ctx_id.to_hex()
                ));
            }
        };

        let stored = {
            let db = self.kernel_db().lock();
            match db.get_block_provenance(&block_id, transform) {
                Ok(row) => row,
                Err(e) => return KjResult::Err(format!("kj block reproject: {e}")),
            }
        };
        let (old_version, original) = match stored {
            Some(row) => row,
            None => {
                return KjResult::Err(format!(
                    "kj block reproject: block '{id_str}' has no stored original for \
                     transform '{transform}' — nothing to reproject from \
                     (`kj block original '{id_str}'` reports what it does have)"
                ));
            }
        };

        let (text, spans) = kaijutsu_ansi::strip(&original);
        if text != snap.content {
            return KjResult::Err(format!(
                "kj block reproject: content has diverged from the original (edited since \
                 ingest); reproject would overwrite edits. Reprojection updates styling \
                 only — refusing. (original projects to {} bytes of text, block holds {})",
                text.len(),
                snap.content.len(),
            ));
        }

        let span_count = spans.len();
        let new_version = kaijutsu_ansi::PARSER_VERSION;
        if let Err(e) = self.blocks.set_style_spans(
            ctx_id,
            &block_id,
            spans,
            Some(kaijutsu_ansi::provenance_tag()),
        ) {
            return KjResult::Err(format!("kj block reproject: {e}"));
        }

        let block_key = block_id.to_key();
        let record = serde_json::json!({
            "block_id": block_key,
            "context_id": ctx_id.to_hex(),
            "transform": transform,
            "old_version": old_version,
            "new_version": new_version,
            "spans": span_count,
            "original_bytes": original.len(),
            "content_length": snap.content.len(),
        });
        KjResult::ok_with_data(
            format!(
                "reprojected {block_key}: {span_count} spans from {} bytes \
                 ({transform} {old_version}→{new_version})\n",
                original.len()
            ),
            record,
        )
    }

    /// Append text to an existing block. Mirrors MCP `block_append`. Returns
    /// the new content length so callers can confirm the write took.
    fn block_append(
        &self,
        id_str: &str,
        ctx_ref: Option<&str>,
        text: &str,
        caller: &KjCaller,
    ) -> KjResult {
        let block_id = match self.resolve_block_id(id_str, ctx_ref, caller) {
            Ok(id) => id,
            Err(e) => return KjResult::Err(format!("kj block append: {e}")),
        };
        let ctx_id = block_id.context_id;

        // A CAS-ref Asset block's `content` is the hash, not the payload —
        // a Media block is the concrete case, but the mechanism is general
        // to any CAS-ref block (`block_cas_hash`'s convention). Appending
        // text would corrupt the reference; crashing (refusing) is preferred
        // over corrupting the hash.
        let snapshots = match self.blocks.non_draft_snapshots(ctx_id) {
            Ok(s) => s,
            Err(e) => return KjResult::Err(format!("kj block append: {e}")),
        };
        if let Some(snap) = snapshots.iter().find(|b| b.id == block_id)
            && let Some(hash) = self.block_cas_hash(snap)
        {
            return KjResult::Err(format!(
                "kj block append: '{id_str}' is a CAS-ref block (content is the hash {hash}, \
                 e.g. a Media block) — appending text would corrupt the reference; create a \
                 new block instead"
            ));
        }

        // append_text_as takes Option<PrincipalId>; pass the performer's, not
        // the requester's — a model turn's edits are authored by the actor
        // (docs/approval-identity.md, "Three identities").
        if let Err(e) =
            self.blocks
                .append_text_as(ctx_id, &block_id, text, Some(caller.inv.actor_id))
        {
            return KjResult::Err(format!("kj block append: {e}"));
        }

        // Read back to compute the new content length for the structured
        // record. Cheaper than tracking it via the append op signature.
        let snapshots = match self.blocks.non_draft_snapshots(ctx_id) {
            Ok(s) => s,
            Err(e) => return KjResult::Err(format!("kj block append: {e}")),
        };
        let new_len = snapshots
            .iter()
            .find(|b| b.id == block_id)
            .map(|s| s.content.len())
            .unwrap_or(0);

        let record = serde_json::json!({
            "block_id": id_str,
            "context_id": ctx_id.to_hex(),
            "appended_bytes": text.len(),
            "content_length": new_len,
        });
        KjResult::ok_with_data(format!("appended {} bytes (total {new_len})\n", text.len()), record)
    }

    /// Set a block's status. Mirrors MCP `block_status`. Parses the status
    /// string via `Status::from_str`, which already accepts the lenient set
    /// of synonyms (active→running, completed→done, etc.).
    fn block_status(&self, id_str: &str, new_status: &str, caller: &KjCaller) -> KjResult {
        let block_id = match self.resolve_block_id(id_str, None, caller) {
            Ok(id) => id,
            Err(e) => return KjResult::Err(format!("kj block status: {e}")),
        };
        let ctx_id = block_id.context_id;
        let status = match Status::from_str(new_status) {
            Some(s) => s,
            None => {
                return KjResult::Err(format!(
                    "kj block status: invalid status '{new_status}' \
                     (expected pending|running|waiting|done|error)"
                ));
            }
        };
        if status == Status::Draft {
            return KjResult::Err("kj block status: draft is reserved for client compose".into());
        }
        if let Err(e) = self.blocks.set_status_by(ctx_id, &block_id, status, Some(caller.inv.actor_id)) {
            return KjResult::Err(format!("kj block status: {e}"));
        }
        let record = serde_json::json!({
            "block_id": id_str,
            "context_id": ctx_id.to_hex(),
            "status": status.as_str(),
        });
        KjResult::ok_with_data(
            format!("status set to {}\n", status.as_str()),
            record,
        )
    }

    /// Edit a block with one line op, committed the way the `block_edit` tool
    /// commits.
    fn block_edit(&self, id_str: &str, op: EditOp, caller: &KjCaller) -> KjResult {
        let block_id = match self.resolve_block_id(id_str, None, caller) {
            Ok(id) => id,
            Err(e) => return KjResult::Err(format!("kj block edit: {e}")),
        };
        let ctx_id = block_id.context_id;

        let (op, op_label) = match op {
            EditOp::Insert { line, content } => (LineEdit::Insert { line, content }, "insert"),
            EditOp::Delete { start_line, end_line } => (LineEdit::Delete { start_line, end_line }, "delete"),
            EditOp::Replace { start_line, end_line, content, expected } => (
                LineEdit::Replace { start_line, end_line, content, expected_text: expected },
                "replace",
            ),
        };

        // The performer authors the edit, not the requester — same rule as
        // block_append (docs/approval-identity.md, "Three identities").
        let splice = match commit_block_edit(&self.blocks, ctx_id, &block_id, &[op], caller.inv.actor_id) {
            Ok(mut splices) => splices.remove(0),
            Err(CommitEditError::NotFound(_)) => {
                return KjResult::Err(format!(
                    "kj block edit: block '{id_str}' not found in {}",
                    ctx_id.to_hex()
                ));
            }
            Err(CommitEditError::Op { source: source @ EditError::ContentMismatch { .. }, .. }) => {
                return KjResult::Err(format!("kj block edit {op_label}: CAS mismatch — {source}"));
            }
            Err(CommitEditError::Op { source, .. }) => {
                return KjResult::Err(format!("kj block edit {op_label}: {source}"));
            }
            Err(CommitEditError::Store(e)) => return KjResult::Err(format!("kj block edit: {e}")),
        };
        let new_len = self
            .blocks
            .non_draft_snapshots(ctx_id)
            .ok()
            .and_then(|v| v.into_iter().find(|b| b.id == block_id))
            .map(|s| s.content.len())
            .unwrap_or(0);

        // Units are chars, the units of the splice.
        let inserted_chars = splice.insert.chars().count();
        let deleted_chars = splice.delete;
        let record = serde_json::json!({
            "block_id": id_str,
            "context_id": ctx_id.to_hex(),
            "op": op_label,
            "inserted_chars": inserted_chars,
            "deleted_chars": deleted_chars,
            "content_length": new_len,
        });
        KjResult::ok_with_data(
            format!("{op_label}: +{inserted_chars}/-{deleted_chars} chars (total {new_len})\n"),
            record,
        )
    }

    /// Version / creation info for a block. Mirrors MCP `block_history`.
    fn block_history(&self, id_str: &str, ctx_ref: Option<&str>, caller: &KjCaller) -> KjResult {
        let block_id = match self.resolve_block_id(id_str, ctx_ref, caller) {
            Ok(id) => id,
            Err(e) => return KjResult::Err(format!("kj block history: {e}")),
        };
        let ctx_id = block_id.context_id;

        let snapshots = match self.blocks.non_draft_snapshots(ctx_id) {
            Ok(s) => s,
            Err(e) => return KjResult::Err(format!("kj block history: {e}")),
        };
        let snap = match snapshots.iter().find(|b| b.id == block_id) {
            Some(s) => s,
            None => {
                return KjResult::Err(format!(
                    "kj block history: block '{id_str}' not found in {}",
                    ctx_id.to_hex()
                ));
            }
        };
        // `version` here is the document-level version, matching the
        // MCP block_history semantics. Single-block oplog isn't surfaced
        // by the BlockStore today; if we add it, swap this for the
        // block-specific version.
        let version = self.blocks.version(ctx_id).unwrap_or(0);
        let content_lines = snap.content.lines().count().max(1);

        let record = serde_json::json!({
            "block_id": id_str,
            "context_id": ctx_id.to_hex(),
            "created_at_ms": snap.created_at,
            "author": snap.author().to_hex(),
            "document_version": version,
            "content_lines": content_lines,
            "content_bytes": snap.content.len(),
            "status": snap.status.as_str(),
        });
        let out = format!(
            "block:   {id}\n\
             created: {created}ms (unix epoch) by {author}\n\
             version: {version} (document)\n\
             content: {lines} line{lp}, {bytes} byte{bp}\n\
             status:  {status}\n",
            id = id_str,
            created = snap.created_at,
            author = snap.author().to_hex(),
            version = version,
            lines = content_lines,
            lp = if content_lines == 1 { "" } else { "s" },
            bytes = snap.content.len(),
            bp = if snap.content.len() == 1 { "" } else { "s" },
            status = snap.status.as_str(),
        );
        KjResult::ok_with_data(out, record)
    }

    /// Unified line-by-line diff against an original. Mirrors MCP
    /// `block_diff`. Without --original, prints current content.
    fn block_diff(&self, id_str: &str, original: Option<&str>, caller: &KjCaller) -> KjResult {
        let block_id = match self.resolve_block_id(id_str, None, caller) {
            Ok(id) => id,
            Err(e) => return KjResult::Err(format!("kj block diff: {e}")),
        };
        let ctx_id = block_id.context_id;

        let snapshots = match self.blocks.non_draft_snapshots(ctx_id) {
            Ok(s) => s,
            Err(e) => return KjResult::Err(format!("kj block diff: {e}")),
        };
        let snap = match snapshots.iter().find(|b| b.id == block_id) {
            Some(s) => s,
            None => {
                return KjResult::Err(format!(
                    "kj block diff: block '{id_str}' not found in {}",
                    ctx_id.to_hex()
                ));
            }
        };
        let current = &snap.content;

        let original = match original {
            None => {
                // No original — preview current content. Useful by itself.
                let out = format!(
                    "block: {id}\n\
                     {sep}\n\
                     no original text — showing current ({lines} lines, {bytes} bytes):\n\n\
                     {content}\n",
                    id = id_str,
                    sep = "─".repeat(40),
                    lines = current.lines().count(),
                    bytes = current.len(),
                    content = current,
                );
                let record = serde_json::json!({
                    "block_id": id_str,
                    "context_id": ctx_id.to_hex(),
                    "has_original": false,
                    "current_lines": current.lines().count(),
                    "current_bytes": current.len(),
                });
                return KjResult::ok_with_data(out, record);
            }
            Some(s) => s,
        };

        let orig_lines: Vec<&str> = original.lines().collect();
        let curr_lines: Vec<&str> = current.lines().collect();
        let max_lines = orig_lines.len().max(curr_lines.len());

        let mut out = format!("diff {id_str}\n{}\n", "─".repeat(40));
        let mut added = 0usize;
        let mut removed = 0usize;
        let mut changed = 0usize;
        for i in 0..max_lines {
            match (orig_lines.get(i).copied(), curr_lines.get(i).copied()) {
                (Some(o), Some(c)) if o == c => {
                    out.push_str(&format!("  {o}\n"));
                }
                (Some(o), Some(c)) => {
                    out.push_str(&format!("- {o}\n"));
                    out.push_str(&format!("+ {c}\n"));
                    changed += 1;
                }
                (Some(o), None) => {
                    out.push_str(&format!("- {o}\n"));
                    removed += 1;
                }
                (None, Some(c)) => {
                    out.push_str(&format!("+ {c}\n"));
                    added += 1;
                }
                (None, None) => {}
            }
        }
        if added + removed + changed == 0 {
            out.push_str("(no changes)\n");
        }

        let record = serde_json::json!({
            "block_id": id_str,
            "context_id": ctx_id.to_hex(),
            "has_original": true,
            "added_lines": added,
            "removed_lines": removed,
            "changed_lines": changed,
        });
        KjResult::ok_with_data(out, record)
    }

    /// Create a Done block and return its id as text and structured data.
    fn block_create(&self, args: BlockCreateArgs, caller: &KjCaller) -> KjResult {
        let BlockCreateArgs { role, kind, content, content_type, parent, after, context, turn_scoped, ephemeral } = args;
        let ctx_id = {
            let db = self.kernel_db().lock();
            match resolve_context_arg(context.as_deref(), caller, &db) {
                Ok(id) => id,
                Err(e) => return KjResult::Err(format!("kj block create: {e}")),
            }
        };
        let role_p = match Role::from_str(&role) {
            Some(r) => r,
            None => {
                return KjResult::Err(format!(
                    "kj block create: invalid role '{role}' (expected {ROLE_NAMES})"
                ));
            }
        };
        let kind_p = match BlockKind::from_str(&kind) {
            Some(k) => k,
            None => {
                return KjResult::Err(format!(
                    "kj block create: invalid kind '{kind}' (expected {KIND_NAMES})"
                ));
            }
        };
        if turn_scoped && (role_p != Role::System || kind_p != BlockKind::Notification) {
            return KjResult::Err(format!(
                "kj block create: --turn-scoped needs --role system --kind notification, not --role {role} --kind {kind}"
            ));
        }
        if ephemeral && (role_p != Role::System || kind_p != BlockKind::Notification) {
            return KjResult::Err(format!(
                "kj block create: --ephemeral needs --role system --kind notification, not --role {role} --kind {kind}"
            ));
        }
        let parent_id = match parent.as_deref() {
            None => None,
            Some(s) => match kaijutsu_types::BlockId::from_key(s) {
                Some(id) => Some(id),
                None => {
                    return KjResult::Err(format!(
                        "kj block create: malformed --parent id '{s}'"
                    ));
                }
            },
        };
        let after_id = match after.as_deref() {
            None => None,
            Some(s) => match kaijutsu_types::BlockId::from_key(s) {
                Some(id) => Some(id),
                None => {
                    return KjResult::Err(format!("kj block create: malformed --after id '{s}'"));
                }
            },
        };

        let content_str = content.unwrap_or_default();
        let declared_content_type = ContentType::from_mime(&content_type);

        // Media content is a CAS-hash reference, never inline bytes
        // (see `BlockCreateArgs::content_type`'s doc). A caller can declare
        // any `--content-type` and point `--content` at any string; check
        // the referenced object (an image's bytes by magic number, an audio
        // or video object by its CAS-recorded type) and refuse loudly rather
        // than label something that does not match as `ContentType::Media`.
        if declared_content_type == ContentType::Media
            && let Err(e) = self.validate_image_block_content(&content_type, &content_str, caller)
        {
            return KjResult::Err(format!("kj block create: {e}"));
        }

        // The new block is authored by the performer, not the requester —
        // same rule as block_append/block_edit
        // (docs/approval-identity.md, "Three identities").
        let new_id = match self.blocks.insert_block_marked(
            ctx_id,
            parent_id.as_ref(),
            after_id.as_ref(),
            role_p,
            kind_p,
            content_str,
            Status::Done,
            declared_content_type,
            Some(caller.inv.actor_id),
            (turn_scoped || ephemeral).then(|| crate::blocks::InsertMark {
                turn_scoped,
                ephemeral,
                ..Default::default()
            }),
        ) {
            Ok(id) => id,
            Err(e) => return KjResult::Err(format!("kj block create: {e}")),
        };

        // Iteration payload is an array of the single new id, matching the
        // `list` shape so `for id in $(kj block create ...); do …; done`
        // walks the one block without needing jq.
        let key = new_id.to_key();
        KjResult::ok_with_data(
            format!("{key}\n"),
            serde_json::Value::Array(vec![serde_json::Value::String(key)]),
        )
    }

    /// Refuse `block create --content-type <media mime>` unless `content`
    /// is a CAS hash whose object is that media type. An image's bytes must
    /// sniff as that image format (header sniffing only — reads a small
    /// prefix off disk via `ContentStore::path`, never the full object). No
    /// audio or video sniffer exists, so those types are checked against the
    /// type the CAS recorded at store time.
    fn validate_image_block_content(
        &self,
        content_type: &str,
        content: &str,
        caller: &KjCaller,
    ) -> Result<(), String> {
        let hash = content.parse::<kaijutsu_cas::ContentHash>().map_err(|_| {
            format!(
                "--content-type {content_type} requires --content to be a CAS hash \
                 (32 hex chars); '{content}' is not one"
            )
        })?;
        if let Err(stop) = self.admit_cas_read(
            caller,
            Some(hash.as_str()),
            crate::kernel_db::CasReadRoute::KjBlockMime,
        ) {
            return Err(stop.to_string());
        }
        let cas = self.kernel().cas();
        if content_type.starts_with("audio/") || content_type.starts_with("video/") {
            let recorded = cas
                .inspect(&hash)
                .map_err(|e| format!("reading CAS record {hash}: {e}"))?
                .ok_or_else(|| format!("CAS hash {hash} not found — cannot verify it is {content_type}"))?;
            return if recorded.mime_type == content_type {
                Ok(())
            } else {
                Err(format!(
                    "declared type '{content_type}' but the CAS recorded '{}' for {hash}",
                    recorded.mime_type
                ))
            };
        }
        let obj_path = cas.path(&hash).ok_or_else(|| {
            format!("CAS hash {hash} not found — cannot verify it is a {content_type} image")
        })?;
        let mut header = [0u8; super::cas::SNIFF_LEN];
        let n = {
            use std::io::Read;
            std::fs::File::open(&obj_path)
                .and_then(|mut f| f.read(&mut header))
                .map_err(|e| format!("reading CAS object {hash}: {e}"))?
        };
        super::cas::validate_image_bytes(content_type, &header[..n])
            .map_err(|e| format!("{e} (CAS hash {hash})"))
    }
}

/// Parse "start:end" into (start, end), end exclusive. Either side may be
/// empty: ":10" → (0, 10), "5:" → (5, usize::MAX). Errors on missing colon,
/// non-numeric parts, or end < start.
fn parse_range_spec(spec: &str) -> Result<(usize, usize), String> {
    let (lhs, rhs) = spec
        .split_once(':')
        .ok_or_else(|| format!("range '{spec}' must contain ':' (e.g. '1:20')"))?;
    let start: usize = if lhs.is_empty() {
        1
    } else {
        lhs.parse()
            .map_err(|_| format!("range start '{lhs}' is not a positive integer"))?
    };
    if start == 0 {
        return Err("line numbers are 1-indexed (got 0)".to_string());
    }
    let end: usize = if rhs.is_empty() {
        usize::MAX
    } else {
        rhs.parse()
            .map_err(|_| format!("range end '{rhs}' is not a positive integer"))?
    };
    if end == 0 {
        return Err("line numbers are 1-indexed (got 0)".to_string());
    }
    if end < start {
        return Err(format!("range end {end} < start {start}"));
    }
    Ok((start, end))
}

/// Parse one optional `kj block list` filter.
///
/// `None` means no filter; an unparseable value is an error naming what is
/// accepted, never a silently dropped filter. Dropping it fails in the worst
/// direction — the caller gets MORE rows than it asked for, and a model
/// filtering for one kind and reasoning over an unfiltered list has no signal
/// that its filter did nothing.
fn parse_filter<T>(
    verb: &str,
    arg: Option<&str>,
    parse: impl Fn(&str) -> Option<T>,
    flag: &str,
    accepted: &str,
) -> Result<Option<T>, String> {
    match arg {
        None => Ok(None),
        Some(value) => parse(value).map(Some).ok_or_else(|| {
            format!("kj block {verb}: invalid --{flag} '{value}' (expected {accepted})")
        }),
    }
}

enum ContentTypeFilter {
    Kind(ContentType),
    Mime(String),
}

fn parse_content_type_filter(value: &str) -> Option<ContentTypeFilter> {
    match value {
        "plain" => Some(ContentTypeFilter::Kind(ContentType::Plain)),
        "markdown" => Some(ContentTypeFilter::Kind(ContentType::Markdown)),
        "svg" => Some(ContentTypeFilter::Kind(ContentType::Svg)),
        "abc" => Some(ContentTypeFilter::Kind(ContentType::Abc)),
        "diff" => Some(ContentTypeFilter::Kind(ContentType::Diff)),
        "media" => Some(ContentTypeFilter::Kind(ContentType::Media)),
        mime => {
            let (ty, sub) = mime.split_once('/')?;
            if ty.is_empty()
                || sub.is_empty()
                || sub.contains('/')
                || mime.chars().any(char::is_whitespace)
            {
                return None;
            }
            Some(ContentTypeFilter::Mime(mime.to_string()))
        }
    }
}

/// Compact block handle for `kj block list`: `principal.short()#seq`. The list
/// is scoped to one context, so the block-distinguishing part is enough — and it
/// uses the entropy-tail `short()`, never the shared UUIDv7 timestamp front.
pub(crate) fn short_key(id: &kaijutsu_types::BlockId) -> String {
    format!("{}#{}", id.principal_id.short(), id.seq)
}

/// Does this bare word look like the 8-hex `<principal8>` half of a short id?
fn prefix_looks_like_a_principal_short(word: &str) -> bool {
    word.len() == 8 && word.chars().all(|c| c.is_ascii_hexdigit())
}

fn first_line_trunc(s: &str, max: usize) -> String {
    let one_line = s.lines().next().unwrap_or("").to_string();
    if one_line.chars().count() <= max {
        one_line
    } else {
        let trunc: String = one_line.chars().take(max).collect();
        format!("{trunc}…")
    }
}

// Verb class: kj/effect.rs
impl Classify for BlockArgs {
    fn effect(&self) -> Effect {
        self.command.effect()
    }
}

impl Classify for BlockCommand {
    fn effect(&self) -> Effect {
        match self {
            BlockCommand::List { .. }
            | BlockCommand::Inspect { .. }
            | BlockCommand::Count { .. }
            | BlockCommand::Read { .. }
            | BlockCommand::Render { .. }
            | BlockCommand::History { .. }
            | BlockCommand::Diff { .. } => Effect::Read,
            // `--out <path>` writes the payload to the host filesystem;
            // with no `--out` this is a pure read of already-stored content.
            BlockCommand::Cat { out: None, .. } => Effect::Read,
            BlockCommand::Cat { out: Some(_), .. } => Effect::Write,
            BlockCommand::Original { out: None, .. } => Effect::Read,
            BlockCommand::Original { out: Some(_), .. } => Effect::Write,
            BlockCommand::Reproject { .. }
            | BlockCommand::Append { .. }
            | BlockCommand::Status { .. }
            | BlockCommand::Create(_) => Effect::Write,
            BlockCommand::Edit { op, .. } => op.effect(),
        }
    }
}

impl Classify for EditOp {
    fn effect(&self) -> Effect {
        match self {
            EditOp::Insert { .. } | EditOp::Delete { .. } | EditOp::Replace { .. } => {
                Effect::Write
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::kj::test_helpers::{insert_text_block, register_context_with_doc};
    use super::*;
    use clap::CommandFactory;
    use crate::kj::test_helpers::*;
    use kaijutsu_types::{BlockKind, ContentType, PrincipalId, Role as TypesRole, Status};

    /// Held drifts, planted as the console does: pending, awaiting the person.
    fn plant_held(d: &crate::kj::KjDispatcher, ctx: kaijutsu_types::ContextId, text: &str) {
        let source = register_context(d, None, Some(ctx), PrincipalId::new());
        d.block_store()
            .insert_held_drift_block_as(
                ctx,
                d.block_store().last_block_id(ctx).as_ref(),
                text,
                source,
                None,
                kaijutsu_types::DriftKind::Push,
                PrincipalId::new(),
            )
            .expect("insert_held_drift_block_as");
    }

    #[tokio::test]
    async fn block_list_and_count_say_how_many_held_drifts_they_leave_out() {
        const SECRET: &str = "private-words-from-the-sender";
        let d = test_dispatcher().await;
        let ctx = register_context_with_doc(&d, Some("console"), PrincipalId::new());
        let c = caller_with_context(ctx);
        insert_text_block(&d, ctx, "public one");
        for argv in [[s("block"), s("list")], [s("block"), s("count")]] {
            let none = d.dispatch(&argv, &c).await;
            assert!(!none.message().contains("held for review"), "no note without held drifts: {}", none.message());
        }
        plant_held(&d, ctx, SECRET);
        plant_held(&d, ctx, SECRET);

        let listed = d.dispatch(&[s("block"), s("list")], &c).await;
        assert!(listed.message().contains("(2 held for review; open them in the TUI or app"), "{}", listed.message());
        assert!(!listed.message().contains(SECRET), "{}", listed.message());
        match &listed {
            KjResult::Ok { data: Some(v), .. } => assert_eq!(v.as_array().map(|a| a.len()), Some(1), "ids stay the visible blocks: {v}"),
            other => panic!("{other:?}"),
        }

        // `count` stays a bare number for the scripts that read its text.
        let counted = d.dispatch(&[s("block"), s("count")], &c).await;
        assert_eq!(counted.message().trim().parse::<usize>().ok(), Some(1), "count text must be an integer: {:?}", counted.message());
        assert!(!counted.message().contains("held"), "{}", counted.message());
        match counted {
            KjResult::Ok { data: Some(v), .. } => assert_eq!(v, serde_json::json!(1)),
            other => panic!("{other:?}"),
        }

        // A listing with nothing else to show still says so.
        let only = register_context_with_doc(&d, Some("only-held"), PrincipalId::new());
        plant_held(&d, only, SECRET);
        let listed = d.dispatch(&[s("block"), s("list")], &caller_with_context(only)).await;
        assert!(listed.message().contains("(1 held for review"), "{}", listed.message());
    }

    /// The note counts drifts still awaiting review. A dismissed drift (Done,
    /// still excluded) in a console is concealed too but is not "held for review".
    #[tokio::test]
    async fn the_held_note_counts_only_drifts_pending_review() {
        const SECRET: &str = "private-words-from-the-sender";
        let d = test_dispatcher().await;
        let ctx = register_context_with_doc(&d, Some("console"), PrincipalId::new());
        d.kernel_db().lock().insert_character(&crate::kernel_db::CharacterRow {
            console_ctx: Some(ctx),
            root: true,
            ..character_row(PrincipalId::new(), "console-owner")
        }).expect("insert the console's character");
        insert_text_block(&d, ctx, "public one");
        plant_held(&d, ctx, SECRET);
        plant_held(&d, ctx, SECRET);
        let dismissed = d.block_store().block_snapshots(ctx).unwrap().into_iter().filter(|b| b.is_held_drift()).next().expect("a pending drift").id;
        d.block_store().set_status(ctx, &dismissed, Status::Done).expect("dismiss: Done and still excluded");
        let c = caller_with_context(ctx);
        let listed = d.dispatch(&[s("block"), s("list")], &c).await;
        assert!(listed.message().contains("(1 held for review"), "a dismissed drift is not held for review: {}", listed.message());
        assert!(!listed.message().contains(SECRET), "{}", listed.message());
    }

    #[tokio::test]
    async fn generic_block_commands_cannot_reach_compose_drafts() {
        let d = test_dispatcher().await;
        let principal = PrincipalId::new();
        let ctx = register_context_with_doc(&d, Some("drafts"), principal);
        let caller = caller_with_context(ctx);
        let draft = d.block_store().edit_draft(ctx, principal, 0, "unfinished-secret", 0).unwrap();
        let key = draft.to_key();
        for args in [
            vec!["block", "read", &key],
            vec!["block", "inspect", &key],
            vec!["block", "history", &key],
            vec!["block", "diff", &key],
            vec!["block", "append", &key, "replacement"],
            vec!["block", "status", &key, "done"],
        ] {
            let result = d.dispatch(&args.iter().map(|s| s.to_string()).collect::<Vec<_>>(), &caller).await;
            assert!(!result.is_ok(), "{args:?}: {}", result.message());
            assert!(!result.message().contains("unfinished-secret"));
        }
        let listed = d.dispatch(&[s("block"), s("list")], &caller).await;
        assert!(listed.is_ok(), "{}", listed.message());
        assert!(!listed.message().contains(&key));
        assert!(!listed.message().contains("unfinished-secret"));
        assert_eq!(d.block_store().draft_block(ctx, principal).unwrap().unwrap().content, "unfinished-secret");
        d.block_store().submit_draft(ctx, principal, None).unwrap();
        let read = d.dispatch(&[s("block"), s("read"), key], &caller).await;
        assert!(read.is_ok(), "{}", read.message());
        assert!(read.message().contains("unfinished-secret"));
        let demote = d.dispatch(&[s("block"), s("status"), draft.to_key(), s("draft")], &caller).await;
        assert!(!demote.is_ok(), "generic status must not create a compose draft");
        let help = d.dispatch(&[s("block"), s("status"), s("--help")], &caller).await;
        println!("{}", help.message());
        assert!(!help.message().contains("|draft"));
    }

    fn insert_abc_block(
        d: &crate::kj::KjDispatcher,
        ctx: kaijutsu_types::ContextId,
        content: &str,
    ) -> kaijutsu_types::BlockId {
        d.block_store()
            .insert_block_as(
                ctx,
                None,
                None,
                TypesRole::User,
                BlockKind::Text,
                content,
                Status::Done,
                ContentType::Abc,
                None,
            )
            .expect("insert_block_as")
    }

    const ONE_TUNE: &str = "X:1\nT:Test\nM:4/4\nL:1/8\nK:C\nCDEF GABc|\n";

    /// The `height` attribute of an SVG document's root element.
    fn svg_height(svg: &str) -> f64 {
        svg.split("height=\"")
            .nth(1)
            .and_then(|t| t.split('"').next())
            .expect("svg carries a height")
            .parse::<f64>()
            .expect("height is a number")
    }

    // ── New: block render ─────────────────────────────────────────────

    #[tokio::test]
    async fn block_render_engraves_an_abc_block_to_svg() {
        let d = test_dispatcher().await;
        let principal = PrincipalId::new();
        let ctx = register_context_with_doc(&d, Some("c"), principal);
        let bid = insert_abc_block(&d, ctx, ONE_TUNE);
        let c = caller_with_context(ctx);

        let result = d
            .dispatch(&[s("block"), s("render"), bid.to_key()], &c)
            .await;
        assert!(result.is_ok(), "render failed: {}", result.message());
        let svg = result.message();
        assert!(svg.starts_with("<svg"), "not an SVG document: {svg:.80}");
        assert!(svg.contains("</svg>"), "unterminated SVG");
        // A staff is five lines; anything less means we shipped an empty
        // document and called it a score.
        assert!(
            svg.matches("<line").count() >= 5,
            "expected at least five staff lines, got {}",
            svg.matches("<line").count()
        );
    }

    /// The SVG is for a screen, not for a model's context, and it must be
    /// declared as SVG so a client renders it instead of printing markup.
    #[tokio::test]
    async fn block_render_output_is_ephemeral_svg() {
        let d = test_dispatcher().await;
        let principal = PrincipalId::new();
        let ctx = register_context_with_doc(&d, Some("c"), principal);
        let bid = insert_abc_block(&d, ctx, ONE_TUNE);
        let c = caller_with_context(ctx);

        let result = d
            .dispatch(&[s("block"), s("render"), bid.to_key()], &c)
            .await;
        match result {
            KjResult::Ok {
                content_type,
                ephemeral,
                data: Some(data),
                message,
            } => {
                assert_eq!(content_type, ContentType::Svg);
                assert!(ephemeral, "an SVG blob must not enter LLM context");
                assert_eq!(
                    data["svg_bytes"].as_u64(),
                    Some(message.len() as u64),
                    "svg_bytes must describe the payload actually returned"
                );
            }
            other => panic!("expected Ok with data, got {other:?}"),
        }
    }

    /// The ABC parser is generous enough to return a tune for prose, so the
    /// declared content type is the only honest guard.
    #[tokio::test]
    async fn block_render_refuses_a_non_abc_block() {
        let d = test_dispatcher().await;
        let principal = PrincipalId::new();
        let ctx = register_context_with_doc(&d, Some("c"), principal);
        let bid = insert_text_block(&d, ctx, ONE_TUNE);
        let c = caller_with_context(ctx);

        let result = d
            .dispatch(&[s("block"), s("render"), bid.to_key()], &c)
            .await;
        assert!(!result.is_ok(), "plain-text block should not engrave");
        let msg = result.message();
        assert!(
            msg.contains("text/plain") && msg.contains("text/vnd.abc"),
            "error must name both the actual and the required type: {msg}"
        );
    }

    /// One SVG document carries one score. Rendering the first of several
    /// tunes would drop the rest without saying so.
    #[tokio::test]
    async fn block_render_refuses_a_block_holding_two_tunes() {
        let d = test_dispatcher().await;
        let principal = PrincipalId::new();
        let ctx = register_context_with_doc(&d, Some("c"), principal);
        let two = format!("{ONE_TUNE}\nX:2\nT:Second\nM:4/4\nL:1/8\nK:G\nGABc|\n");
        let bid = insert_abc_block(&d, ctx, &two);
        let c = caller_with_context(ctx);

        let result = d
            .dispatch(&[s("block"), s("render"), bid.to_key()], &c)
            .await;
        assert!(!result.is_ok(), "two tunes should not engrave to one SVG");
        assert!(
            result.message().contains("2 tunes"),
            "error must name the count: {}",
            result.message()
        );
    }

    #[tokio::test]
    async fn block_render_forwards_the_color_flag() {
        let d = test_dispatcher().await;
        let principal = PrincipalId::new();
        let ctx = register_context_with_doc(&d, Some("c"), principal);
        let bid = insert_abc_block(&d, ctx, ONE_TUNE);
        let c = caller_with_context(ctx);

        let result = d
            .dispatch(
                &[
                    s("block"),
                    s("render"),
                    bid.to_key(),
                    s("--color"),
                    s("#ff0000"),
                ],
                &c,
            )
            .await;
        assert!(result.is_ok(), "render failed: {}", result.message());
        assert!(
            result.message().contains("#ff0000"),
            "--color never reached the engraver"
        );
        assert!(
            !result.message().contains("#ffffff"),
            "default color leaked past the override"
        );
    }

    /// `staff_spacing` is the size dial, so a bigger value must produce a
    /// bigger score — this is what a caller sizing to terminal cells relies
    /// on.
    #[tokio::test]
    async fn block_render_staff_spacing_scales_the_score() {
        let d = test_dispatcher().await;
        let principal = PrincipalId::new();
        let ctx = register_context_with_doc(&d, Some("c"), principal);
        let bid = insert_abc_block(&d, ctx, ONE_TUNE);
        let c = caller_with_context(ctx);

        let mut heights = Vec::new();
        for spacing in ["10", "20"] {
            let r = d
                .dispatch(
                    &[
                        s("block"),
                        s("render"),
                        bid.to_key(),
                        s("--staff-spacing"),
                        s(spacing),
                    ],
                    &c,
                )
                .await;
            assert!(r.is_ok(), "render failed: {}", r.message());
            heights.push(svg_height(r.message()));
        }
        let (small, large) = (heights[0], heights[1]);
        assert!(
            large > small,
            "doubling staff spacing did not grow the score: {small} → {large}"
        );
    }

    /// The clap defaults are written as literals because `default_value_t`
    /// cannot call a non-const function. This pins them to the engraver's
    /// own defaults so the two cannot drift apart unnoticed.
    #[test]
    fn block_render_defaults_match_the_engraver() {
        let engraver = kaijutsu_abc::engrave::EngravingOptions::default();
        let cmd = BlockArgs::command();
        let render = cmd
            .get_subcommands()
            .find(|c| c.get_name() == "render")
            .expect("render subcommand");
        let default_of = |name: &str| {
            render
                .get_arguments()
                .find(|a| a.get_id() == name)
                .expect("argument exists")
                .get_default_values()
                .first()
                .expect("argument has a default")
                .to_string_lossy()
                .into_owned()
        };
        assert_eq!(default_of("color"), engraver.color);
        assert_eq!(
            default_of("staff_spacing").parse::<f64>().unwrap(),
            engraver.staff_spacing
        );
        assert_eq!(
            default_of("margin").parse::<f64>().unwrap(),
            engraver.margin
        );
    }

    // ── Existing behavior preserved ───────────────────────────────────

    #[tokio::test]
    async fn block_list_empty_context() {
        let d = test_dispatcher().await;
        let principal = PrincipalId::new();
        let ctx = register_context_with_doc(&d, Some("c"), principal);
        let c = caller_with_context(ctx);

        let result = d.dispatch(&[s("block"), s("list")], &c).await;
        assert!(result.is_ok(), "list failed: {}", result.message());
        assert_eq!(result.message(), "(no blocks)");
        match result {
            KjResult::Ok { data: Some(v), .. } => {
                assert_eq!(v.as_array().map(|a| a.len()), Some(0));
            }
            other => panic!("expected Ok with data, got {other:?}"),
        }
    }

    /// `parent`/`len` used to ride only the (now-deleted) `--json` envelope's
    /// row objects; they show in the human listing now, same trailing-suffix
    /// style as roster's `×N`.
    #[tokio::test]
    async fn block_list_shows_parent_and_length_in_human_output() {
        let d = test_dispatcher().await;
        let principal = PrincipalId::new();
        let ctx = register_context_with_doc(&d, Some("c"), principal);
        let c = caller_with_context(ctx);

        let parent = insert_text_block(&d, ctx, "root");
        d.block_store()
            .insert_block_as(
                ctx,
                Some(&parent),
                None,
                TypesRole::User,
                BlockKind::Text,
                "child text",
                Status::Done,
                ContentType::Plain,
                None,
            )
            .expect("insert_block_as");

        let result = d.dispatch(&[s("block"), s("list")], &c).await;
        assert!(result.is_ok(), "list failed: {}", result.message());
        let message = result.message();
        assert!(
            message.contains(&format!("parent={}", super::short_key(&parent))),
            "child row must name its parent: {message}"
        );
        assert!(
            message.contains("len=10"),
            "child row must show its content length (10 for 'child text'): {message}"
        );
        assert!(
            message.contains(&format!("len={}", "root".len())),
            "root row must show its content length too: {message}"
        );
    }

    /// A filter that narrows the result must say so — a short listing and a
    /// filtered listing must not look identical (same disclosure rule
    /// `kj roster list` follows for hidden rows). `total` used to ride only
    /// the deleted `--json` envelope.
    #[tokio::test]
    async fn block_list_shows_total_when_a_filter_narrows_the_result() {
        let d = test_dispatcher().await;
        let principal = PrincipalId::new();
        let ctx = register_context_with_doc(&d, Some("c"), principal);
        let c = caller_with_context(ctx);
        insert_text_block(&d, ctx, "one");
        d.blocks
            .insert_block_as(
                ctx,
                None,
                None,
                TypesRole::User,
                BlockKind::Thinking,
                "two",
                Status::Done,
                ContentType::Plain,
                None,
            )
            .expect("insert_block_as");

        let result = d
            .dispatch(&[s("block"), s("list"), s("--kind"), s("text")], &c)
            .await;
        assert!(result.is_ok(), "{}", result.message());
        assert!(
            result.message().contains("1 of 2"),
            "a narrowed listing must disclose the unfiltered total: {}",
            result.message()
        );
    }

    #[tokio::test]
    async fn block_list_tail_shows_the_newest_matches_and_says_so() {
        let d = test_dispatcher().await;
        let principal = PrincipalId::new();
        let ctx = register_context_with_doc(&d, Some("c"), principal);
        let c = caller_with_context(ctx);
        for text in ["first", "second", "third"] {
            insert_text_block(&d, ctx, text);
        }

        let result = d.dispatch(&[s("block"), s("list"), s("--tail"), s("2")], &c).await;
        assert!(result.is_ok(), "{}", result.message());
        let message = result.message();
        assert!(!message.contains("first"), "the oldest block is past the tail: {message}");
        assert!(message.contains("second") && message.contains("third"), "{message}");
        assert!(message.find("second") < message.find("third"), "the tail keeps log order: {message}");
        assert!(message.contains("last 2 of 3"), "a tail must disclose what it left out: {message}");

        let result = d.dispatch(&[s("block"), s("list"), s("--tail"), s("0")], &c).await;
        assert!(result.message().contains("last 0 of 3"), "an empty tail is not a filter miss: {}", result.message());
    }

    #[tokio::test]
    async fn block_count_empty_context() {
        let d = test_dispatcher().await;
        let principal = PrincipalId::new();
        let ctx = register_context_with_doc(&d, Some("c"), principal);
        let c = caller_with_context(ctx);

        let result = d.dispatch(&[s("block"), s("count")], &c).await;
        assert!(result.is_ok(), "count failed: {}", result.message());
        assert_eq!(result.message().trim(), "0");
    }

    #[tokio::test]
    async fn block_list_unknown_subcommand_errors() {
        let d = test_dispatcher().await;
        let principal = PrincipalId::new();
        let ctx = register_context(&d, Some("c"), None, principal);
        let c = caller_with_context(ctx);

        let result = d.dispatch(&[s("block"), s("nonsense")], &c).await;
        assert!(!result.is_ok());
        // clap reports `unrecognized subcommand` (or similar) for the unknown
        // verb; the legacy hand-rolled path said `unknown subcommand`. Both
        // messages mention the bad input — that's the testable contract.
        assert!(
            result.message().contains("nonsense"),
            "expected error to mention 'nonsense', got: {}",
            result.message()
        );
    }

    #[tokio::test]
    async fn block_inspect_missing_id_errors() {
        let d = test_dispatcher().await;
        let principal = PrincipalId::new();
        let ctx = register_context(&d, Some("c"), None, principal);
        let c = caller_with_context(ctx);

        let result = d.dispatch(&[s("block"), s("inspect")], &c).await;
        assert!(!result.is_ok());
        // clap's missing-required-arg message names the missing argument.
        assert!(
            result.message().to_lowercase().contains("block_id")
                || result.message().to_lowercase().contains("required"),
            "expected error about missing required block_id, got: {}",
            result.message()
        );
    }

    #[tokio::test]
    async fn block_inspect_malformed_id_errors() {
        let d = test_dispatcher().await;
        let principal = PrincipalId::new();
        let ctx = register_context(&d, Some("c"), None, principal);
        let c = caller_with_context(ctx);

        let result = d
            .dispatch(&[s("block"), s("inspect"), s("not-a-real-id")], &c)
            .await;
        assert!(!result.is_ok());
        assert!(result.message().contains("malformed"));
    }

    #[tokio::test]
    async fn block_inspect_accepts_short_id_from_list() {
        let d = test_dispatcher().await;
        let principal = PrincipalId::new();
        let ctx = register_context_with_doc(&d, Some("c"), principal);
        let bid = insert_text_block(&d, ctx, "x");
        let c = caller_with_context(ctx);

        let short = super::short_key(&bid);
        let result = d
            .dispatch(&[s("block"), s("inspect"), s(&short)], &c)
            .await;
        assert!(
            result.is_ok(),
            "short id '{short}' rejected: {}",
            result.message()
        );
    }

    /// `-c`/`--context` lets `inspect` resolve a short id against a context
    /// other than the caller's own — the same `-c` `block list`/`block cat
    /// --latest` already take.
    #[tokio::test]
    async fn block_inspect_dash_c_resolves_against_other_context() {
        let d = test_dispatcher().await;
        let principal = PrincipalId::new();
        let ctx_a = register_context_with_doc(&d, Some("ctx-a"), principal);
        let ctx_b = register_context_with_doc(&d, Some("ctx-b"), principal);
        let bid = insert_text_block(&d, ctx_b, "in b");
        let c = caller_with_context(ctx_a);

        let short = super::short_key(&bid);
        let result = d
            .dispatch(
                &[s("block"), s("inspect"), s(&short), s("-c"), s("ctx-b")],
                &c,
            )
            .await;
        assert!(
            result.is_ok(),
            "inspect with -c into another context failed: {}",
            result.message()
        );
        match result {
            crate::kj::KjResult::Ok { data: Some(v), .. } => {
                assert_eq!(v["context_id"], ctx_b.to_hex());
            }
            other => panic!("expected Ok with data, got {other:?}"),
        }
    }

    /// A promoted draft's edge shows in both the JSON record and the
    /// plain-text format; a block with no edge prints neither the key's
    /// value nor the `edge:` line.
    #[tokio::test]
    async fn block_inspect_shows_the_edge_only_when_present() {
        let d = test_dispatcher().await;
        let principal = PrincipalId::new();
        let ctx = register_context_with_doc(&d, Some("c"), principal);
        let c = caller_with_context(ctx);

        let edge_target = insert_text_block(&d, ctx, "earlier reply");

        d.block_store()
            .edit_draft(ctx, principal, 0, "reply to that", 0)
            .expect("edit_draft");
        let (with_edge, _) = d
            .block_store()
            .submit_draft(
                ctx,
                principal,
                Some(kaijutsu_types::InputEdge { block: edge_target, shown: Some(9) }),
            )
            .expect("submit_draft with edge");

        let short = super::short_key(&with_edge);
        let result = d
            .dispatch(&[s("block"), s("inspect"), s(&short)], &c)
            .await;
        match result {
            crate::kj::KjResult::Ok { data: Some(v), .. } => {
                assert_eq!(v["edge_block"], edge_target.to_key());
                assert_eq!(v["edge_shown"], 9);
            }
            other => panic!("expected Ok with data, got {other:?}"),
        }

        let plain = d.dispatch(&[s("block"), s("inspect"), s(&short)], &c).await;
        assert!(
            plain.message().contains(&format!(
                "edge:      {} (9 chars shown)",
                edge_target.to_key()
            )),
            "expected an edge line naming the target block, got: {}",
            plain.message()
        );

        // A block with no edge shows neither.
        d.block_store()
            .edit_draft(ctx, principal, 0, "no edge here", 0)
            .expect("edit_draft");
        let (no_edge, _) = d
            .block_store()
            .submit_draft(ctx, principal, None)
            .expect("submit_draft without edge");
        let short_no_edge = super::short_key(&no_edge);

        let result = d
            .dispatch(&[s("block"), s("inspect"), s(&short_no_edge)], &c)
            .await;
        match result {
            crate::kj::KjResult::Ok { data: Some(v), .. } => {
                assert!(v["edge_block"].is_null());
                assert!(v["edge_shown"].is_null());
            }
            other => panic!("expected Ok with data, got {other:?}"),
        }
        let plain = d
            .dispatch(&[s("block"), s("inspect"), s(&short_no_edge)], &c)
            .await;
        assert!(
            !plain.message().contains("edge:"),
            "a block with no edge must not print an edge line, got: {}",
            plain.message()
        );
    }

    /// `tool_name` used to ride only the (now-deleted) `--json` envelope's
    /// record; it shows in the human `inspect` output now, alongside
    /// `id`/`ctx`/etc.
    #[tokio::test]
    async fn block_inspect_shows_tool_name_in_human_output() {
        let d = test_dispatcher().await;
        let principal = PrincipalId::new();
        let ctx = register_context_with_doc(&d, Some("c"), principal);
        let c = caller_with_context(ctx);

        let call_id = d
            .blocks
            .insert_tool_call(ctx, None, None, "kj cas ls", serde_json::json!({}), None)
            .expect("insert_tool_call");

        let short = super::short_key(&call_id);
        let result = d.dispatch(&[s("block"), s("inspect"), s(&short)], &c).await;
        assert!(result.is_ok(), "{}", result.message());
        assert!(
            result.message().contains("tool:      kj cas ls"),
            "got: {}",
            result.message()
        );
    }

    /// Whether a block is excluded decides what a fork, a turn, and a council
    /// read; inspect states it either way, and names ephemeral blocks.
    #[tokio::test]
    async fn block_inspect_states_whether_the_block_is_excluded() {
        let d = test_dispatcher().await;
        let principal = PrincipalId::new();
        let ctx = register_context_with_doc(&d, Some("c"), principal);
        let c = caller_with_context(ctx);
        let id = d.blocks
            .insert_tool_call(ctx, None, None, "kj cas ls", serde_json::json!({}), None)
            .expect("insert_tool_call");
        let short = super::short_key(&id);
        let data = |r: &crate::kj::KjResult| match r {
            crate::kj::KjResult::Ok { data: Some(v), .. } => v.clone(),
            other => panic!("inspect returns its record: {}", other.message()),
        };

        let shown = d.dispatch(&[s("block"), s("inspect"), s(&short)], &c).await;
        assert!(shown.message().contains("excluded:  false\n"), "got: {}", shown.message());
        assert!(!shown.message().contains("ephemeral:"), "got: {}", shown.message());
        assert_eq!(data(&shown)["excluded"], false);

        d.blocks.set_excluded(ctx, &id, true).unwrap();
        let excluded = d.dispatch(&[s("block"), s("inspect"), s(&short)], &c).await;
        assert!(excluded.message().contains("excluded:  true\n"), "got: {}", excluded.message());
        assert_eq!(data(&excluded)["excluded"], true);
        assert_eq!(data(&excluded)["ephemeral"], false);
    }

    /// `tool_call_id`/`exit_code`/`is_error`/`summary` used to ride only the
    /// (now-deleted) `--json` envelope's record; they show in the human
    /// `inspect` output now, alongside `id`/`ctx`/etc.
    #[tokio::test]
    async fn block_inspect_shows_result_metadata_in_human_output() {
        let d = test_dispatcher().await;
        let principal = PrincipalId::new();
        let ctx = register_context_with_doc(&d, Some("c"), principal);
        let c = caller_with_context(ctx);

        let call_id = d
            .blocks
            .insert_tool_call(ctx, None, None, "kj cas ls", serde_json::json!({}), None)
            .expect("insert_tool_call");
        let result_id = d
            .blocks
            .insert_tool_result(ctx, &call_id, Some(&call_id), "boom", true, Some(1), None)
            .expect("insert_tool_result");
        d.blocks
            .set_summary(ctx, &result_id, "failed to list".to_string())
            .expect("set_summary");

        let short = super::short_key(&result_id);
        let result = d.dispatch(&[s("block"), s("inspect"), s(&short)], &c).await;
        assert!(result.is_ok(), "{}", result.message());
        let message = result.message();
        assert!(
            message.contains(&format!("tool_call: {}", call_id.to_key())),
            "got: {message}"
        );
        assert!(message.contains("error:     true"), "got: {message}");
        assert!(message.contains("exit_code: 1"), "got: {message}");
        assert!(message.contains("summary:   failed to list"), "got: {message}");
    }

    /// `kj block list` must populate `KjResult::Ok::data` with a JSON array
    /// of block-id strings so kaish's command-substitution path can iterate
    /// in `for b in $(kj block list)`. The text output is independent.
    #[tokio::test]
    async fn block_list_emits_structured_data_for_iteration() {
        use crate::kj::KjResult;
        let d = test_dispatcher().await;
        let principal = PrincipalId::new();
        let ctx = register_context_with_doc(&d, Some("c"), principal);
        let c = caller_with_context(ctx);

        let result = d.dispatch(&[s("block"), s("list")], &c).await;
        match result {
            KjResult::Ok { data, .. } => {
                let arr = data
                    .as_ref()
                    .and_then(|v| v.as_array())
                    .expect("empty block list must still emit an array (length 0)");
                assert_eq!(arr.len(), 0, "no blocks were inserted: {arr:?}");
            }
            other => panic!("expected Ok, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn block_count_emits_numeric_data() {
        use crate::kj::KjResult;
        let d = test_dispatcher().await;
        let principal = PrincipalId::new();
        let ctx = register_context_with_doc(&d, Some("c"), principal);
        let c = caller_with_context(ctx);

        let result = d.dispatch(&[s("block"), s("count")], &c).await;
        match result {
            KjResult::Ok { data: Some(v), .. } => {
                assert_eq!(v.as_i64(), Some(0), "expected zero count, got {v}");
            }
            other => panic!("expected Ok with data, got {other:?}"),
        }
    }

    // ── New: block read ────────────────────────────────────────────────

    #[tokio::test]
    async fn block_read_returns_full_content_with_line_numbers() {
        let d = test_dispatcher().await;
        let principal = PrincipalId::new();
        let ctx = register_context_with_doc(&d, Some("c"), principal);
        let bid = insert_text_block(&d, ctx, "alpha\nbeta\ngamma");
        let c = caller_with_context(ctx);

        let result = d
            .dispatch(&[s("block"), s("read"), bid.to_key()], &c)
            .await;
        assert!(result.is_ok(), "read failed: {}", result.message());
        let body = result.message();
        // Line numbers are 1-indexed for display.
        assert!(body.contains("    1  alpha"), "missing line 1: {body}");
        assert!(body.contains("    2  beta"), "missing line 2: {body}");
        assert!(body.contains("    3  gamma"), "missing line 3: {body}");
    }

    #[tokio::test]
    async fn block_read_no_line_numbers_strips_prefix() {
        let d = test_dispatcher().await;
        let principal = PrincipalId::new();
        let ctx = register_context_with_doc(&d, Some("c"), principal);
        let bid = insert_text_block(&d, ctx, "alpha\nbeta");
        let c = caller_with_context(ctx);

        let result = d
            .dispatch(
                &[s("block"), s("read"), bid.to_key(), s("--no-line-numbers")],
                &c,
            )
            .await;
        assert!(result.is_ok());
        let body = result.message();
        assert_eq!(body, "alpha\nbeta\n", "raw lines: {body:?}");
    }

    #[tokio::test]
    async fn block_read_range_slices_lines() {
        let d = test_dispatcher().await;
        let principal = PrincipalId::new();
        let ctx = register_context_with_doc(&d, Some("c"), principal);
        let bid = insert_text_block(&d, ctx, "0\n1\n2\n3\n4");
        let c = caller_with_context(ctx);

        // Range "2:3" → lines 2 and 3 ("1" and "2"), 1-indexed inclusive.
        let result = d
            .dispatch(
                &[
                    s("block"),
                    s("read"),
                    bid.to_key(),
                    s("--range"),
                    s("2:3"),
                    s("--no-line-numbers"),
                ],
                &c,
            )
            .await;
        assert!(result.is_ok(), "range read failed: {}", result.message());
        assert_eq!(result.message(), "1\n2\n", "got: {:?}", result.message());
    }

    #[tokio::test]
    async fn block_read_range_open_ended_works() {
        let d = test_dispatcher().await;
        let principal = PrincipalId::new();
        let ctx = register_context_with_doc(&d, Some("c"), principal);
        let bid = insert_text_block(&d, ctx, "a\nb\nc");
        let c = caller_with_context(ctx);

        // ":2" → first two lines (0..2 exclusive). Matches MCP block_read.
        let result = d
            .dispatch(
                &[
                    s("block"),
                    s("read"),
                    bid.to_key(),
                    s("--range"),
                    s(":2"),
                    s("--no-line-numbers"),
                ],
                &c,
            )
            .await;
        assert!(result.is_ok());
        assert_eq!(result.message(), "a\nb\n");
    }

    #[tokio::test]
    async fn block_read_emits_structured_metadata_record() {
        use crate::kj::KjResult;
        let d = test_dispatcher().await;
        let principal = PrincipalId::new();
        let ctx = register_context_with_doc(&d, Some("c"), principal);
        let bid = insert_text_block(&d, ctx, "x\ny\nz");
        let c = caller_with_context(ctx);

        let result = d
            .dispatch(&[s("block"), s("read"), bid.to_key()], &c)
            .await;
        match result {
            KjResult::Ok { data: Some(v), .. } => {
                assert_eq!(v["total_lines"], 3);
                assert_eq!(v["range_start"], 1);
                assert_eq!(v["range_end"], 3);
                assert_eq!(v["kind"], "text");
                assert_eq!(v["role"], "user");
            }
            other => panic!("expected Ok with data, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn block_read_missing_block_errors() {
        let d = test_dispatcher().await;
        let principal = PrincipalId::new();
        let ctx = register_context_with_doc(&d, Some("c"), principal);
        let c = caller_with_context(ctx);

        // Construct a syntactically-valid id that points at no block.
        let phantom = kaijutsu_types::BlockId {
            context_id: ctx,
            principal_id: PrincipalId::new(),
            seq: 999,
        };
        let result = d
            .dispatch(&[s("block"), s("read"), phantom.to_key()], &c)
            .await;
        assert!(!result.is_ok());
        assert!(
            result.message().contains("not found"),
            "expected 'not found', got: {}",
            result.message()
        );
    }

    #[tokio::test]
    async fn block_read_malformed_id_errors() {
        let d = test_dispatcher().await;
        let principal = PrincipalId::new();
        let ctx = register_context(&d, Some("c"), None, principal);
        let c = caller_with_context(ctx);

        let result = d
            .dispatch(&[s("block"), s("read"), s("garbage")], &c)
            .await;
        assert!(!result.is_ok());
        assert!(result.message().contains("malformed"));
    }

    /// An id that arrives wrapped in quotes came from a client that passes
    /// quotes through as text, not from kaish. The error says so instead of
    /// the advice to quote it.
    #[tokio::test]
    async fn a_quoted_id_says_its_quotes_reached_kj() {
        let d = test_dispatcher().await;
        let principal = PrincipalId::new();
        let ctx = register_context(&d, Some("c"), None, principal);
        let c = caller_with_context(ctx);
        let full = kaijutsu_types::BlockId::new(ctx, principal, 4).to_key();
        for quoted in [format!("'{full}'"), format!("\"{full}\"")] {
            let result = d.dispatch(&[s("block"), s("read"), quoted.clone()], &c).await;
            assert!(!result.is_ok());
            let message = result.message();
            assert!(message.contains("its quotes reached kj"), "{quoted}: {message}");
            assert!(message.contains(&full) && !message.contains("quote it"), "{quoted}: {message}");
        }
    }

    /// Regression: `kj block list`'s plain-text table prints
    /// `<principal8>#<seq>` (`short_key`), not the full id `read` used to
    /// require. This must round-trip — `read` must accept exactly what
    /// `list` prints.
    #[tokio::test]
    async fn block_read_accepts_short_id_from_list() {
        let d = test_dispatcher().await;
        let principal = PrincipalId::new();
        let ctx = register_context_with_doc(&d, Some("c"), principal);
        let bid = insert_text_block(&d, ctx, "x\ny\nz");
        let c = caller_with_context(ctx);

        let short = super::short_key(&bid);
        let result = d.dispatch(&[s("block"), s("read"), s(&short)], &c).await;
        assert!(
            result.is_ok(),
            "short id '{short}' rejected: {}",
            result.message()
        );
        match result {
            KjResult::Ok { data: Some(v), .. } => {
                assert_eq!(v["total_lines"], 3);
            }
            other => panic!("expected Ok with data, got {other:?}"),
        }
    }

    /// `-c`/`--context` lets `read` resolve a short id against a context
    /// other than the caller's own, and it must actually redirect the
    /// search — not silently keep resolving against the caller's context.
    ///
    /// Setup forces a genuine same-numbered collision: the same principal
    /// authors the first block in two different contexts, so both blocks
    /// share the identical short id `<principal8>#0` (`seq_lanes` starts at
    /// 0 per document per principal — `blocks/block_store.rs::new_block_id`).
    /// Without `-c`, the short id must resolve to context A's own block
    /// (unchanged default). With `-c ctx-b`, it must resolve to context B's
    /// block — proving the flag actually changed which context was
    /// searched, not just that a lookup succeeded.
    #[tokio::test]
    async fn block_read_dash_c_redirects_short_id_to_another_context() {
        let d = test_dispatcher().await;
        let principal = PrincipalId::new();
        let ctx_a = register_context_with_doc(&d, Some("ctx-a"), principal);
        let ctx_b = register_context_with_doc(&d, Some("ctx-b"), principal);

        let bid_a = d
            .block_store()
            .insert_block_as(
                ctx_a,
                None,
                None,
                TypesRole::User,
                BlockKind::Text,
                "in a",
                Status::Done,
                ContentType::Plain,
                Some(principal),
            )
            .expect("insert in ctx_a");
        let bid_b = d
            .block_store()
            .insert_block_as(
                ctx_b,
                None,
                None,
                TypesRole::User,
                BlockKind::Text,
                "in b",
                Status::Done,
                ContentType::Plain,
                Some(principal),
            )
            .expect("insert in ctx_b");
        assert_eq!(
            super::short_key(&bid_a),
            super::short_key(&bid_b),
            "test setup requires a genuine short-id collision across contexts"
        );
        let short = super::short_key(&bid_a);

        let c = caller_with_context(ctx_a);

        // No -c: resolves against the caller's own context (A) — unchanged
        // default, and must NOT silently reach into B.
        let default_result = d
            .dispatch(
                &[s("block"), s("read"), s(&short), s("--no-line-numbers")],
                &c,
            )
            .await;
        assert!(
            default_result.is_ok(),
            "default read failed: {}",
            default_result.message()
        );
        assert_eq!(
            default_result.message(),
            "in a\n",
            "no -c must resolve against the caller's own context"
        );

        // -c ctx-b: must actually redirect to B's block, not A's.
        let explicit_result = d
            .dispatch(
                &[
                    s("block"),
                    s("read"),
                    s(&short),
                    s("-c"),
                    s("ctx-b"),
                    s("--no-line-numbers"),
                ],
                &c,
            )
            .await;
        assert!(
            explicit_result.is_ok(),
            "-c read into another context failed: {}",
            explicit_result.message()
        );
        assert_eq!(
            explicit_result.message(),
            "in b\n",
            "-c ctx-b must resolve to ctx_b's block, not silently stay on ctx_a's"
        );
    }

    /// Without `-c`, a short id existing only in another context fails loudly
    /// and names the context searched.
    #[tokio::test]
    async fn block_read_short_id_not_in_default_context_names_the_context_searched() {
        let d = test_dispatcher().await;
        let principal = PrincipalId::new();
        let ctx_a = register_context_with_doc(&d, Some("ctx-a"), principal);
        let ctx_b = register_context_with_doc(&d, Some("ctx-b"), principal);
        let bid_b = insert_text_block(&d, ctx_b, "only in b");
        let c = caller_with_context(ctx_a);

        let short = super::short_key(&bid_b);
        let result = d.dispatch(&[s("block"), s("read"), s(&short)], &c).await;
        assert!(!result.is_ok(), "short id from B must not be found in A");
        assert!(
            result.message().contains(&ctx_a.short()),
            "error must name the context actually searched: {}",
            result.message()
        );
    }

    #[tokio::test]
    async fn bare_hex_prefix_error_shows_the_missing_sequence() {
        let d = test_dispatcher().await;
        let c = caller_with_context(kaijutsu_types::ContextId::new());
        let result = d.dispatch(&[s("block"), s("read"), s("0123abcd")], &c).await;
        assert!(result.message().contains("kj block read '0123abcd#<seq>'"), "{}", result.message());
        assert!(prefix_looks_like_a_principal_short("0123abcd"));
        // Narrow on purpose: a genuine typo gets the generic message.
        assert!(!prefix_looks_like_a_principal_short("0123abc"), "7 chars");
        assert!(!prefix_looks_like_a_principal_short("0123abcde"), "9 chars");
        assert!(!prefix_looks_like_a_principal_short("0123abcg"), "not hex");
        assert!(!prefix_looks_like_a_principal_short(""), "empty");
    }

    /// Short-id resolution errors loudly with all candidates if two principals
    /// collide on the 8-hex entropy tail.
    #[tokio::test]
    async fn block_read_short_id_ambiguous_errors_with_both_candidates() {
        let d = test_dispatcher().await;
        // Construct two principals that share the entropy-tail `short()`
        // (last 4 bytes) but differ elsewhere, so they're distinct full ids.
        let mut bytes_a = [0u8; 16];
        let mut bytes_b = [0u8; 16];
        bytes_a[0] = 0x11;
        bytes_b[0] = 0x22;
        let principal_a = PrincipalId::from_bytes(bytes_a);
        let principal_b = PrincipalId::from_bytes(bytes_b);
        assert_eq!(
            principal_a.short(),
            principal_b.short(),
            "test setup requires a genuine short() collision"
        );
        assert_ne!(principal_a, principal_b);

        let ctx = register_context_with_doc(&d, Some("c"), principal_a);
        let c = caller_with_context(ctx);

        let id_a = d
            .block_store()
            .insert_block_as(
                ctx,
                None,
                None,
                TypesRole::User,
                BlockKind::Text,
                "a",
                Status::Done,
                ContentType::Plain,
                Some(principal_a),
            )
            .expect("insert a");
        let id_b = d
            .block_store()
            .insert_block_as(
                ctx,
                None,
                None,
                TypesRole::User,
                BlockKind::Text,
                "b",
                Status::Done,
                ContentType::Plain,
                Some(principal_b),
            )
            .expect("insert b");
        assert_eq!(
            id_a.seq, id_b.seq,
            "test setup requires colliding seq too, or the short keys differ"
        );

        let short = format!("{}#{}", principal_a.short(), id_a.seq);
        let result = d.dispatch(&[s("block"), s("read"), s(&short)], &c).await;
        assert!(!result.is_ok(), "expected ambiguity to be rejected");
        assert!(
            result.message().contains("ambiguous"),
            "expected 'ambiguous', got: {}",
            result.message()
        );
        assert!(result.message().contains(&id_a.to_key()));
        assert!(result.message().contains(&id_b.to_key()));
    }

    // ── New: block cat ─────────────────────────────────────────────────

    /// Insert a block after `after`, or at the end of the document when
    /// `after` is `None`. Tests that care about timeline order (the
    /// `--latest` selector) use this rather than the order-agnostic
    /// `insert_text_block`.
    fn insert_block_ordered(
        d: &crate::kj::KjDispatcher,
        ctx: kaijutsu_types::ContextId,
        role: TypesRole,
        content: &str,
        after: Option<kaijutsu_types::BlockId>,
    ) -> kaijutsu_types::BlockId {
        d.block_store()
            .insert_block_as(
                ctx,
                None,
                after.as_ref(),
                role,
                BlockKind::Text,
                content,
                Status::Done,
                ContentType::Plain,
                None,
            )
            .expect("insert_block_as (ordered)")
    }

    /// Store `data` in the dispatcher's CAS under `mime`, then insert an
    /// `Asset`-role block whose content is the resulting hash — the
    /// `img_block`/materialize convention `kj block cat` follows to resolve
    /// CAS-ref blocks (`kaijutsu-hyoushigi::materialize`, `beat.rs`).
    fn insert_cas_asset_block(
        d: &crate::kj::KjDispatcher,
        ctx: kaijutsu_types::ContextId,
        data: &[u8],
        mime: &str,
        after: Option<kaijutsu_types::BlockId>,
    ) -> (kaijutsu_types::BlockId, String) {
        let hash = d.kernel().cas().store(data, mime).expect("cas store");
        let id = insert_block_ordered(d, ctx, TypesRole::Asset, hash.as_str(), after);
        (id, hash.to_string())
    }

    #[tokio::test]
    async fn block_cat_dash_c_redirects_short_id_to_another_context() {
        let d = test_dispatcher().await;
        let principal = PrincipalId::new();
        let ctx_a = register_context_with_doc(&d, Some("ctx-a"), principal);
        let ctx_b = register_context_with_doc(&d, Some("ctx-b"), principal);
        let bid_a = insert_text_block(&d, ctx_a, "in a");
        let bid_b = insert_text_block(&d, ctx_b, "in b");
        let short = super::short_key(&bid_b);
        assert_eq!(super::short_key(&bid_a), short, "test setup requires a short-id collision across contexts");

        let result = d.dispatch(&[s("block"), s("cat"), s(&short), s("-c"), s("ctx-b")], &caller_with_context(ctx_a)).await;
        assert!(result.is_ok(), "cat failed: {}", result.message());
        assert_eq!(result.message(), "in b", "-c names the context a short id resolves against");
    }

    #[tokio::test]
    async fn block_cat_reads_literal_text_content() {
        let d = test_dispatcher().await;
        let principal = PrincipalId::new();
        let ctx = register_context_with_doc(&d, Some("c"), principal);
        let bid = insert_text_block(&d, ctx, "hello from cat");
        let c = caller_with_context(ctx);

        let result = d.dispatch(&[s("block"), s("cat"), bid.to_key()], &c).await;
        assert!(result.is_ok(), "cat failed: {}", result.message());
        assert_eq!(result.message(), "hello from cat");
        match result {
            KjResult::Ok { data: Some(v), .. } => {
                assert!(v["cas_hash"].is_null(), "literal content has no cas_hash: {v}");
                assert_eq!(v["mime"], "text/plain");
                assert_eq!(v["bytes"], "hello from cat".len());
            }
            other => panic!("expected Ok with data, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn block_cat_resolves_cas_ref_and_prints_textual_payload() {
        let d = test_dispatcher().await;
        let principal = PrincipalId::new();
        let ctx = register_context_with_doc(&d, Some("c"), principal);
        let (bid, hash) =
            insert_cas_asset_block(&d, ctx, b"X:1\nT:Test\nK:C\nC D E F|", "text/vnd.abc", None);
        let c = caller_with_context(ctx);

        let result = d.dispatch(&[s("block"), s("cat"), bid.to_key()], &c).await;
        assert!(result.is_ok(), "cat failed: {}", result.message());
        // The resolved CAS bytes print — NOT the literal 32-hex hash the block
        // stores as its `content` pointer.
        assert_eq!(result.message(), "X:1\nT:Test\nK:C\nC D E F|");
        match result {
            KjResult::Ok { data: Some(v), .. } => {
                assert_eq!(v["cas_hash"], hash);
                assert_eq!(v["mime"], "text/vnd.abc");
            }
            other => panic!("expected Ok with data, got {other:?}"),
        }
        // Reading the stored object through its block is a recorded read.
        let reads = d.kernel_db().lock().cas_reads(Some(c.inv.actor_id), None, 10).unwrap();
        let seen: Vec<_> = reads.iter().map(|r| (r.route.as_str(), r.hash.clone(), r.context, r.allowed)).collect();
        assert_eq!(seen, [("kj block cat", Some(hash.to_string()), Some(ctx), true)]);
    }

    /// A mime filter reads the media type of the stored objects behind a
    /// context's blocks. It is recorded once per command, naming no object, and
    /// follows the switch: with reads off, neither `block list --content-type`
    /// nor `block cat --latest` reveals a match.
    #[tokio::test]
    async fn a_mime_filter_over_stored_objects_is_recorded_and_follows_the_switch() {
        let d = test_dispatcher().await;
        let ctx = register_context_with_doc(&d, Some("c"), PrincipalId::new());
        let (midi, _) = insert_cas_asset_block(&d, ctx, b"MThd one", "audio/midi", None);
        insert_cas_asset_block(&d, ctx, b"MThd two", "audio/midi", Some(midi));
        let c = caller_with_context(ctx);
        let reader = c.inv.actor_id;
        d.kernel_db().lock().insert_character(&character_row(reader, "reader")).unwrap();
        let list = [s("block"), s("list"), s("--content-type"), s("audio/midi")];
        let latest = [s("block"), s("cat"), s("--latest"), s("audio/midi")];
        let reads = || d.kernel_db().lock().cas_reads(Some(reader), None, 10).unwrap();

        let listed = d.dispatch(&list, &c).await;
        assert!(listed.is_ok() && format!("{listed:?}").contains(&midi.to_key()), "{listed:?}");
        let seen: Vec<_> = reads().iter().map(|r| (r.route.clone(), r.hash.clone(), r.context, r.allowed)).collect();
        assert_eq!(seen, [("kj block mime".to_string(), None, Some(ctx), true)], "one record for two stored objects");

        d.kernel_db().lock().set_character_reads_cas(reader, false).unwrap();
        for words in [&list[..], &latest[..]] {
            let refused = d.dispatch(words, &c).await;
            assert!(!refused.is_ok(), "{words:?} answered with reads off: {refused:?}");
            assert!(refused.message().contains("'reader' does not read stored objects"), "{words:?}: {}", refused.message());
            assert!(!format!("{refused:?}").contains(&midi.to_key()), "{words:?} revealed a match: {refused:?}");
        }
        let refusals: Vec<_> = reads().iter().filter(|r| !r.allowed).map(|r| r.route.clone()).collect();
        assert_eq!(refusals, ["kj block mime", "kj block mime"]);

        // A filter over a context with no stored object reads none and records nothing.
        let plain = register_context_with_doc(&d, Some("plain"), PrincipalId::new());
        insert_text_block(&d, plain, "just text");
        let other = caller_with_context(plain);
        assert!(d.dispatch(&list, &other).await.is_ok());
        assert_eq!(d.kernel_db().lock().cas_reads(Some(other.inv.actor_id), None, 10).unwrap(), []);
    }

    #[tokio::test]
    async fn block_cat_binary_payload_without_out_errors() {
        let d = test_dispatcher().await;
        let principal = PrincipalId::new();
        let ctx = register_context_with_doc(&d, Some("c"), principal);
        let (bid, _hash) =
            insert_cas_asset_block(&d, ctx, b"MThd fake midi bytes", "audio/midi", None);
        let c = caller_with_context(ctx);

        let result = d.dispatch(&[s("block"), s("cat"), bid.to_key()], &c).await;
        assert!(!result.is_ok(), "binary cat without --out must refuse: {result:?}");
        assert!(result.message().contains("binary"), "msg: {}", result.message());
        assert!(result.message().contains("audio/midi"), "msg: {}", result.message());
        assert!(result.message().contains("--out"), "msg: {}", result.message());
    }

    #[tokio::test]
    async fn block_cat_binary_payload_with_out_writes_file() {
        let d = test_dispatcher().await;
        let principal = PrincipalId::new();
        let ctx = register_context_with_doc(&d, Some("c"), principal);
        let midi_bytes = b"MThd fake midi bytes".to_vec();
        let (bid, hash) = insert_cas_asset_block(&d, ctx, &midi_bytes, "audio/midi", None);
        let c = performer_caller(&d, ctx);

        let dir = tempfile::tempdir().expect("tmpdir");
        let out_path = dir.path().join("out.mid");
        let result = d
            .dispatch(
                &[
                    s("block"),
                    s("cat"),
                    bid.to_key(),
                    s("--out"),
                    out_path.to_string_lossy().into_owned(),
                ],
                &c,
            )
            .await;
        assert!(result.is_ok(), "cat --out failed: {}", result.message());
        let written = std::fs::read(&out_path).expect("out file written");
        assert_eq!(written, midi_bytes);
        match result {
            KjResult::Ok { data: Some(v), .. } => {
                assert_eq!(v["cas_hash"], hash);
                assert_eq!(v["mime"], "audio/midi");
                assert_eq!(v["bytes"], midi_bytes.len());
            }
            other => panic!("expected Ok with data, got {other:?}"),
        }
    }

    /// `--out` writes a host path without the VFS, so `cat` and `original`
    /// refuse the kernel's own state and a `/config` tree outside the
    /// caller's reach, and write nothing there.
    ///
    /// Falsified by dropping the `--out` check from `dispatch_block`.
    #[tokio::test]
    async fn block_out_meets_the_vfs_judgment() {
        use crate::vfs::VfsOps;
        let d = test_dispatcher().await;
        let principal = PrincipalId::new();
        let ctx = register_context_with_doc(&d, Some("c"), principal);
        let bid = insert_text_block(&d, ctx, "payload");
        let c = performer_caller(&d, ctx);
        let data_dir = d.kernel().vfs().kernel_state().first().expect("the kernel records its data dir").clone();
        let config = d.kernel().vfs().real_path(std::path::Path::new("/config/kernel")).await.unwrap().unwrap();
        for (out, refusal) in [(data_dir.join("out.txt"), "kernel's own state"), (config.join("out.toml"), "read-only for")] {
            for verb in [vec![s("block"), s("cat"), bid.to_key()], vec![s("block"), s("original"), bid.to_key()]] {
                let mut argv = verb.clone();
                argv.extend([s("--out"), out.to_string_lossy().into_owned()]);
                let result = d.dispatch(&argv, &c).await;
                assert!(!result.is_ok() && result.message().contains(refusal), "{argv:?}: {result:?}");
            }
            assert!(!out.exists(), "{out:?}");
        }
    }

    #[tokio::test]
    async fn block_cat_dangling_cas_hash_errors() {
        let d = test_dispatcher().await;
        let principal = PrincipalId::new();
        let ctx = register_context_with_doc(&d, Some("c"), principal);
        // A well-formed 32-hex hash that was never actually stored in CAS.
        let dangling = kaijutsu_cas::ContentHash::from_data(b"never-stored-bytes").to_string();
        let bid = insert_block_ordered(&d, ctx, TypesRole::Asset, &dangling, None);
        let c = caller_with_context(ctx);

        let result = d.dispatch(&[s("block"), s("cat"), bid.to_key()], &c).await;
        assert!(!result.is_ok(), "dangling CAS ref must error, not print the bare hash");
        assert!(
            result.message().contains("corruption"),
            "msg: {}",
            result.message()
        );
    }

    #[tokio::test]
    async fn block_cat_malformed_id_errors() {
        let d = test_dispatcher().await;
        let principal = PrincipalId::new();
        let ctx = register_context(&d, Some("c"), None, principal);
        let c = caller_with_context(ctx);

        let result = d.dispatch(&[s("block"), s("cat"), s("garbage")], &c).await;
        assert!(!result.is_ok());
        assert!(result.message().contains("malformed"));
    }

    #[tokio::test]
    async fn block_cat_missing_block_errors() {
        let d = test_dispatcher().await;
        let principal = PrincipalId::new();
        let ctx = register_context_with_doc(&d, Some("c"), principal);
        let c = caller_with_context(ctx);

        let phantom = kaijutsu_types::BlockId {
            context_id: ctx,
            principal_id: PrincipalId::new(),
            seq: 999,
        };
        let result = d
            .dispatch(&[s("block"), s("cat"), phantom.to_key()], &c)
            .await;
        assert!(!result.is_ok());
        assert!(result.message().contains("not found"));
    }

    #[tokio::test]
    async fn block_cat_requires_id_or_latest() {
        let d = test_dispatcher().await;
        let principal = PrincipalId::new();
        let ctx = register_context(&d, Some("c"), None, principal);
        let c = caller_with_context(ctx);

        let result = d.dispatch(&[s("block"), s("cat")], &c).await;
        assert!(!result.is_ok());
        assert!(
            result.message().contains("--latest"),
            "msg: {}",
            result.message()
        );
    }

    #[tokio::test]
    async fn block_cat_id_and_latest_conflict() {
        let d = test_dispatcher().await;
        let principal = PrincipalId::new();
        let ctx = register_context(&d, Some("c"), None, principal);
        let c = caller_with_context(ctx);

        let result = d
            .dispatch(
                &[
                    s("block"),
                    s("cat"),
                    s("some-id"),
                    s("--latest"),
                    s("audio/midi"),
                ],
                &c,
            )
            .await;
        assert!(!result.is_ok(), "clap must reject id + --latest together");
    }

    #[tokio::test]
    async fn block_cat_latest_selects_newest_matching_mime_in_timeline_order() {
        let d = test_dispatcher().await;
        let principal = PrincipalId::new();
        let ctx = register_context_with_doc(&d, Some("c"), principal);
        let c = performer_caller(&d, ctx);

        // A deliberately non-BlockId-sorted chain: `insert_block_ordered`
        // threads `after` explicitly so document/timeline order matches
        // insertion order regardless of principal-major BlockId ordering.
        let b1 = insert_block_ordered(&d, ctx, TypesRole::User, "turn one", None);
        let (old_midi, old_hash) =
            insert_cas_asset_block(&d, ctx, b"MThd-old", "audio/midi", Some(b1));
        let b2 = insert_block_ordered(&d, ctx, TypesRole::User, "turn two", Some(old_midi));
        let (new_midi, new_hash) =
            insert_cas_asset_block(&d, ctx, b"MThd-new", "audio/midi", Some(b2));
        assert_ne!(old_hash, new_hash, "fixture sanity: distinct bytes/hashes");

        let dir = tempfile::tempdir().expect("tmpdir");
        let out_path = dir.path().join("latest.mid");
        let result = d
            .dispatch(
                &[
                    s("block"),
                    s("cat"),
                    s("--latest"),
                    s("audio/midi"),
                    s("--out"),
                    out_path.to_string_lossy().into_owned(),
                ],
                &c,
            )
            .await;
        assert!(result.is_ok(), "cat --latest failed: {}", result.message());
        let written = std::fs::read(&out_path).expect("out file written");
        assert_eq!(written, b"MThd-new", "must resolve the NEWEST matching block");
        match result {
            KjResult::Ok { data: Some(v), .. } => {
                assert_eq!(v["cas_hash"], new_hash);
                assert_eq!(v["block_id"], new_midi.to_key());
            }
            other => panic!("expected Ok with data, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn block_cat_latest_no_match_errors() {
        let d = test_dispatcher().await;
        let principal = PrincipalId::new();
        let ctx = register_context_with_doc(&d, Some("c"), principal);
        let c = caller_with_context(ctx);
        insert_text_block(&d, ctx, "just text, no assets");

        let result = d
            .dispatch(
                &[s("block"), s("cat"), s("--latest"), s("audio/midi")],
                &c,
            )
            .await;
        assert!(!result.is_ok());
        assert!(
            result.message().contains("audio/midi"),
            "msg: {}",
            result.message()
        );
    }

    // ── New: block create ─────────────────────────────────────────────

    #[tokio::test]
    async fn block_create_inserts_text_block_and_returns_id() {
        let d = test_dispatcher().await;
        let principal = PrincipalId::new();
        let ctx = register_context_with_doc(&d, Some("c"), principal);
        let mut c = performer_caller(&d, ctx);
        c.inv.principal_id = principal;

        let result = d
            .dispatch(
                &[
                    s("block"),
                    s("create"),
                    s("--role"),
                    s("user"),
                    s("--kind"),
                    s("text"),
                    s("--content"),
                    s("hello from kj"),
                ],
                &c,
            )
            .await;
        assert!(result.is_ok(), "create failed: {}", result.message());

        // The text output is the new block id with a trailing newline.
        let key = result.message().trim();
        let parsed = kaijutsu_types::BlockId::from_key(key)
            .expect("emitted id must be a valid BlockId key");
        assert_eq!(parsed.context_id, ctx, "block id context mismatch");

        // The block is actually in the store with the right content + role.
        let snapshots = d.block_store().block_snapshots(ctx).unwrap();
        let snap = snapshots
            .iter()
            .find(|b| b.id == parsed)
            .expect("created block must be in store");
        assert_eq!(snap.content, "hello from kj");
        assert_eq!(snap.role, TypesRole::User);
        assert_eq!(snap.kind, BlockKind::Text);
        assert_eq!(snap.status, Status::Done);
    }

    /// A model turn's edits are authored by the performer, not whoever
    /// requested the turn (`docs/approval-identity.md`, "Three identities":
    /// "Provider text, reasoning, and tool calls are authored by the
    /// performer"). `kj block create` must attribute the new block to
    /// `caller.actor_id`, never `caller.principal_id`.
    #[tokio::test]
    async fn block_create_is_authored_by_the_actor_not_the_requester() {
        let d = test_dispatcher().await;
        let requester = PrincipalId::new();
        let performer = PrincipalId::new();
        let ctx = register_context_with_doc(&d, Some("c"), requester);
        let c = performer_caller_as(&d, ctx, performer).with_actor(performer, None);
        assert_ne!(c.inv.principal_id, c.inv.actor_id, "test needs a distinct requester/performer");

        let result = d
            .dispatch(
                &[
                    s("block"),
                    s("create"),
                    s("--role"),
                    s("user"),
                    s("--kind"),
                    s("text"),
                    s("--content"),
                    s("performer wrote this"),
                ],
                &c,
            )
            .await;
        assert!(result.is_ok(), "create failed: {}", result.message());

        let key = result.message().trim();
        let parsed = kaijutsu_types::BlockId::from_key(key)
            .expect("emitted id must be a valid BlockId key");
        assert_eq!(
            parsed.principal_id, performer,
            "the new block's author must be the performer (actor_id), not the requester"
        );
    }

    #[tokio::test]
    async fn block_create_explicit_content_type() {
        let d = test_dispatcher().await;
        let ctx = register_context_with_doc(&d, Some("typed"), PrincipalId::new());
        let caller = performer_caller(&d, ctx);
        let result = d.dispatch(&[
            s("block"), s("create"), s("--role"), s("system"), s("--kind"), s("text"),
            s("--content-type"), s("text/markdown"), s("--content"), s("--literal\n\n"),
        ], &caller).await;
        assert!(result.is_ok(), "{}", result.message());
        let blocks = d.block_store().block_snapshots(ctx).unwrap();
        assert_eq!(blocks.len(), 1);
        assert_eq!(blocks[0].content_type, ContentType::Markdown);
        assert_eq!(blocks[0].content, "--literal\n\n");
        let result = d.dispatch(&[
            s("block"), s("create"), s("--role"), s("system"), s("--kind"), s("text"),
            s("--content-type"), s("text/markdwon"),
        ], &caller).await;
        assert!(!result.is_ok(), "invalid MIME type must fail");
        assert_eq!(d.block_store().block_snapshots(ctx).unwrap().len(), 1);
    }

    /// `--turn-scoped` marks a system notification that serves only the turn
    /// it precedes. It is set at creation, and only a payload-less system
    /// notification can carry it.
    #[tokio::test]
    async fn block_create_turn_scoped_marks_a_system_notification() {
        let d = test_dispatcher().await;
        let ctx = register_context_with_doc(&d, Some("tale"), PrincipalId::new());
        let caller = performer_caller(&d, ctx);
        let result = d.dispatch(&[
            s("block"), s("create"), s("--role"), s("system"), s("--kind"), s("notification"),
            s("--turn-scoped"), s("--content"), s("Stay in the scene."),
        ], &caller).await;
        assert!(result.is_ok(), "{}", result.message());
        let plain = d.dispatch(&[
            s("block"), s("create"), s("--role"), s("system"), s("--kind"), s("notification"),
            s("--content"), s("a note"),
        ], &caller).await;
        assert!(plain.is_ok(), "{}", plain.message());
        let blocks = d.block_store().block_snapshots(ctx).unwrap();
        assert_eq!(blocks.iter().map(|b| b.turn_scoped).collect::<Vec<_>>(), [true, false]);

        for (role, kind) in [("system", "text"), ("user", "notification"), ("user", "text")] {
            let refused = d.dispatch(&[
                s("block"), s("create"), s("--role"), s(role), s("--kind"), s(kind), s("--turn-scoped"),
            ], &caller).await;
            assert!(!refused.is_ok(), "{role}/{kind} must refuse --turn-scoped");
            assert!(refused.message().contains("--turn-scoped"), "{}", refused.message());
        }
        assert_eq!(d.block_store().block_snapshots(ctx).unwrap().len(), 2, "a refusal writes nothing");
    }

    /// `--ephemeral` marks a system notification as screen-only: it is stored
    /// with `ephemeral: true` so clients render it for people, and it never
    /// enters LLM hydration. Like `--turn-scoped`, only a system notification
    /// can carry it.
    #[tokio::test]
    async fn block_create_ephemeral_marks_a_screen_only_system_notification() {
        let d = test_dispatcher().await;
        let ctx = register_context_with_doc(&d, Some("tale"), PrincipalId::new());
        let caller = performer_caller(&d, ctx);
        let result = d.dispatch(&[
            s("block"), s("create"), s("--role"), s("system"), s("--kind"), s("notification"),
            s("--ephemeral"), s("--content"), s("Cold cache · 1000 tokens · idle 2h"),
        ], &caller).await;
        assert!(result.is_ok(), "{}", result.message());
        let plain = d.dispatch(&[
            s("block"), s("create"), s("--role"), s("system"), s("--kind"), s("notification"),
            s("--content"), s("a durable note"),
        ], &caller).await;
        assert!(plain.is_ok(), "{}", plain.message());

        let blocks = d.block_store().block_snapshots(ctx).unwrap();
        assert_eq!(blocks.iter().map(|b| b.ephemeral).collect::<Vec<_>>(), [true, false]);
        let ephemeral = blocks.iter().find(|b| b.ephemeral).expect("ephemeral block");
        assert_eq!((ephemeral.role, ephemeral.kind), (Role::System, BlockKind::Notification));
        let durable = blocks.iter().find(|b| !b.ephemeral).expect("durable block");
        assert!(
            !crate::llm::hydrate::is_history_eligible(ephemeral),
            "an ephemeral notification renders for people and must stay out of model history"
        );
        assert!(
            crate::llm::hydrate::is_history_eligible(durable),
            "a durable notification stays eligible, so the ephemeral flag is what excluded the tooltip"
        );
        let mut state = crate::llm::hydrate::HydrationState::new();
        for block in &blocks {
            state.translate_block(block, None);
        }
        assert_eq!(state.into_messages().len(), 1, "hydration carries only the durable notification");

        for (role, kind) in [("system", "text"), ("user", "notification"), ("user", "text")] {
            let refused = d.dispatch(&[
                s("block"), s("create"), s("--role"), s(role), s("--kind"), s(kind), s("--ephemeral"),
            ], &caller).await;
            assert!(!refused.is_ok(), "{role}/{kind} must refuse --ephemeral");
            assert!(refused.message().contains("--ephemeral"), "{}", refused.message());
        }
        assert_eq!(d.block_store().block_snapshots(ctx).unwrap().len(), 2, "a refusal writes nothing");
    }

    #[tokio::test]
    async fn block_create_empty_content_defaults_ok() {
        let d = test_dispatcher().await;
        let principal = PrincipalId::new();
        let ctx = register_context_with_doc(&d, Some("c"), principal);
        let mut c = performer_caller(&d, ctx);
        c.inv.principal_id = principal;

        let result = d
            .dispatch(
                &[s("block"), s("create"), s("--role"), s("user"), s("--kind"), s("text")],
                &c,
            )
            .await;
        assert!(result.is_ok(), "empty-content create failed: {}", result.message());
        let key = result.message().trim();
        let id = kaijutsu_types::BlockId::from_key(key).unwrap();
        let snap = d
            .block_store()
            .block_snapshots(ctx)
            .unwrap()
            .into_iter()
            .find(|b| b.id == id)
            .unwrap();
        assert!(snap.content.is_empty(), "expected empty content");
    }

    #[tokio::test]
    async fn block_create_data_is_iterable_array() {
        use crate::kj::KjResult;
        let d = test_dispatcher().await;
        let principal = PrincipalId::new();
        let ctx = register_context_with_doc(&d, Some("c"), principal);
        let mut c = performer_caller(&d, ctx);
        c.inv.principal_id = principal;

        let result = d
            .dispatch(
                &[s("block"), s("create"), s("--role"), s("user"), s("--kind"), s("text"), s("--content"), s("x")],
                &c,
            )
            .await;
        match result {
            KjResult::Ok { data: Some(v), .. } => {
                let arr = v.as_array().expect("data must be an array");
                assert_eq!(arr.len(), 1, "single new id, got: {arr:?}");
                assert!(arr[0].is_string());
            }
            other => panic!("expected Ok with array data, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn block_create_invalid_role_errors() {
        let d = test_dispatcher().await;
        let principal = PrincipalId::new();
        let ctx = register_context_with_doc(&d, Some("c"), principal);
        let c = performer_caller(&d, ctx);

        let result = d
            .dispatch(
                &[s("block"), s("create"), s("--role"), s("bogus"), s("--kind"), s("text")],
                &c,
            )
            .await;
        assert!(!result.is_ok());
        assert!(
            result.message().contains("invalid role"),
            "expected 'invalid role' error, got: {}",
            result.message()
        );
    }

    #[tokio::test]
    async fn block_create_invalid_kind_errors() {
        let d = test_dispatcher().await;
        let principal = PrincipalId::new();
        let ctx = register_context_with_doc(&d, Some("c"), principal);
        let c = performer_caller(&d, ctx);

        let result = d
            .dispatch(
                &[s("block"), s("create"), s("--role"), s("user"), s("--kind"), s("notakind")],
                &c,
            )
            .await;
        assert!(!result.is_ok());
        assert!(
            result.message().contains("invalid kind"),
            "expected 'invalid kind' error, got: {}",
            result.message()
        );
    }

    #[tokio::test]
    async fn block_create_with_parent_links_dag() {
        let d = test_dispatcher().await;
        let principal = PrincipalId::new();
        let ctx = register_context_with_doc(&d, Some("c"), principal);
        let mut c = performer_caller(&d, ctx);
        c.inv.principal_id = principal;

        // First block as the parent.
        let parent_id = insert_text_block(&d, ctx, "root");
        let result = d
            .dispatch(
                &[
                    s("block"),
                    s("create"),
                    s("--role"),
                    s("user"),
                    s("--kind"),
                    s("text"),
                    s("--content"),
                    s("child"),
                    s("--parent"),
                    parent_id.to_key(),
                ],
                &c,
            )
            .await;
        assert!(result.is_ok(), "create-with-parent failed: {}", result.message());

        let child_key = result.message().trim();
        let child_id = kaijutsu_types::BlockId::from_key(child_key).unwrap();
        let snap = d
            .block_store()
            .block_snapshots(ctx)
            .unwrap()
            .into_iter()
            .find(|b| b.id == child_id)
            .unwrap();
        assert_eq!(snap.parent_id, Some(parent_id), "parent edge not set");
    }

    // ── block create: image content-type must match the CAS bytes ──────
    // A 1x1 real PNG
    // and a 1x1 real JPEG, so these tests exercise the same magic-number
    // path a real asset would.
    const TEST_REAL_PNG: &[u8] = &[
        0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x48,
        0x44, 0x52, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00,
        0x00, 0x1F, 0x15, 0xC4, 0x89, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x44, 0x41, 0x54, 0x78,
        0x9C, 0x63, 0x00, 0x01, 0x00, 0x00, 0x05, 0x00, 0x01, 0x0D, 0x0A, 0x2D, 0xB4, 0x00,
        0x00, 0x00, 0x00, 0x49, 0x45, 0x4E, 0x44, 0xAE, 0x42, 0x60, 0x82,
    ];
    const TEST_REAL_JPEG: &[u8] = &[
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

    /// Regression (a): a CAS hash whose bytes are a real PNG, declared as
    /// `image/jpeg`, must be refused with both types named.
    #[tokio::test]
    async fn block_create_refuses_png_bytes_declared_as_jpeg() {
        let d = test_dispatcher().await;
        let ctx = register_context_with_doc(&d, Some("img"), PrincipalId::new());
        let caller = performer_caller(&d, ctx);
        let hash = d.kernel().cas().store(TEST_REAL_PNG, "image/png").expect("cas store");

        let result = d.dispatch(&[
            s("block"), s("create"), s("--role"), s("asset"), s("--kind"), s("file"),
            s("--content-type"), s("image/jpeg"), s("--content"), hash.to_string(),
        ], &caller).await;
        assert!(!result.is_ok(), "PNG bytes declared as jpeg must be refused");
        assert!(result.message().contains("image/jpeg"), "msg: {}", result.message());
        assert!(result.message().contains("image/png"), "msg: {}", result.message());
        assert!(d.block_store().block_snapshots(ctx).unwrap().is_empty(), "no block must be created");
    }

    /// Regression (b): a CAS hash whose bytes are plain text, declared as
    /// `image/png`, must be refused.
    #[tokio::test]
    async fn block_create_refuses_text_bytes_declared_as_png() {
        let d = test_dispatcher().await;
        let ctx = register_context_with_doc(&d, Some("img"), PrincipalId::new());
        let caller = performer_caller(&d, ctx);
        let hash = d
            .kernel()
            .cas()
            .store(b"just some plain text, not an image", "image/png")
            .expect("cas store");

        let result = d.dispatch(&[
            s("block"), s("create"), s("--role"), s("asset"), s("--kind"), s("file"),
            s("--content-type"), s("image/png"), s("--content"), hash.to_string(),
        ], &caller).await;
        assert!(!result.is_ok(), "text bytes declared as png must be refused");
        assert!(result.message().contains("image/png"), "msg: {}", result.message());
        assert!(d.block_store().block_snapshots(ctx).unwrap().is_empty(), "no block must be created");
    }

    /// Regression (c): genuine PNG and JPEG bytes, correctly declared, are
    /// accepted.
    #[tokio::test]
    async fn block_create_accepts_genuine_png_and_jpeg() {
        let d = test_dispatcher().await;
        let ctx = register_context_with_doc(&d, Some("img"), PrincipalId::new());
        let caller = performer_caller(&d, ctx);

        let png_hash = d.kernel().cas().store(TEST_REAL_PNG, "image/png").expect("cas store");
        let result = d.dispatch(&[
            s("block"), s("create"), s("--role"), s("asset"), s("--kind"), s("file"),
            s("--content-type"), s("image/png"), s("--content"), png_hash.to_string(),
        ], &caller).await;
        assert!(result.is_ok(), "genuine PNG create failed: {}", result.message());

        let jpeg_hash = d.kernel().cas().store(TEST_REAL_JPEG, "image/jpeg").expect("cas store");
        let result = d.dispatch(&[
            s("block"), s("create"), s("--role"), s("asset"), s("--kind"), s("file"),
            s("--content-type"), s("image/jpeg"), s("--content"), jpeg_hash.to_string(),
        ], &caller).await;
        assert!(result.is_ok(), "genuine JPEG create failed: {}", result.message());

        let snaps = d.block_store().block_snapshots(ctx).unwrap();
        assert_eq!(snaps.len(), 2, "both genuine images must have created blocks");
        assert!(snaps.iter().all(|b| b.content_type == ContentType::Media));
    }

    /// An audio object is accepted when the CAS recorded the declared type,
    /// and refused when it recorded another.
    #[tokio::test]
    async fn block_create_checks_audio_against_the_cas_record() {
        let d = test_dispatcher().await;
        let ctx = register_context_with_doc(&d, Some("aud"), PrincipalId::new());
        let caller = performer_caller(&d, ctx);
        let wav = d.kernel().cas().store(b"RIFFfakewav", "audio/wav").expect("cas store");
        let ogg = d.kernel().cas().store(b"OggSfake", "audio/ogg").expect("cas store");

        let result = d.dispatch(&[
            s("block"), s("create"), s("--role"), s("asset"), s("--kind"), s("file"),
            s("--content-type"), s("audio/wav"), s("--content"), ogg.to_string(),
        ], &caller).await;
        assert!(!result.is_ok(), "ogg declared as wav must be refused");
        assert!(result.message().contains("audio/ogg"), "msg: {}", result.message());
        assert!(d.block_store().block_snapshots(ctx).unwrap().is_empty());

        let result = d.dispatch(&[
            s("block"), s("create"), s("--role"), s("asset"), s("--kind"), s("file"),
            s("--content-type"), s("audio/wav"), s("--content"), wav.to_string(),
        ], &caller).await;
        assert!(result.is_ok(), "genuine wav create failed: {}", result.message());
        let snaps = d.block_store().block_snapshots(ctx).unwrap();
        assert_eq!(snaps.len(), 1);
        assert_eq!(snaps[0].content_type, ContentType::Media);
    }

    /// A caller-declared image type whose `--content` isn't even a CAS
    /// hash must be refused before touching the CAS.
    #[tokio::test]
    async fn block_create_refuses_non_hash_content_for_image_type() {
        let d = test_dispatcher().await;
        let ctx = register_context_with_doc(&d, Some("img"), PrincipalId::new());
        let caller = caller_with_context(ctx);

        let result = d.dispatch(&[
            s("block"), s("create"), s("--role"), s("asset"), s("--kind"), s("file"),
            s("--content-type"), s("image/png"), s("--content"), s("not-a-cas-hash"),
        ], &caller).await;
        assert!(!result.is_ok(), "non-hash content for an image type must be refused");
        assert!(d.block_store().block_snapshots(ctx).unwrap().is_empty(), "no block must be created");
    }

    // ── New: block status ─────────────────────────────────────────────

    #[tokio::test]
    async fn block_status_changes_value() {
        let d = test_dispatcher().await;
        let principal = PrincipalId::new();
        let ctx = register_context_with_doc(&d, Some("c"), principal);
        let c = performer_caller(&d, ctx);
        let bid = insert_text_block(&d, ctx, "x");
        // Confirm starting state is Done (from insert_block_as default).
        let before = d
            .block_store()
            .block_snapshots(ctx)
            .unwrap()
            .into_iter()
            .find(|b| b.id == bid)
            .unwrap();
        assert_eq!(before.status, Status::Done);

        let result = d
            .dispatch(
                &[s("block"), s("status"), bid.to_key(), s("running")],
                &c,
            )
            .await;
        assert!(result.is_ok(), "status failed: {}", result.message());

        let after = d
            .block_store()
            .block_snapshots(ctx)
            .unwrap()
            .into_iter()
            .find(|b| b.id == bid)
            .unwrap();
        assert_eq!(after.status, Status::Running);
    }

    /// Mutating verbs get the same short-id acceptance as reads — the fix
    /// is on the shared `resolve_block_id` path, not read-only.
    #[tokio::test]
    async fn block_status_accepts_short_id_from_list() {
        let d = test_dispatcher().await;
        let principal = PrincipalId::new();
        let ctx = register_context_with_doc(&d, Some("c"), principal);
        let c = performer_caller(&d, ctx);
        let bid = insert_text_block(&d, ctx, "x");

        let short = super::short_key(&bid);
        let result = d
            .dispatch(&[s("block"), s("status"), s(&short), s("running")], &c)
            .await;
        assert!(
            result.is_ok(),
            "short id '{short}' rejected: {}",
            result.message()
        );

        let after = d
            .block_store()
            .block_snapshots(ctx)
            .unwrap()
            .into_iter()
            .find(|b| b.id == bid)
            .unwrap();
        assert_eq!(after.status, Status::Running);
    }

    /// An unparseable filter must error, never widen the result. This is the
    /// direction that matters: the old code collapsed a bad value to "no
    /// filter", so a caller asking for one status got EVERY block and had no
    /// way to tell. Each assertion checks the row count too — an error
    /// message alone would still pass if the rows leaked out beside it.
    #[tokio::test]
    async fn block_list_rejects_a_filter_it_cannot_parse() {
        let d = test_dispatcher().await;
        let principal = PrincipalId::new();
        let ctx = register_context_with_doc(&d, Some("c"), principal);
        let c = caller_with_context(ctx);
        insert_text_block(&d, ctx, "one");
        insert_text_block(&d, ctx, "two");

        for (flag, bad) in [
            ("--kind", "explosion"),
            ("--role", "explosion"),
            ("--status", "explosion"),
            ("--content-type", "explosion"),
        ] {
            let result = d
                .dispatch(&[s("block"), s("list"), s(flag), s(bad)], &c)
                .await;
            assert!(
                !result.is_ok(),
                "`{flag} {bad}` must not silently list everything"
            );
            let msg = result.message();
            assert!(
                msg.contains(bad) && msg.contains("expected"),
                "the error must name the bad value and what is accepted: {msg}"
            );
        }
    }

    /// `kj block count` has the same filters as `list` and had the same
    /// silent fallback — it was missed the first time because it takes its
    /// arguments through a different function. A bad filter there returned a
    /// COUNT of every block, which is worse than a bad list: a single number
    /// carries no evidence a reader could notice was wrong.
    #[tokio::test]
    async fn block_count_rejects_a_filter_it_cannot_parse() {
        let d = test_dispatcher().await;
        let principal = PrincipalId::new();
        let ctx = register_context_with_doc(&d, Some("c"), principal);
        let c = caller_with_context(ctx);
        insert_text_block(&d, ctx, "one");
        insert_text_block(&d, ctx, "two");

        for flag in ["--kind", "--role"] {
            let result = d
                .dispatch(&[s("block"), s("count"), s(flag), s("explosion")], &c)
                .await;
            assert!(
                !result.is_ok(),
                "`count {flag} explosion` must not return a count of everything"
            );
            let msg = result.message();
            assert!(
                msg.contains("kj block count") && msg.contains("expected"),
                "the error names the verb and what is accepted: {msg}"
            );
        }

        // A good filter still counts, so this cannot pass by rejecting all.
        let result = d
            .dispatch(&[s("block"), s("count"), s("--kind"), s("text")], &c)
            .await;
        assert!(result.is_ok(), "{}", result.message());
        assert_eq!(result.message().trim(), "2");
    }

    /// The other half: a filter that DOES parse still filters. Without this,
    /// "reject everything unparseable" would pass by rejecting everything.
    #[tokio::test]
    async fn block_list_still_filters_on_a_good_value() {
        let d = test_dispatcher().await;
        let principal = PrincipalId::new();
        let ctx = register_context_with_doc(&d, Some("c"), principal);
        let c = performer_caller(&d, ctx);
        let bid = insert_text_block(&d, ctx, "one");
        insert_text_block(&d, ctx, "two");
        d.dispatch(&[s("block"), s("status"), bid.to_key(), s("waiting")], &c)
            .await;

        let result = d
            .dispatch(
                &[s("block"), s("list"), s("--status"), s("waiting")],
                &c,
            )
            .await;
        assert!(result.is_ok(), "{}", result.message());
        let out = result.message();
        assert!(
            out.contains(&super::short_key(&bid)),
            "the waiting block is missing: {out}"
        );
        match result {
            KjResult::Ok { data: Some(v), .. } => {
                let arr = v.as_array().expect("data must be array");
                assert_eq!(
                    arr,
                    &[serde_json::Value::String(bid.to_key())],
                    "exactly one block matches --status waiting: {arr:?}"
                );
            }
            other => panic!("expected Ok with data, got {other:?}"),
        }
    }

    /// Every name `--kind`'s help advertises must parse, for the same reason
    /// the status list is pinned: the `///` line and the parser are written
    /// in different places and `task` was already missing from the help.
    #[tokio::test]
    async fn block_list_kind_filter_accepts_every_advertised_name() {
        let d = test_dispatcher().await;
        let principal = PrincipalId::new();
        let ctx = register_context_with_doc(&d, Some("c"), principal);
        let c = caller_with_context(ctx);

        for name in KIND_NAMES.split('|') {
            let result = d
                .dispatch(&[s("block"), s("list"), s("--kind"), s(name)], &c)
                .await;
            assert!(
                result.is_ok(),
                "`{name}` is advertised by --help but was rejected: {}",
                result.message()
            );
        }
        for name in ROLE_NAMES.split('|') {
            let result = d
                .dispatch(&[s("block"), s("list"), s("--role"), s(name)], &c)
                .await;
            assert!(
                result.is_ok(),
                "`{name}` is advertised by --help but was rejected: {}",
                result.message()
            );
        }
        for name in STATUS_NAMES.split('|') {
            let result = d
                .dispatch(&[s("block"), s("list"), s("--status"), s(name)], &c)
                .await;
            assert!(
                result.is_ok(),
                "`{name}` is advertised by --help but was rejected: {}",
                result.message()
            );
        }
        for name in ["plain", "markdown", "svg", "abc", "diff", "media", "audio/wav", "text/markdown"] {
            let result = d
                .dispatch(&[s("block"), s("list"), s("--content-type"), s(name)], &c)
                .await;
            assert!(
                result.is_ok(),
                "`{name}` is advertised by --help but was rejected: {}",
                result.message()
            );
        }
    }

    #[tokio::test]
    async fn block_list_filters_by_content_type_and_included() {
        let d = test_dispatcher().await;
        let principal = PrincipalId::new();
        let ctx = register_context_with_doc(&d, Some("c"), principal);
        let c = performer_caller(&d, ctx);
        let text_id = insert_text_block(&d, ctx, "hello");
        let wav1 = d.kernel().cas().store(b"RIFF1", "audio/wav").unwrap();
        let wav2 = d.kernel().cas().store(b"RIFF2", "audio/wav").unwrap();
        let png = d.kernel().cas().store(TEST_REAL_PNG, "image/png").unwrap();

        assert!(d.dispatch(&[
            s("block"), s("create"), s("--role"), s("asset"), s("--kind"), s("text"),
            s("--content-type"), s("audio/wav"), s("--content"), wav1.to_string(),
        ], &c).await.is_ok());
        assert!(d.dispatch(&[
            s("block"), s("create"), s("--role"), s("asset"), s("--kind"), s("text"),
            s("--content-type"), s("audio/wav"), s("--content"), wav2.to_string(),
        ], &c).await.is_ok());
        assert!(d.dispatch(&[
            s("block"), s("create"), s("--role"), s("asset"), s("--kind"), s("text"),
            s("--content-type"), s("image/png"), s("--content"), png.to_string(),
        ], &c).await.is_ok());

        let ids_of = |res: KjResult| -> Vec<String> {
            match res {
                KjResult::Ok { data: Some(serde_json::Value::Array(arr)), .. } => {
                    arr.into_iter().map(|v| v.as_str().unwrap().to_string()).collect()
                }
                other => panic!("expected array data, got {other:?}"),
            }
        };

        let all_wav = ids_of(d.dispatch(&[
            s("block"), s("list"), s("--role"), s("asset"), s("--content-type"), s("audio/wav"),
        ], &c).await);
        assert_eq!(all_wav.len(), 2, "{all_wav:?}");
        assert!(!all_wav.contains(&text_id.to_key()));

        let all_media = ids_of(d.dispatch(&[
            s("block"), s("list"), s("--content-type"), s("media"),
        ], &c).await);
        assert_eq!(all_media.len(), 3, "two wavs plus one png: {all_media:?}");

        let first_wav = kaijutsu_types::BlockId::from_key(&all_wav[0]).unwrap();
        d.block_store().set_excluded(ctx, &first_wav, true).unwrap();

        let included_wav = ids_of(d.dispatch(&[
            s("block"), s("list"), s("--role"), s("asset"), s("--content-type"), s("audio/wav"), s("--included"),
        ], &c).await);
        assert_eq!(included_wav, vec![all_wav[1].clone()]);
    }

    #[tokio::test]
    async fn block_status_invalid_value_errors() {
        let d = test_dispatcher().await;
        let principal = PrincipalId::new();
        let ctx = register_context_with_doc(&d, Some("c"), principal);
        let c = performer_caller(&d, ctx);
        let bid = insert_text_block(&d, ctx, "x");

        let result = d
            .dispatch(
                &[s("block"), s("status"), bid.to_key(), s("explosion")],
                &c,
            )
            .await;
        assert!(!result.is_ok());
        assert!(
            result.message().contains("invalid status"),
            "expected 'invalid status' error: {}",
            result.message()
        );
    }

    /// Every name the help text advertises must actually parse. The help
    /// and the parser are in different places — the parser delegates to
    /// `Status::from_str` while the `///` line is hand-written — so nothing
    /// but this test keeps them agreeing, and a `///` that lists a status
    /// `kj` rejects is published text that lies to the model reading it.
    #[tokio::test]
    async fn block_status_accepts_every_advertised_name() {
        let d = test_dispatcher().await;
        let principal = PrincipalId::new();
        let ctx = register_context_with_doc(&d, Some("c"), principal);
        let c = performer_caller(&d, ctx);
        let bid = insert_text_block(&d, ctx, "x");

        for (name, expected) in [
            ("pending", Status::Pending),
            ("running", Status::Running),
            ("waiting", Status::Waiting),
            ("done", Status::Done),
            ("error", Status::Error),
        ] {
            let result = d
                .dispatch(&[s("block"), s("status"), bid.to_key(), s(name)], &c)
                .await;
            assert!(
                result.is_ok(),
                "`{name}` is advertised by --help but was rejected: {}",
                result.message()
            );
            let after = d
                .block_store()
                .block_snapshots(ctx)
                .unwrap()
                .into_iter()
                .find(|b| b.id == bid)
                .unwrap();
            assert_eq!(after.status, expected, "`{name}` set the wrong status");
        }
    }

    // ── New: block edit ───────────────────────────────────────────────

    #[tokio::test]
    async fn block_edit_insert_adds_line() {
        let d = test_dispatcher().await;
        let principal = PrincipalId::new();
        let ctx = register_context_with_doc(&d, Some("c"), principal);
        let mut c = performer_caller(&d, ctx);
        c.inv.principal_id = principal;
        let bid = insert_text_block(&d, ctx, "first\nthird");

        let result = d
            .dispatch(
                &[
                    s("block"),
                    s("edit"),
                    bid.to_key(),
                    s("insert"),
                    s("--line"),
                    s("2"),
                    s("--content"),
                    s("second"),
                ],
                &c,
            )
            .await;
        assert!(result.is_ok(), "insert failed: {}", result.message());

        let snap = d
            .block_store()
            .block_snapshots(ctx)
            .unwrap()
            .into_iter()
            .find(|b| b.id == bid)
            .unwrap();
        assert_eq!(snap.content, "first\nsecond\nthird", "got: {:?}", snap.content);
    }

    /// An edit is authored by the performer, not by whoever asked for it.
    #[tokio::test]
    async fn block_edit_is_attributed_to_the_performer() {
        let d = test_dispatcher().await;
        let requester = PrincipalId::new();
        let ctx = register_context_with_doc(&d, Some("c"), requester);
        let mut c = performer_caller(&d, ctx);
        c.inv.principal_id = requester;
        assert_ne!(c.inv.actor_id, requester);
        let bid = insert_text_block(&d, ctx, "first");

        let result = d
            .dispatch(
                &[s("block"), s("edit"), bid.to_key(), s("replace"), s("--start"), s("1"), s("--end"), s("1"), s("--content"), s("new")],
                &c,
            )
            .await;

        assert!(result.is_ok(), "{}", result.message());
        assert_eq!(d.block_store().get(ctx).unwrap().doc.principal_id(), c.inv.actor_id);
    }

    /// The line numbers are read from the text before the edit. A write that
    /// lands in between moves that text, so the edit is refused.
    #[tokio::test]
    async fn block_edit_refuses_when_the_text_moved_underneath() {
        let d = test_dispatcher().await;
        let principal = PrincipalId::new();
        let ctx = register_context_with_doc(&d, Some("c"), principal);
        let mut c = performer_caller(&d, ctx);
        c.inv.principal_id = principal;
        let bid = insert_text_block(&d, ctx, "first\nsecond\nthird");

        let store = d.block_store().clone();
        let other = store.clone();
        store.before_next_text_edit(move || {
            other.edit_text(ctx, &bid, 0, "zeroth\n", 0).unwrap();
        });
        let result = d
            .dispatch(
                &[
                    s("block"), s("edit"), bid.to_key(), s("replace"),
                    s("--start"), s("2"), s("--end"), s("2"), s("--content"), s("SECOND"),
                ],
                &c,
            )
            .await;

        assert!(
            matches!(&result, KjResult::Err(message) if message.contains("changed while the edit was prepared")),
            "{result:?}"
        );
        let snap = d.block_store().get_block_snapshot(ctx, &bid).unwrap().unwrap();
        assert_eq!(snap.content, "zeroth\nfirst\nsecond\nthird", "only the other write lands");
    }

    #[tokio::test]
    async fn block_edit_delete_drops_lines() {
        let d = test_dispatcher().await;
        let principal = PrincipalId::new();
        let ctx = register_context_with_doc(&d, Some("c"), principal);
        let mut c = performer_caller(&d, ctx);
        c.inv.principal_id = principal;
        // 4 lines so we have something to drop.
        let bid = insert_text_block(&d, ctx, "a\nb\nc\nd");

        // Delete lines 2..=3 (1-indexed inclusive) → drops b and c, keeps a and d.
        let result = d
            .dispatch(
                &[
                    s("block"),
                    s("edit"),
                    bid.to_key(),
                    s("delete"),
                    s("--start"),
                    s("2"),
                    s("--end"),
                    s("3"),
                ],
                &c,
            )
            .await;
        assert!(result.is_ok(), "delete failed: {}", result.message());
        let snap = d
            .block_store()
            .block_snapshots(ctx)
            .unwrap()
            .into_iter()
            .find(|b| b.id == bid)
            .unwrap();
        assert_eq!(snap.content, "a\nd", "got: {:?}", snap.content);
    }

    #[tokio::test]
    async fn block_edit_rejects_zero_line_number() {
        let d = test_dispatcher().await;
        let principal = PrincipalId::new();
        let ctx = register_context_with_doc(&d, Some("c"), principal);
        let mut c = performer_caller(&d, ctx);
        c.inv.principal_id = principal;
        let bid = insert_text_block(&d, ctx, "untouched");

        let result = d
            .dispatch(
                &[
                    s("block"),
                    s("edit"),
                    bid.to_key(),
                    s("delete"),
                    s("--start"),
                    s("0"),
                    s("--end"),
                    s("1"),
                ],
                &c,
            )
            .await;
        assert!(!result.is_ok(), "line 0 must fail loudly");
        assert!(result.message().contains("1-indexed"), "got: {}", result.message());
        let snap = d
            .block_store()
            .block_snapshots(ctx)
            .unwrap()
            .into_iter()
            .find(|b| b.id == bid)
            .unwrap();
        assert_eq!(snap.content, "untouched");
    }

    #[tokio::test]
    async fn block_edit_replace_swaps_range() {
        let d = test_dispatcher().await;
        let principal = PrincipalId::new();
        let ctx = register_context_with_doc(&d, Some("c"), principal);
        let mut c = performer_caller(&d, ctx);
        c.inv.principal_id = principal;
        let bid = insert_text_block(&d, ctx, "alpha\nbeta\ngamma");

        // Replace line 2..=2 (1-indexed inclusive) with "BETA"
        let result = d
            .dispatch(
                &[
                    s("block"),
                    s("edit"),
                    bid.to_key(),
                    s("replace"),
                    s("--start"),
                    s("2"),
                    s("--end"),
                    s("2"),
                    s("--content"),
                    s("BETA"),
                ],
                &c,
            )
            .await;
        assert!(result.is_ok(), "replace failed: {}", result.message());
        let snap = d
            .block_store()
            .block_snapshots(ctx)
            .unwrap()
            .into_iter()
            .find(|b| b.id == bid)
            .unwrap();
        assert_eq!(snap.content, "alpha\nBETA\ngamma");
    }

    // ── block edit × multibyte content (byte-vs-char offset regression) ──
    //
    // Block text is CHAR-indexed (`BlockStore::edit_text`
    // validates against `chars().count()` and splices at char positions;
    // `TextContent::edit_text` likewise). Feeding it BYTE offsets computed
    // from content with multibyte UTF-8 (改善, →, ✅ — our docs are full of
    // them) splices at the wrong place or trips the bounds check spuriously.
    // Exact bug class from the June file-tools corruption post-mortem
    // (mcp/servers/file.rs `byte_to_char` is the prior art).

    #[tokio::test]
    async fn block_edit_insert_after_multibyte_line_splices_at_line_start() {
        let d = test_dispatcher().await;
        let principal = PrincipalId::new();
        let ctx = register_context_with_doc(&d, Some("c"), principal);
        let mut c = performer_caller(&d, ctx);
        c.inv.principal_id = principal;
        // Line 0 is 10 chars but 16 bytes — a byte offset for line 1 (16)
        // happens to equal the whole content's CHAR length (16), so the buggy
        // path passes the bounds check and appends at the END instead of
        // inserting before "second". The nastiest variant: silent corruption,
        // not an error.
        let bid = insert_text_block(&d, ctx, "改善 → done\nsecond");

        let result = d
            .dispatch(
                &[
                    s("block"),
                    s("edit"),
                    bid.to_key(),
                    s("insert"),
                    s("--line"),
                    s("2"),
                    s("--content"),
                    s("INSERTED"),
                ],
                &c,
            )
            .await;
        assert!(result.is_ok(), "insert failed: {}", result.message());
        let snap = d
            .block_store()
            .block_snapshots(ctx)
            .unwrap()
            .into_iter()
            .find(|b| b.id == bid)
            .unwrap();
        assert_eq!(
            snap.content, "改善 → done\nINSERTED\nsecond",
            "insert must land at the START of line 1, got: {:?}",
            snap.content
        );
    }

    #[tokio::test]
    async fn block_edit_insert_multibyte_heavy_prefix_does_not_trip_bounds() {
        let d = test_dispatcher().await;
        let principal = PrincipalId::new();
        let ctx = register_context_with_doc(&d, Some("c"), principal);
        let mut c = performer_caller(&d, ctx);
        c.inv.principal_id = principal;
        // Line 0 is 6 chars but 18 bytes; whole content is 8 chars, 20 bytes.
        // The buggy byte offset for line 1 (19) exceeds the CHAR length (8) —
        // a spurious PositionOutOfBounds on a perfectly valid edit.
        let bid = insert_text_block(&d, ctx, "改善改善改善\nx");

        let result = d
            .dispatch(
                &[
                    s("block"),
                    s("edit"),
                    bid.to_key(),
                    s("insert"),
                    s("--line"),
                    s("2"),
                    s("--content"),
                    s("y"),
                ],
                &c,
            )
            .await;
        assert!(
            result.is_ok(),
            "valid insert after a multibyte-heavy line must not trip the bounds check: {}",
            result.message()
        );
        let snap = d
            .block_store()
            .block_snapshots(ctx)
            .unwrap()
            .into_iter()
            .find(|b| b.id == bid)
            .unwrap();
        assert_eq!(snap.content, "改善改善改善\ny\nx", "got: {:?}", snap.content);
    }

    #[tokio::test]
    async fn block_edit_delete_with_multibyte_before_range() {
        let d = test_dispatcher().await;
        let principal = PrincipalId::new();
        let ctx = register_context_with_doc(&d, Some("c"), principal);
        let mut c = performer_caller(&d, ctx);
        c.inv.principal_id = principal;
        // Content is 24 chars; the buggy byte range for line 1 is 16..26 —
        // 26 > 24 trips PositionOutOfBounds on a valid delete.
        let bid = insert_text_block(&d, ctx, "改善 → done\nDELETE ME\nkeep");

        let result = d
            .dispatch(
                &[
                    s("block"),
                    s("edit"),
                    bid.to_key(),
                    s("delete"),
                    s("--start"),
                    s("2"),
                    s("--end"),
                    s("2"),
                ],
                &c,
            )
            .await;
        assert!(
            result.is_ok(),
            "delete after a multibyte line must not trip the bounds check: {}",
            result.message()
        );
        let snap = d
            .block_store()
            .block_snapshots(ctx)
            .unwrap()
            .into_iter()
            .find(|b| b.id == bid)
            .unwrap();
        assert_eq!(snap.content, "改善 → done\nkeep", "got: {:?}", snap.content);
    }

    #[tokio::test]
    async fn block_edit_replace_with_multibyte_before_range() {
        let d = test_dispatcher().await;
        let principal = PrincipalId::new();
        let ctx = register_context_with_doc(&d, Some("c"), principal);
        let mut c = performer_caller(&d, ctx);
        c.inv.principal_id = principal;
        // Line 0 is 11 chars / 15 bytes. The buggy byte range for line 1 is
        // 15..19; char length is 19, so bounds PASS and chars 15..19 — which
        // are "tail", NOT "old\n" — get deleted. Silent wrong-splice.
        let bid = insert_text_block(&d, ctx, "→ arrows ✅\nold\ntail");

        let result = d
            .dispatch(
                &[
                    s("block"),
                    s("edit"),
                    bid.to_key(),
                    s("replace"),
                    s("--start"),
                    s("2"),
                    s("--end"),
                    s("2"),
                    s("--content"),
                    s("new"),
                ],
                &c,
            )
            .await;
        assert!(result.is_ok(), "replace failed: {}", result.message());
        let snap = d
            .block_store()
            .block_snapshots(ctx)
            .unwrap()
            .into_iter()
            .find(|b| b.id == bid)
            .unwrap();
        assert_eq!(
            snap.content, "→ arrows ✅\nnew\ntail",
            "replace must swap line 1, not splice into 'tail': {:?}",
            snap.content
        );
    }

    /// CAS + multibyte together: `--expected` validates on LINES (unaffected
    /// by the offset bug) but the splice itself must still land on char
    /// boundaries. Guards the interplay: a CAS pass must not be followed by a
    /// mis-spliced write.
    #[tokio::test]
    async fn block_edit_replace_cas_with_multibyte_prefix() {
        let d = test_dispatcher().await;
        let principal = PrincipalId::new();
        let ctx = register_context_with_doc(&d, Some("c"), principal);
        let mut c = performer_caller(&d, ctx);
        c.inv.principal_id = principal;
        let bid = insert_text_block(&d, ctx, "改善 ✅\nstale\nkeep");

        let result = d
            .dispatch(
                &[
                    s("block"),
                    s("edit"),
                    bid.to_key(),
                    s("replace"),
                    s("--start"),
                    s("2"),
                    s("--end"),
                    s("2"),
                    s("--content"),
                    s("fresh"),
                    s("--expected"),
                    s("stale"),
                ],
                &c,
            )
            .await;
        assert!(result.is_ok(), "CAS replace failed: {}", result.message());
        let snap = d
            .block_store()
            .block_snapshots(ctx)
            .unwrap()
            .into_iter()
            .find(|b| b.id == bid)
            .unwrap();
        assert_eq!(snap.content, "改善 ✅\nfresh\nkeep", "got: {:?}", snap.content);
    }

    #[tokio::test]
    async fn block_edit_replace_cas_match_succeeds() {
        let d = test_dispatcher().await;
        let principal = PrincipalId::new();
        let ctx = register_context_with_doc(&d, Some("c"), principal);
        let mut c = performer_caller(&d, ctx);
        c.inv.principal_id = principal;
        let bid = insert_text_block(&d, ctx, "old\nstale\nkeep");

        // --expected matches the current text in the range → swap proceeds.
        let result = d
            .dispatch(
                &[
                    s("block"),
                    s("edit"),
                    bid.to_key(),
                    s("replace"),
                    s("--start"),
                    s("1"),
                    s("--end"),
                    s("2"),
                    s("--content"),
                    s("fresh\nclean"),
                    s("--expected"),
                    s("old\nstale"),
                ],
                &c,
            )
            .await;
        assert!(result.is_ok(), "CAS replace failed: {}", result.message());
        let snap = d
            .block_store()
            .block_snapshots(ctx)
            .unwrap()
            .into_iter()
            .find(|b| b.id == bid)
            .unwrap();
        assert_eq!(snap.content, "fresh\nclean\nkeep");
    }

    #[tokio::test]
    async fn block_edit_replace_cas_mismatch_rejects() {
        let d = test_dispatcher().await;
        let principal = PrincipalId::new();
        let ctx = register_context_with_doc(&d, Some("c"), principal);
        let mut c = performer_caller(&d, ctx);
        c.inv.principal_id = principal;
        let bid = insert_text_block(&d, ctx, "actual content");

        let result = d
            .dispatch(
                &[
                    s("block"),
                    s("edit"),
                    bid.to_key(),
                    s("replace"),
                    s("--start"),
                    s("1"),
                    s("--end"),
                    s("1"),
                    s("--content"),
                    s("new"),
                    s("--expected"),
                    s("something else entirely"),
                ],
                &c,
            )
            .await;
        assert!(!result.is_ok());
        assert!(
            result.message().contains("CAS mismatch"),
            "expected 'CAS mismatch' error: {}",
            result.message()
        );
        // Block content untouched.
        let snap = d
            .block_store()
            .block_snapshots(ctx)
            .unwrap()
            .into_iter()
            .find(|b| b.id == bid)
            .unwrap();
        assert_eq!(snap.content, "actual content");
    }

    #[tokio::test]
    async fn block_edit_insert_at_end_appends() {
        let d = test_dispatcher().await;
        let principal = PrincipalId::new();
        let ctx = register_context_with_doc(&d, Some("c"), principal);
        let mut c = performer_caller(&d, ctx);
        c.inv.principal_id = principal;
        // 3 lines → append position is line=4 (`line_count + 1`).
        let bid = insert_text_block(&d, ctx, "a\nb\nc");

        let result = d
            .dispatch(
                &[
                    s("block"),
                    s("edit"),
                    bid.to_key(),
                    s("insert"),
                    s("--line"),
                    s("4"),
                    s("--content"),
                    s("d"),
                ],
                &c,
            )
            .await;
        assert!(result.is_ok(), "append-insert failed: {}", result.message());
        let snap = d
            .block_store()
            .block_snapshots(ctx)
            .unwrap()
            .into_iter()
            .find(|b| b.id == bid)
            .unwrap();
        assert!(snap.content.starts_with("a\nb\nc"), "got: {:?}", snap.content);
        assert!(snap.content.contains('d'), "missing 'd': {:?}", snap.content);
    }

    #[tokio::test]
    async fn block_edit_insert_out_of_range_errors() {
        let d = test_dispatcher().await;
        let principal = PrincipalId::new();
        let ctx = register_context_with_doc(&d, Some("c"), principal);
        let mut c = caller_with_context(ctx);
        c.inv.principal_id = principal;
        let bid = insert_text_block(&d, ctx, "one\ntwo");

        // Block has 2 lines (max addressable insert line = 2). Line 99 is past that.
        let result = d
            .dispatch(
                &[
                    s("block"),
                    s("edit"),
                    bid.to_key(),
                    s("insert"),
                    s("--line"),
                    s("99"),
                    s("--content"),
                    s("nope"),
                ],
                &c,
            )
            .await;
        assert!(!result.is_ok(), "out-of-range insert should error");
    }

    // ── New: block append ──────────────────────────────────────────────

    #[tokio::test]
    async fn block_append_extends_content() {
        let d = test_dispatcher().await;
        let principal = PrincipalId::new();
        let ctx = register_context_with_doc(&d, Some("c"), principal);
        let mut c = performer_caller(&d, ctx);
        c.inv.principal_id = principal;
        let bid = insert_text_block(&d, ctx, "hello");

        let result = d
            .dispatch(
                &[
                    s("block"),
                    s("append"),
                    bid.to_key(),
                    s("--text"),
                    s(" world"),
                ],
                &c,
            )
            .await;
        assert!(result.is_ok(), "append failed: {}", result.message());

        let snap = d
            .block_store()
            .block_snapshots(ctx)
            .unwrap()
            .into_iter()
            .find(|b| b.id == bid)
            .unwrap();
        assert_eq!(snap.content, "hello world", "content not appended");
    }

    /// An Image (or any CAS-ref Asset) block's `content` is the CAS hash,
    /// not the payload — appending text to it would corrupt the reference.
    /// Refuse it; crashing is preferred over corrupting the hash.
    #[tokio::test]
    async fn block_append_refuses_a_cas_ref_block() {
        let d = test_dispatcher().await;
        let principal = PrincipalId::new();
        let ctx = register_context_with_doc(&d, Some("c"), principal);
        let mut c = performer_caller(&d, ctx);
        c.inv.principal_id = principal;
        let (bid, hash) = insert_cas_asset_block(&d, ctx, TEST_REAL_PNG, "image/png", None);

        let result = d
            .dispatch(
                &[s("block"), s("append"), bid.to_key(), s("--text"), s("corrupt")],
                &c,
            )
            .await;
        assert!(!result.is_ok(), "append to a CAS-ref block must be refused");
        assert!(
            result.message().contains(&hash),
            "refusal should name the CAS hash: {}",
            result.message()
        );

        let snap = d
            .block_store()
            .block_snapshots(ctx)
            .unwrap()
            .into_iter()
            .find(|b| b.id == bid)
            .unwrap();
        assert_eq!(snap.content, hash, "content must be untouched");
    }

    #[tokio::test]
    async fn block_append_emits_size_record() {
        use crate::kj::KjResult;
        let d = test_dispatcher().await;
        let principal = PrincipalId::new();
        let ctx = register_context_with_doc(&d, Some("c"), principal);
        let mut c = performer_caller(&d, ctx);
        c.inv.principal_id = principal;
        let bid = insert_text_block(&d, ctx, "abc");

        let result = d
            .dispatch(
                &[s("block"), s("append"), bid.to_key(), s("--text"), s("def")],
                &c,
            )
            .await;
        match result {
            KjResult::Ok { data: Some(v), .. } => {
                assert_eq!(v["appended_bytes"], 3);
                assert_eq!(v["content_length"], 6);
                assert_eq!(v["block_id"], bid.to_key());
            }
            other => panic!("expected Ok with data, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn block_append_malformed_id_errors() {
        let d = test_dispatcher().await;
        let principal = PrincipalId::new();
        let ctx = register_context(&d, Some("c"), None, principal);
        let c = performer_caller(&d, ctx);

        let result = d
            .dispatch(
                &[s("block"), s("append"), s("garbage"), s("--text"), s("x")],
                &c,
            )
            .await;
        assert!(!result.is_ok());
        assert!(result.message().contains("malformed"));
    }

    /// `-c`/`--context` lets `append` target a block by short id in a
    /// context other than the caller's own. This is not a new mutation
    /// path — a full block id already routes `append` cross-context
    /// (`ctx_id` comes from the resolved `BlockId`, not `caller.context_id`)
    /// — so this only extends short-id resolution to match, the same as
    /// `read`/`inspect`/`history`. The write lands in ctx_b; ctx_a, where
    /// the caller is attached, gets nothing.
    #[tokio::test]
    async fn block_append_dash_c_writes_into_other_context() {
        let d = test_dispatcher().await;
        let principal = PrincipalId::new();
        let ctx_a = register_context_with_doc(&d, Some("ctx-a"), principal);
        let ctx_b = register_context_with_doc(&d, Some("ctx-b"), principal);
        let bid = insert_text_block(&d, ctx_b, "hello");
        let mut c = performer_caller(&d, ctx_a);
        c.inv.principal_id = principal;

        let short = super::short_key(&bid);
        let result = d
            .dispatch(
                &[
                    s("block"),
                    s("append"),
                    s(&short),
                    s("-c"),
                    s("ctx-b"),
                    s("--text"),
                    s(" world"),
                ],
                &c,
            )
            .await;
        assert!(
            result.is_ok(),
            "append with -c into another context failed: {}",
            result.message()
        );

        let snap_b = d
            .block_store()
            .block_snapshots(ctx_b)
            .unwrap()
            .into_iter()
            .find(|b| b.id == bid)
            .unwrap();
        assert_eq!(snap_b.content, "hello world", "content not appended to ctx_b");

        let a_blocks = d.block_store().block_snapshots(ctx_a).unwrap();
        assert!(
            a_blocks.is_empty(),
            "append with -c must not touch the caller's own context: {a_blocks:?}"
        );
    }

    // ── New: block history ────────────────────────────────────────────

    #[tokio::test]
    async fn block_history_returns_metadata() {
        use crate::kj::KjResult;
        let d = test_dispatcher().await;
        let principal = PrincipalId::new();
        let ctx = register_context_with_doc(&d, Some("c"), principal);
        let c = caller_with_context(ctx);
        let bid = insert_text_block(&d, ctx, "first\nsecond");

        let result = d
            .dispatch(&[s("block"), s("history"), bid.to_key()], &c)
            .await;
        assert!(result.is_ok(), "history failed: {}", result.message());

        let body = result.message();
        assert!(body.contains("block:"), "missing 'block:' header: {body}");
        assert!(body.contains("created:"), "missing 'created:': {body}");
        assert!(body.contains("version:"), "missing 'version:': {body}");
        assert!(body.contains("2 lines"), "wrong line count: {body}");

        match result {
            KjResult::Ok { data: Some(v), .. } => {
                assert_eq!(v["block_id"], bid.to_key());
                assert_eq!(v["content_lines"], 2);
                assert_eq!(v["content_bytes"], 12);
                assert!(v["document_version"].is_number());
            }
            other => panic!("expected Ok with data, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn block_history_malformed_id_errors() {
        let d = test_dispatcher().await;
        let principal = PrincipalId::new();
        let ctx = register_context(&d, Some("c"), None, principal);
        let c = caller_with_context(ctx);

        let result = d
            .dispatch(&[s("block"), s("history"), s("notanid")], &c)
            .await;
        assert!(!result.is_ok());
        assert!(result.message().contains("malformed"));
    }

    /// `-c`/`--context` lets `history` resolve a short id against a context
    /// other than the caller's own.
    #[tokio::test]
    async fn block_history_dash_c_resolves_against_other_context() {
        use crate::kj::KjResult;
        let d = test_dispatcher().await;
        let principal = PrincipalId::new();
        let ctx_a = register_context_with_doc(&d, Some("ctx-a"), principal);
        let ctx_b = register_context_with_doc(&d, Some("ctx-b"), principal);
        let bid = insert_text_block(&d, ctx_b, "in b");
        let c = caller_with_context(ctx_a);

        let short = super::short_key(&bid);
        let result = d
            .dispatch(
                &[s("block"), s("history"), s(&short), s("-c"), s("ctx-b")],
                &c,
            )
            .await;
        assert!(
            result.is_ok(),
            "history with -c into another context failed: {}",
            result.message()
        );
        match result {
            KjResult::Ok { data: Some(v), .. } => {
                assert_eq!(v["context_id"], ctx_b.to_hex());
            }
            other => panic!("expected Ok with data, got {other:?}"),
        }
    }

    // ── New: block diff ───────────────────────────────────────────────

    #[tokio::test]
    async fn block_diff_no_original_shows_current() {
        let d = test_dispatcher().await;
        let principal = PrincipalId::new();
        let ctx = register_context_with_doc(&d, Some("c"), principal);
        let c = caller_with_context(ctx);
        let bid = insert_text_block(&d, ctx, "alpha\nbeta");

        let result = d
            .dispatch(&[s("block"), s("diff"), bid.to_key()], &c)
            .await;
        assert!(result.is_ok());
        let body = result.message();
        assert!(body.contains("no original"), "missing fallback note: {body}");
        assert!(body.contains("alpha"));
        assert!(body.contains("beta"));
    }

    #[tokio::test]
    async fn block_diff_against_original_renders_unified_diff() {
        use crate::kj::KjResult;
        let d = test_dispatcher().await;
        let principal = PrincipalId::new();
        let ctx = register_context_with_doc(&d, Some("c"), principal);
        let c = caller_with_context(ctx);
        let bid = insert_text_block(&d, ctx, "alpha\nbeta\nDELTA");

        let result = d
            .dispatch(
                &[
                    s("block"),
                    s("diff"),
                    bid.to_key(),
                    s("--original"),
                    s("alpha\nbeta\ngamma"),
                ],
                &c,
            )
            .await;
        assert!(result.is_ok());
        let body = result.message();
        // unchanged line prefixed with two spaces; changed line shows -/+ pair
        assert!(body.contains("  alpha"), "alpha unchanged: {body}");
        assert!(body.contains("  beta"), "beta unchanged: {body}");
        assert!(body.contains("- gamma"), "gamma removed: {body}");
        assert!(body.contains("+ DELTA"), "DELTA added: {body}");

        match result {
            KjResult::Ok { data: Some(v), .. } => {
                assert_eq!(v["has_original"], true);
                assert_eq!(v["changed_lines"], 1);
                assert_eq!(v["added_lines"], 0);
                assert_eq!(v["removed_lines"], 0);
            }
            other => panic!("expected Ok with data, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn block_diff_identical_reports_no_changes() {
        let d = test_dispatcher().await;
        let principal = PrincipalId::new();
        let ctx = register_context_with_doc(&d, Some("c"), principal);
        let c = caller_with_context(ctx);
        let bid = insert_text_block(&d, ctx, "same\nsame");

        let result = d
            .dispatch(
                &[
                    s("block"),
                    s("diff"),
                    bid.to_key(),
                    s("--original"),
                    s("same\nsame"),
                ],
                &c,
            )
            .await;
        assert!(result.is_ok());
        assert!(
            result.message().contains("(no changes)"),
            "expected '(no changes)' marker: {}",
            result.message()
        );
    }

    #[tokio::test]
    async fn block_diff_pure_addition() {
        use crate::kj::KjResult;
        let d = test_dispatcher().await;
        let principal = PrincipalId::new();
        let ctx = register_context_with_doc(&d, Some("c"), principal);
        let c = caller_with_context(ctx);
        let bid = insert_text_block(&d, ctx, "a\nb\nc");

        // Original has fewer lines → added lines counted as additions.
        let result = d
            .dispatch(
                &[
                    s("block"),
                    s("diff"),
                    bid.to_key(),
                    s("--original"),
                    s("a"),
                ],
                &c,
            )
            .await;
        match result {
            KjResult::Ok { data: Some(v), .. } => {
                assert_eq!(v["added_lines"], 2, "b and c were added");
                assert_eq!(v["removed_lines"], 0);
                assert_eq!(v["changed_lines"], 0);
            }
            other => panic!("expected Ok with data, got {other:?}"),
        }
    }

    // ── Range spec parser unit tests ───────────────────────────────────

    #[test]
    fn parse_range_spec_basic() {
        assert_eq!(parse_range_spec("1:5").unwrap(), (1, 5));
        assert_eq!(parse_range_spec("10:20").unwrap(), (10, 20));
        assert!(parse_range_spec("0:5").unwrap_err().contains("1-indexed"));
    }

    #[test]
    fn parse_range_spec_open_ended() {
        assert_eq!(parse_range_spec(":7").unwrap(), (1, 7));
        let (start, end) = parse_range_spec("3:").unwrap();
        assert_eq!(start, 3);
        assert_eq!(end, usize::MAX);
    }

    #[test]
    fn parse_range_spec_rejects_missing_colon() {
        let err = parse_range_spec("5").unwrap_err();
        assert!(err.contains(":"), "{err}");
    }

    #[test]
    fn parse_range_spec_rejects_inverted_range() {
        let err = parse_range_spec("10:5").unwrap_err();
        assert!(err.contains("end"));
    }

    #[test]
    fn parse_range_spec_rejects_non_numeric() {
        assert!(parse_range_spec("a:5").is_err());
        assert!(parse_range_spec("0:b").is_err());
    }

    // ── block original / reproject ─────────────────────────────────────

    /// Sample ingest bytes: SGR red, text, reset, and `\r\n`.
    const ANSI_ORIGINAL: &[u8] = b"\x1b[31mred\x1b[0m plain\r\n";

    /// Write a provenance row the way an ingest hook would, and insert the
    /// block holding the *projection* of those bytes — the paired state
    /// `strip(original) == (content, spans)` describes.
    fn insert_projected_block(
        d: &crate::kj::KjDispatcher,
        ctx: kaijutsu_types::ContextId,
        original: &[u8],
        content_override: Option<&str>,
    ) -> kaijutsu_types::BlockId {
        let (text, _spans) = kaijutsu_ansi::strip(original);
        let bid = insert_text_block(d, ctx, content_override.unwrap_or(&text));
        d.kernel_db()
            .lock()
            .insert_block_provenance(
                &bid,
                kaijutsu_ansi::TRANSFORM_NAME,
                kaijutsu_ansi::PARSER_VERSION,
                original,
            )
            .expect("insert_block_provenance");
        bid
    }

    /// `--out` is the byte-exactness contract: what lands on disk must be the
    /// stored original, byte for byte, escapes and all.
    #[tokio::test]
    async fn block_original_out_writes_byte_exact_original() {
        let d = test_dispatcher().await;
        let principal = PrincipalId::new();
        let ctx = register_context_with_doc(&d, Some("c"), principal);
        let c = performer_caller(&d, ctx);
        let bid = insert_projected_block(&d, ctx, ANSI_ORIGINAL, None);

        let path = std::env::temp_dir()
            .join(format!("kj-original-{}.bin", kaijutsu_types::ContextId::new().to_hex()));
        let result = d
            .dispatch(
                &[
                    s("block"),
                    s("original"),
                    bid.to_key(),
                    s("--out"),
                    s(path.to_str().unwrap()),
                ],
                &c,
            )
            .await;
        assert!(result.is_ok(), "original --out failed: {}", result.message());

        let written = std::fs::read(&path).expect("output file");
        let _ = std::fs::remove_file(&path);
        assert_eq!(
            written, ANSI_ORIGINAL,
            "--out must round-trip the stored bytes exactly"
        );
    }

    /// Without `--out`, bytes are transcribed (ESC becomes `␛`) rather than
    /// replayed raw to the terminal.
    #[tokio::test]
    async fn block_original_terminal_path_makes_escapes_visible() {
        let d = test_dispatcher().await;
        let principal = PrincipalId::new();
        let ctx = register_context_with_doc(&d, Some("c"), principal);
        let c = performer_caller(&d, ctx);
        let bid = insert_projected_block(&d, ctx, ANSI_ORIGINAL, None);

        let result = d
            .dispatch(&[s("block"), s("original"), bid.to_key()], &c)
            .await;
        assert!(result.is_ok(), "original failed: {}", result.message());
        let body = result.message();
        assert!(
            !body.contains('\x1b'),
            "raw ESC must never reach the terminal path: {body:?}"
        );
        assert!(body.contains("␛[31m"), "expected visible ESC, got: {body:?}");
        assert!(body.contains("\\r"), "expected escaped CR, got: {body:?}");
        assert!(
            body.contains("--out"),
            "terminal output must point at --out for exact bytes: {body:?}"
        );
    }

    /// A block nothing ever projected: the error says so plainly rather than
    /// inventing bytes or reporting an empty original.
    #[tokio::test]
    async fn block_original_without_any_row_errors() {
        let d = test_dispatcher().await;
        let principal = PrincipalId::new();
        let ctx = register_context_with_doc(&d, Some("c"), principal);
        let c = caller_with_context(ctx);
        let bid = insert_text_block(&d, ctx, "no provenance here");

        let result = d
            .dispatch(&[s("block"), s("original"), bid.to_key()], &c)
            .await;
        assert!(!result.is_ok(), "expected an error, got: {}", result.message());
        assert!(
            result.message().contains("no stored originals"),
            "unexpected message: {}",
            result.message()
        );
    }

    /// Asking for a transform the block doesn't have is a different question
    /// from "never projected" — the error lists what IS there.
    #[tokio::test]
    async fn block_original_unknown_transform_lists_available() {
        let d = test_dispatcher().await;
        let principal = PrincipalId::new();
        let ctx = register_context_with_doc(&d, Some("c"), principal);
        let c = performer_caller(&d, ctx);
        let bid = insert_projected_block(&d, ctx, ANSI_ORIGINAL, None);

        let result = d
            .dispatch(
                &[
                    s("block"),
                    s("original"),
                    bid.to_key(),
                    s("--transform"),
                    s("nonesuch"),
                ],
                &c,
            )
            .await;
        assert!(!result.is_ok(), "expected an error, got: {}", result.message());
        let msg = result.message();
        assert!(msg.contains("nonesuch"), "must name the missing transform: {msg}");
        assert!(
            msg.contains(kaijutsu_ansi::TRANSFORM_NAME),
            "must list the transform that IS stored: {msg}"
        );
    }

    /// The happy path: an unedited block re-derives its spans from provenance
    /// and lands them on the snapshot with the current parser's tag.
    #[tokio::test]
    async fn block_reproject_unedited_block_sets_spans() {
        let d = test_dispatcher().await;
        let principal = PrincipalId::new();
        let ctx = register_context_with_doc(&d, Some("c"), principal);
        let mut c = performer_caller(&d, ctx);
        c.inv.principal_id = principal;
        // Stored at version 0 — a stale parser — so the report has a real
        // old→new transition to show.
        let (text, _) = kaijutsu_ansi::strip(ANSI_ORIGINAL);
        let bid = insert_text_block(&d, ctx, &text);
        d.kernel_db()
            .lock()
            .insert_block_provenance(&bid, kaijutsu_ansi::TRANSFORM_NAME, 0, ANSI_ORIGINAL)
            .expect("insert_block_provenance");

        let before = d
            .block_store()
            .block_snapshots(ctx)
            .unwrap()
            .into_iter()
            .find(|b| b.id == bid)
            .unwrap();
        assert!(before.style_spans.is_empty(), "fixture must start unstyled");

        let result = d
            .dispatch(&[s("block"), s("reproject"), bid.to_key()], &c)
            .await;
        assert!(result.is_ok(), "reproject failed: {}", result.message());

        let after = d
            .block_store()
            .block_snapshots(ctx)
            .unwrap()
            .into_iter()
            .find(|b| b.id == bid)
            .unwrap();
        assert!(
            !after.style_spans.is_empty(),
            "reproject must install the re-derived spans"
        );
        assert_eq!(after.content, text, "reproject must not touch content");
        let tag = after.provenance.expect("provenance tag must be stamped");
        assert_eq!(tag.transform, kaijutsu_ansi::TRANSFORM_NAME);
        assert_eq!(tag.version, kaijutsu_ansi::PARSER_VERSION);

        match result {
            crate::kj::KjResult::Ok { data: Some(v), .. } => {
                assert_eq!(v["old_version"], 0);
                assert_eq!(v["new_version"], kaijutsu_ansi::PARSER_VERSION);
                assert_eq!(v["spans"], after.style_spans.len());
            }
            other => panic!("expected Ok with data, got {other:?}"),
        }
    }

    /// The guard that keeps reproject a *styling* operation: a block edited
    /// since ingest no longer matches its original, and reproject refuses
    /// rather than overwriting the edit.
    #[tokio::test]
    async fn block_reproject_refuses_edited_block() {
        let d = test_dispatcher().await;
        let principal = PrincipalId::new();
        let ctx = register_context_with_doc(&d, Some("c"), principal);
        let mut c = performer_caller(&d, ctx);
        c.inv.principal_id = principal;
        let bid = insert_projected_block(
            &d,
            ctx,
            ANSI_ORIGINAL,
            Some("someone edited this after ingest"),
        );

        let result = d
            .dispatch(&[s("block"), s("reproject"), bid.to_key()], &c)
            .await;
        assert!(!result.is_ok(), "expected a refusal, got: {}", result.message());
        let msg = result.message();
        assert!(msg.contains("diverged"), "unexpected message: {msg}");
        assert!(msg.contains("overwrite edits"), "unexpected message: {msg}");

        let after = d
            .block_store()
            .block_snapshots(ctx)
            .unwrap()
            .into_iter()
            .find(|b| b.id == bid)
            .unwrap();
        assert_eq!(after.content, "someone edited this after ingest");
        assert!(
            after.style_spans.is_empty(),
            "a refused reproject must leave spans untouched"
        );
    }

    /// `reproject` rejects the removed `--transform` flag at clap parse time.
    #[tokio::test]
    async fn block_reproject_rejects_the_deleted_transform_flag() {
        let d = test_dispatcher().await;
        let principal = PrincipalId::new();
        let ctx = register_context_with_doc(&d, Some("c"), principal);
        let c = performer_caller(&d, ctx);
        let bid = insert_projected_block(&d, ctx, ANSI_ORIGINAL, None);

        let result = d
            .dispatch(
                &[
                    s("block"),
                    s("reproject"),
                    bid.to_key(),
                    s("--transform"),
                    s("nonesuch"),
                ],
                &c,
            )
            .await;
        assert!(!result.is_ok(), "expected an error, got: {}", result.message());
    }

    #[tokio::test]
    async fn read_inspect_append_history_help_document_dash_c() {
        let d = test_dispatcher().await;
        let principal = PrincipalId::new();
        let ctx = register_context(&d, Some("c"), None, principal);
        let c = caller_with_context(ctx);

        for verb in ["read", "inspect", "append", "history"] {
            let result = d
                .dispatch(&[s("block"), s(verb), s("--help")], &c)
                .await;
            let help = result.message();
            assert!(
                help.contains("-c, --context") || help.contains("--context"),
                "`kj block {verb} --help` must document -c/--context: {help}"
            );
            assert!(
                help.contains("short block id resolves against"),
                "`kj block {verb} --help` should explain the flag scopes short-id \
                 resolution, not just list it: {help}"
            );
        }
    }
}
