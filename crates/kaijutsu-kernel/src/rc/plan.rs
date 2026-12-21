//! Static, read-only lifecycle plan for `kj rc plan NAME [VERB]`.
//!
//! Resolves a character or rc directory, validates `rc.toml`, discovers and
//! orders executable scripts through [`super::load_scripts`] (the same loader
//! lifecycle dispatch uses), and inspects symlinks plus kaish AST `source`/`.`
//! statements to surface statically knowable shared delegations.
//!
//! Invariants:
//! - Never executes scripts, constructs a shell, or mutates VFS/DB/ledger.
//! - Never claims dynamic runtime outcomes (`if` branches, early exits, skips,
//!   or dynamic `source` targets).
//! - Never emits script bodies, comments, parse excerpts, or dynamic expressions.
//! - Never reads files outside `/config/rc/`.

use std::collections::HashSet;
use std::future::Future;
use std::path::Path;
use std::pin::Pin;

use kaish_kernel::ast::{
    Arg, Command, Expr, PipelineStage, Redirect, Stmt, StringPart, TestExpr, Value,
};
use kaijutsu_types::paths;

use crate::kj::KjDispatcher;
use crate::kj::rc::known_rc_dirs;
use crate::seed_scripts::canonical_link_target;
use crate::vfs::{VfsError, VfsOps};

use super::rc_toml::{SessionPlacement, session_placement};
use super::{
    RC_VERBS, create_bucket_has_candidates, script_path::is_rc_dir_name, load_scripts, parse_rc_path,
    performer_rc_dir, verb_is_wired,
};

/// Upper bound on transitive static `source` inspection under `/config/rc/`.
const MAX_SOURCE_DEPTH: usize = 4;

const PLAN_NOTES: &[&str] = &[
    "Static, best-effort plan only; runtime conditions, early exits, skips and dynamic targets are not evaluated.",
    "Link targets show one lexical hop, not the final filesystem destination.",
    "has_create_scripts reports .kai candidates only, not whether creation will succeed.",
    "Inspection can miss nested sources; it follows at most four levels and examines 256 references per plan.",
];

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum TargetKind {
    Character { name: String, retired: bool },
    RcDir,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DelegationKind {
    Symlink,
    Source,
}

impl DelegationKind {
    fn as_str(self) -> &'static str {
        match self {
            Self::Symlink => "symlink",
            Self::Source => "source",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DelegationStatus {
    Ok,
    Missing,
    Unreadable,
    Uninspected,
    External,
    Relative,
    Cycle,
    DepthLimit,
}

impl DelegationStatus {
    fn as_str(self) -> &'static str {
        match self {
            Self::Ok => "ok",
            Self::Missing => "missing",
            Self::Unreadable => "unreadable",
            Self::Uninspected => "uninspected",
            Self::External => "external",
            Self::Relative => "relative",
            Self::Cycle => "cycle",
            Self::DepthLimit => "depth_limit",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Delegation {
    pub kind: DelegationKind,
    pub path: String,
    pub raw_target: Option<String>,
    pub conditional: bool,
    pub shared: bool,
    pub status: DelegationStatus,
    pub via: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PlannedScript {
    pub order: usize,
    pub sort_key: String,
    pub name: String,
    pub path: String,
    pub symlink_target: Option<String>,
    pub resolved_path: String,
    pub delegations: Vec<Delegation>,
    pub dynamic_sources: usize,
    pub parse_failed: bool,
    pub sources_truncated: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PlannedVerb {
    pub verb: String,
    pub dir: String,
    pub scripts: Vec<PlannedScript>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RcPlan {
    pub target: String,
    pub resolved_as: TargetKind,
    pub rc_dir: String,
    pub rc_root: String,
    pub session_placement: SessionPlacement,
    pub has_create_scripts: bool,
    pub verb_filter: Option<String>,
    pub verbs: Vec<PlannedVerb>,
}

/// Build a static, read-only execution plan for `name` (character or rc dir)
/// and optional `verb`.
pub(crate) async fn build_plan(
    dispatcher: &KjDispatcher,
    name: &str,
    verb: Option<&str>,
    dir_only: bool,
) -> Result<RcPlan, String> {
    if name == "lib" {
        return Err("'lib' holds shared fragments, not a directory a character runs".to_string());
    }
    if let Some(v) = verb
        && !verb_is_wired(v)
    {
        return Err(format!(
            "unknown verb '{v}'; expected {}",
            RC_VERBS.join(", ")
        ));
    }

    let (resolved_as, rc_dir) = resolve_target(dispatcher, name, dir_only).await?;
    let placement = session_placement(dispatcher, &rc_dir).await
        .map_err(|_| format!("cannot read or validate {}/{rc_dir}/rc.toml", paths::RC_ROOT))?;
    // Charge every edge across all verbs, including repeated and diamond includes.
    let mut remaining = 256usize;
    let has_create_scripts = create_bucket_has_candidates(dispatcher, &rc_dir).await
        .map_err(|_| format!("cannot list create candidates in {}/{rc_dir}/create", paths::RC_ROOT))?;

    let verbs_to_check: Vec<&str> = match verb {
        Some(v) => vec![v],
        None => RC_VERBS.to_vec(),
    };

    let mut verbs = Vec::new();
    for v in verbs_to_check {
        let dir = paths::rc_dir(&rc_dir, v);
        let loaded = load_scripts(dispatcher.kernel().vfs(), &rc_dir, v).await.map_err(|err| {
            if err.starts_with("rc lifecycle: duplicate script aliases in ") {
                return format!("duplicate script aliases in {dir}; remove one spelling with kj rc rm");
            }
            // Only the loader's filename diagnostic starts with the virtual directory.
            // Backend errors can include canonical host paths; fail closed on new formats.
            if let Some(entry) = err.strip_prefix(&format!("rc lifecycle: {dir}/"))
                && let Some((name, _)) = entry.split_once(" is not a valid rc script name;")
                && !name.contains('/') && !name.chars().any(char::is_control)
            {
                return format!("{dir}/{name} is not a valid rc script name; expected [S]XX-name.kai");
            }
            format!("cannot discover or read scripts in {dir}")
        })?;
        if verb.is_none() && loaded.is_empty() {
            continue;
        }
        let mut scripts = Vec::with_capacity(loaded.len());
        for (idx, script) in loaded.into_iter().enumerate() {
            let planned = inspect_script(dispatcher, idx + 1, &script.path, &script.content, &mut remaining).await;
            scripts.push(planned);
        }
        verbs.push(PlannedVerb {
            verb: v.to_string(),
            dir,
            scripts,
        });
    }

    Ok(RcPlan {
        target: name.to_string(),
        resolved_as,
        rc_root: format!("{}/{}", paths::RC_ROOT, rc_dir),
        rc_dir,
        session_placement: placement,
        has_create_scripts,
        verb_filter: verb.map(str::to_string),
        verbs,
    })
}

async fn resolve_target(
    dispatcher: &KjDispatcher,
    name: &str,
    dir_only: bool,
) -> Result<(TargetKind, String), String> {
    let vfs = dispatcher.kernel().vfs();

    if !dir_only {
        let maybe_char = {
            let db = dispatcher.kernel_db().lock();
            db.get_character_by_name(name)
                .map_err(|_| format!("could not look up character '{name}'"))?
        };
        if let Some(sheet) = maybe_char {
            let rc_dir = performer_rc_dir(&sheet)?;
            if rc_dir == "lib" || !is_rc_dir_name(&rc_dir) {
                return Err(format!(
                    "character '{}' names invalid rc directory '{rc_dir}'",
                    sheet.name
                ));
            }
            let dir_path = format!("{}/{}", paths::RC_ROOT, rc_dir);
            let exists = vfs
                .getattr(Path::new(&dir_path))
                .await
                .map_err(|_| format!("cannot inspect rc directory {dir_path}"))?
                .is_dir();
            if !exists {
                return Err(format!(
                    "character '{}' points to rc directory '{rc_dir}', which does not exist at {dir_path}",
                    sheet.name
                ));
            }
            return Ok((
                TargetKind::Character {
                    name: sheet.name,
                    retired: sheet.retired_at.is_some(),
                },
                rc_dir,
            ));
        }
    }

    if !is_rc_dir_name(name) {
        return Err(format!(
            "invalid rc directory name '{name}'; expected lowercase identifier ([a-z][a-z0-9_-]*)"
        ));
    }

    let known = known_rc_dirs(vfs).await
        .map_err(|_| format!("cannot list rc directories at {}", paths::RC_ROOT))?;
    if !known.iter().any(|d| d == name) {
        let known_list = if known.is_empty() {
            "(none)".to_string()
        } else {
            known.join(", ")
        };
        return Err(format!(
            "no character or rc directory '{name}' at {}; known directories: {known_list}",
            paths::RC_ROOT
        ));
    }

    Ok((TargetKind::RcDir, name.to_string()))
}

async fn inspect_script(
    dispatcher: &KjDispatcher,
    order: usize,
    path: &str,
    content: &str,
    remaining: &mut usize,
) -> PlannedScript {
    let vfs = dispatcher.kernel().vfs();
    let (sort_key, name) = match parse_rc_path(path) {
        Ok(parts) => (parts.sort_key, parts.name),
        Err(_) => (String::new(), String::new()),
    };

    let symlink_target = vfs
        .readlink(Path::new(path))
        .await
        .ok()
        .map(|t| t.to_string_lossy().into_owned());
    let resolved_path = match &symlink_target {
        Some(raw) => canonical_link_target(path, raw),
        None => path.to_string(),
    };

    let mut delegations = Vec::new();
    if let Some(raw) = &symlink_target {
        delegations.push(Delegation {
            kind: DelegationKind::Symlink,
            path: resolved_path.clone(),
            raw_target: Some(raw.clone()),
            conditional: false,
            shared: is_shared_lib(&resolved_path),
            status: DelegationStatus::Ok,
            via: None,
        });
    }

    let mut visited = HashSet::new();
    visited.insert(path.to_string());
    visited.insert(resolved_path.clone());

    let mut dynamic_sources = 0usize;
    let mut parse_failed = false;
    let mut sources_truncated = false;

    inspect_source_body(
        dispatcher,
        content,
        false,
        None,
        0,
        &mut visited,
        &mut delegations,
        &mut dynamic_sources,
        &mut parse_failed,
        remaining,
        &mut sources_truncated,
    )
    .await;

    PlannedScript {
        order,
        sort_key,
        name,
        path: path.to_string(),
        symlink_target,
        resolved_path,
        delegations,
        dynamic_sources,
        parse_failed,
        sources_truncated,
    }
}

#[allow(clippy::too_many_arguments)]
fn inspect_source_body<'a>(
    dispatcher: &'a KjDispatcher,
    content: &'a str,
    inherited_conditional: bool,
    via: Option<String>,
    depth: usize,
    visited: &'a mut HashSet<String>,
    delegations: &'a mut Vec<Delegation>,
    dynamic_sources: &'a mut usize,
    parse_failed: &'a mut bool,
    remaining: &'a mut usize,
    sources_truncated: &'a mut bool,
) -> Pin<Box<dyn Future<Output = ()> + Send + 'a>> {
    Box::pin(async move {
        let program = match kaish_kernel::parser::parse(content) {
            Ok(p) => p,
            Err(_) => {
                *parse_failed = true;
                return;
            }
        };

        let mut refs = Vec::new();
        collect_stmt_list(&program.statements, inherited_conditional, &mut refs);

        let vfs = dispatcher.kernel().vfs();
        let rc_prefix = format!("{}/", paths::RC_ROOT);
        for src in refs {
            if *remaining == 0 {
                *sources_truncated = true;
                break;
            }
            *remaining -= 1;
            let SourceRef::Static { raw, conditional } = src else {
                *dynamic_sources += 1;
                continue;
            };
            if raw.is_empty() || raw.chars().any(char::is_control) {
                *dynamic_sources += 1;
                continue;
            }
            let absolute = raw.starts_with('/');
            let path = if absolute { normalize_abs_path(&raw) } else { raw.clone() };
            let mut child = None;
            let status = if !absolute {
                DelegationStatus::Relative
            } else if !path.starts_with(&rc_prefix) {
                DelegationStatus::External
            } else if !path.ends_with(".kai") || raw.split('/').any(|part| part == "..") {
                // Lexical normalization cannot account for symlinks before `..`.
                DelegationStatus::Uninspected
            } else if visited.contains(&path) {
                DelegationStatus::Cycle
            } else if depth >= MAX_SOURCE_DEPTH {
                DelegationStatus::DepthLimit
            } else {
                match vfs.read_all(Path::new(&path)).await {
                    Ok(bytes) => match String::from_utf8(bytes) {
                        Ok(body) => {
                            child = Some(body);
                            DelegationStatus::Ok
                        }
                        Err(_) => DelegationStatus::Unreadable,
                    },
                    Err(VfsError::NotFound(_) | VfsError::NoMountPoint(_)) => DelegationStatus::Missing,
                    Err(_) => DelegationStatus::Unreadable,
                }
            };
            push_unique_delegation(delegations, Delegation {
                kind: DelegationKind::Source,
                path: path.clone(),
                raw_target: (raw != path).then_some(raw),
                conditional,
                shared: is_shared_lib(&path),
                status,
                via: via.clone(),
            });
            if let Some(body) = child {
                visited.insert(path.clone());
                inspect_source_body(
                    dispatcher, &body, conditional, Some(path.clone()), depth + 1,
                    visited, delegations, dynamic_sources, parse_failed, remaining, sources_truncated,
                ).await;
                visited.remove(&path);
            }
        }
    })
}

fn push_unique_delegation(list: &mut Vec<Delegation>, item: Delegation) {
    if !list.iter().any(|existing| {
        existing.kind == item.kind
            && existing.path == item.path
            && existing.conditional == item.conditional
            && existing.status == item.status
            && existing.via == item.via
    }) {
        list.push(item);
    }
}

fn is_shared_lib(path: &str) -> bool {
    path.starts_with(&format!("{}/lib/", paths::RC_ROOT))
}

fn normalize_abs_path(path: &str) -> String {
    let mut parts: Vec<&str> = Vec::new();
    for seg in path.split('/') {
        match seg {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            s => parts.push(s),
        }
    }
    format!("/{}", parts.join("/"))
}

enum SourceRef {
    Static { raw: String, conditional: bool },
    Dynamic,
}

fn collect_stmt_list(stmts: &[Stmt], conditional: bool, out: &mut Vec<SourceRef>) {
    for stmt in stmts {
        collect_stmt(stmt, conditional, out);
    }
}

fn collect_stmt(stmt: &Stmt, conditional: bool, out: &mut Vec<SourceRef>) {
    match stmt {
        Stmt::Command(cmd) => collect_command(cmd, conditional, out),
        Stmt::Pipeline(pipe) => {
            for stage in &pipe.stages {
                match stage {
                    PipelineStage::Command(cmd) => collect_command(cmd, conditional, out),
                    PipelineStage::Compound(inner) => collect_stmt(inner, conditional, out),
                    _ => {}
                }
            }
        }
        Stmt::If(if_stmt) => {
            collect_expr(&if_stmt.condition, true, out);
            collect_stmt_list(&if_stmt.then_branch, true, out);
            if let Some(else_branch) = &if_stmt.else_branch {
                collect_stmt_list(else_branch, true, out);
            }
        }
        Stmt::For(for_loop) => {
            for item in &for_loop.items {
                collect_expr(item, true, out);
            }
            collect_stmt_list(&for_loop.body, true, out);
        }
        Stmt::While(while_loop) => {
            collect_expr(&while_loop.condition, true, out);
            collect_stmt_list(&while_loop.body, true, out);
        }
        Stmt::Case(case_stmt) => {
            collect_expr(&case_stmt.expr, conditional, out);
            for branch in &case_stmt.branches {
                collect_stmt_list(&branch.body, true, out);
            }
        }
        Stmt::Group(stmts) => collect_stmt_list(stmts, conditional, out),
        Stmt::Redirected { body, redirects } => {
            collect_redirects(redirects, conditional, out);
            collect_stmt(body, conditional, out);
        }
        Stmt::AndChain { left, right } | Stmt::OrChain { left, right } => {
            collect_stmt(left, conditional, out);
            collect_stmt(right, true, out);
        }
        Stmt::EnvScoped { assignments, body } => {
            for assign in assignments {
                collect_expr(&assign.value, conditional, out);
            }
            collect_stmt(body, conditional, out);
        }
        Stmt::Not(inner) => collect_stmt(inner, conditional, out),
        Stmt::ToolDef(def) => collect_stmt_list(&def.body, true, out),
        Stmt::Assignment(assign) => collect_expr(&assign.value, conditional, out),
        Stmt::Return(Some(expr)) | Stmt::Exit(Some(expr)) => collect_expr(expr, conditional, out),
        Stmt::Test(test) => collect_test_expr(test, conditional, out),
        Stmt::Break(_)
        | Stmt::Continue(_)
        | Stmt::Return(None)
        | Stmt::Exit(None)
        | Stmt::Arith(_)
        | Stmt::Empty
        | _ => {}
    }
}

fn collect_command(cmd: &Command, conditional: bool, out: &mut Vec<SourceRef>) {
    if cmd.name == "source" || cmd.name == "." {
        let first_pos = cmd.args.iter().find_map(|arg| match arg {
            Arg::DoubleDash => None,
            Arg::Positional(expr) => Some(expr),
            _ => None,
        });
        match first_pos.and_then(static_literal_string) {
            Some(raw) => out.push(SourceRef::Static { raw, conditional }),
            None => out.push(SourceRef::Dynamic),
        }
    }

    for arg in &cmd.args {
        match arg {
            Arg::Positional(expr)
            | Arg::Named { value: expr, .. }
            | Arg::WordAssign { value: expr, .. }
            | Arg::ShortNamed { value: expr, .. } => collect_expr(expr, true, out),
            _ => {}
        }
    }
    collect_redirects(&cmd.redirects, true, out);
}

fn collect_redirects(redirects: &[Redirect], conditional: bool, out: &mut Vec<SourceRef>) {
    for r in redirects {
        collect_expr(&r.target, conditional, out);
    }
}

fn collect_expr(expr: &Expr, conditional: bool, out: &mut Vec<SourceRef>) {
    match expr {
        Expr::CommandSubst(stmts) => collect_stmt_list(stmts, true, out),
        Expr::Command(cmd) => collect_command(cmd, conditional, out),
        Expr::Interpolated(parts) => collect_string_parts(parts, out),
        Expr::HereDocBody { parts, .. } => {
            for p in parts {
                collect_string_part(&p.part, out);
            }
        }
        Expr::VarWithDefault { default, .. } => collect_string_parts(default, out),
        Expr::Not(inner) => collect_expr(inner, conditional, out),
        Expr::BinaryOp { left, right, .. } => {
            collect_expr(left, conditional, out);
            collect_expr(right, true, out);
        }
        Expr::Test(test) => collect_test_expr(test, conditional, out),
        _ => {}
    }
}

fn collect_string_parts(parts: &[StringPart], out: &mut Vec<SourceRef>) {
    for part in parts {
        collect_string_part(part, out);
    }
}

fn collect_string_part(part: &StringPart, out: &mut Vec<SourceRef>) {
    match part {
        StringPart::CommandSubst(stmts) => collect_stmt_list(stmts, true, out),
        StringPart::VarWithDefault { default, .. } => collect_string_parts(default, out),
        _ => {}
    }
}

fn collect_test_expr(test: &TestExpr, conditional: bool, out: &mut Vec<SourceRef>) {
    match test {
        TestExpr::FileTest { path, .. } => collect_expr(path, conditional, out),
        TestExpr::StringTest { value, .. } => collect_expr(value, conditional, out),
        TestExpr::Comparison { left, right, .. } | TestExpr::In { left, right } | TestExpr::NotIn { left, right } => {
            collect_expr(left, conditional, out);
            collect_expr(right, conditional, out);
        }
        TestExpr::And { left, right } | TestExpr::Or { left, right } => {
            collect_test_expr(left, conditional, out);
            collect_test_expr(right, true, out);
        }
        TestExpr::Not { expr } => collect_test_expr(expr, conditional, out),
        _ => {}
    }
}

fn static_literal_string(expr: &Expr) -> Option<String> {
    match expr {
        Expr::Literal(Value::String(s)) => Some(s.clone()),
        Expr::Interpolated(parts) => {
            let mut buf = String::new();
            for p in parts {
                match p {
                    StringPart::Literal(s) => buf.push_str(s),
                    _ => return None,
                }
            }
            Some(buf)
        }
        _ => None,
    }
}

impl RcPlan {
    pub(crate) fn render_text(&self) -> String {
        let mut lines = Vec::new();
        let target_line = match &self.resolved_as {
            TargetKind::Character { name, retired: true } => {
                format!("rc plan: character '{name}' (retired) → {}", self.rc_root)
            }
            TargetKind::Character { name, retired: false } => {
                format!("rc plan: character '{name}' → {}", self.rc_root)
            }
            TargetKind::RcDir => format!("rc plan: rc dir '{}' ({})", self.rc_dir, self.rc_root),
        };
        lines.push(target_line);

        let placement = match self.session_placement {
            SessionPlacement::Kernel => "kernel (default)",
            SessionPlacement::Client => "client (rc.toml)",
        };
        lines.push(format!("session placement: {placement}"));
        lines.push(format!("has_create_scripts: {}", self.has_create_scripts));
        lines.extend(PLAN_NOTES.iter().map(|note| format!("note: {note}")));

        if self.verbs.is_empty() {
            lines.push(String::new());
            lines.push("(no lifecycle scripts)".to_string());
            return lines.join("\n");
        }

        for verb in &self.verbs {
            lines.push(String::new());
            let count = verb.scripts.len();
            let noun = if count == 1 { "script" } else { "scripts" };
            lines.push(format!("{} ({count} {noun}):", verb.verb));
            if verb.scripts.is_empty() {
                lines.push("  (no scripts)".to_string());
                continue;
            }
            for script in &verb.scripts {
                let mut head = format!("  {:02}. {}", script.order, script.path);
                if let Some(raw) = &script.symlink_target {
                    let shared = if is_shared_lib(&script.resolved_path) {
                        "shared symlink"
                    } else {
                        "symlink"
                    };
                    head.push_str(&format!(" → {} ({shared}, raw: {raw})", script.resolved_path));
                }
                lines.push(head);

                for del in &script.delegations {
                    if del.kind == DelegationKind::Symlink {
                        continue;
                    }
                    let reach = if del.conditional { "conditional" } else { "top-level" };
                    let mut tags = vec![reach];
                    if del.shared {
                        tags.push("shared");
                    }
                    if del.status != DelegationStatus::Ok {
                        tags.push(del.status.as_str());
                    }
                    let via_suffix = match &del.via {
                        Some(parent) => format!(" (via {parent})"),
                        None => String::new(),
                    };
                    lines.push(format!(
                        "      sources [{}]: {}{via_suffix}",
                        tags.join(", "),
                        del.path
                    ));
                }

                if script.sources_truncated {
                    lines.push("      source inspection truncated: plan reference limit reached".to_string());
                }
                if script.dynamic_sources > 0 {
                    lines.push(format!(
                        "      sources [dynamic, runtime-determined]: {}",
                        script.dynamic_sources
                    ));
                }
                if script.parse_failed {
                    lines.push(
                        "      warning: kaish parse failed; static delegations could not be inspected"
                            .to_string(),
                    );
                }
            }
        }

        lines.join("\n")
    }

    pub(crate) fn to_json(&self) -> serde_json::Value {
        let (resolved_as, character, retired) = match &self.resolved_as {
            TargetKind::Character { name, retired } => {
                ("character", serde_json::Value::String(name.clone()), Some(*retired))
            }
            TargetKind::RcDir => ("rc_dir", serde_json::Value::Null, None),
        };
        let session_placement = match self.session_placement {
            SessionPlacement::Kernel => "kernel",
            SessionPlacement::Client => "client",
        };
        let verbs: Vec<serde_json::Value> = self
            .verbs
            .iter()
            .map(|v| {
                let scripts: Vec<serde_json::Value> = v
                    .scripts
                    .iter()
                    .map(|s| {
                        let delegations: Vec<serde_json::Value> = s
                            .delegations
                            .iter()
                            .map(|d| {
                                serde_json::json!({
                                    "kind": d.kind.as_str(),
                                    "path": d.path,
                                    "raw_target": d.raw_target,
                                    "conditional": d.conditional,
                                    "shared": d.shared,
                                    "status": d.status.as_str(),
                                    "via": d.via,
                                })
                            })
                            .collect();
                        serde_json::json!({
                            "order": s.order,
                            "sort_key": s.sort_key,
                            "name": s.name,
                            "path": s.path,
                            "symlink_target": s.symlink_target,
                            "resolved_path": s.resolved_path,
                            "delegations": delegations,
                            "dynamic_sources": s.dynamic_sources,
                            "parse_failed": s.parse_failed,
                            "sources_truncated": s.sources_truncated,
                        })
                    })
                    .collect();
                serde_json::json!({
                    "verb": v.verb,
                    "dir": v.dir,
                    "scripts": scripts,
                })
            })
            .collect();

        serde_json::json!({
            "target": self.target,
            "resolved_as": resolved_as,
            "character": character,
            "retired": retired,
            "rc_dir": self.rc_dir,
            "rc_root": self.rc_root,
            "session_placement": session_placement,
            "has_create_scripts": self.has_create_scripts,
            "notes": PLAN_NOTES,
            "verb_filter": self.verb_filter,
            "verbs": verbs,
        })
    }
}
