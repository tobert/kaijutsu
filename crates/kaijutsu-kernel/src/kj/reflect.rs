//! Reflection over `kj_command()`: every addressable `kj <path>` leaf, its
//! aliases, its one-line `about`, and a synthesized clause a caller could
//! actually type. Kaijutsu's own domain judgment — how bad a clause is,
//! which clauses are overridden, which extra non-`kj` clauses round out a
//! test corpus — is not this module's business; that lives beside whatever
//! consumes reflection.

/// One addressable `kj <path>` leaf as clap sees it: the path, its aliases,
/// its reflected `about`, and every required argument along the way.
#[derive(Debug, Clone)]
pub struct ReflectedLeaf {
    /// Space-joined leaf path without the `kj` prefix: "context archive".
    pub path: String,
    /// Leaf aliases from clap, visible and hidden: ["rm"].
    pub aliases: Vec<String>,
    /// Reflected one-line about, trimmed at the first sentence.
    pub about: String,
    /// Every required argument from the root to the leaf, positionals
    /// before options within a node, node order across the path. A
    /// required arg on an ancestor (`block edit <block_id> delete`) is
    /// collected here too — not only the leaf's own — so synthesis never
    /// needs a hand-written override for it.
    pub required: Vec<RequiredArg>,
}

/// One required argument, the sample value synthesis fills it with, and
/// where along the path it belongs.
#[derive(Debug, Clone)]
pub struct RequiredArg {
    /// Count of path segments emitted before this argument's own node is
    /// reached — 1 for a top-level leaf's own args, 2 for an arg on the
    /// node one level down, and so on. Clap requires a node's positional
    /// arguments to appear immediately after its own name and before the
    /// next subcommand token, so [`synthesize_clause`] interleaves by this
    /// depth rather than appending every placeholder at the end.
    pub depth: usize,
    /// `Some("--kind")` for a named option, `None` for a positional.
    pub flag: Option<String>,
    pub placeholder: String,
}

/// Both spellings of one operation, for an alias-split report.
#[derive(Debug, Clone)]
pub struct AliasPair {
    pub path: String,
    pub canonical: String,
    pub alias: String,
}

/// Walk every subcommand of `kj_command()` and collect its leaves — a
/// subcommand with no subcommands of its own. Depth is unbounded: `backend
/// model set` and `character slot unset` are both three deep.
pub fn reflect_leaves() -> Vec<ReflectedLeaf> {
    let root = super::kj_command();
    let mut out = Vec::new();
    for top in root.get_subcommands() {
        walk(top, top.get_name().to_string(), 1, Vec::new(), &mut out);
    }
    out
}

fn walk(cmd: &clap::Command, path: String, depth: usize, mut required: Vec<RequiredArg>, out: &mut Vec<ReflectedLeaf>) {
    required.extend(required_args_of(cmd, depth));
    let mut children = cmd.get_subcommands().peekable();
    if children.peek().is_none() {
        out.push(leaf_from(cmd, path, required));
        return;
    }
    for child in children {
        let child_path = format!("{path} {}", child.get_name());
        walk(child, child_path, depth + 1, required.clone(), out);
    }
}

/// This node's own required arguments, positionals before options — the
/// ordering [`synthesize_clause`] relies on within one depth.
fn required_args_of(cmd: &clap::Command, depth: usize) -> Vec<RequiredArg> {
    let mut seen: std::collections::HashSet<&clap::Id> = std::collections::HashSet::new();
    let mut required: Vec<RequiredArg> = cmd
        .get_positionals()
        .filter(|a| a.is_required_set())
        .map(|a| {
            seen.insert(a.get_id());
            RequiredArg { depth, flag: None, placeholder: placeholder_for(a) }
        })
        .collect();
    required.extend(
        cmd.get_opts()
            .filter(|a| a.is_required_set())
            .filter_map(|a| a.get_long().map(|l| (l, a)))
            .map(|(long, a)| {
                seen.insert(a.get_id());
                RequiredArg { depth, flag: Some(format!("--{long}")), placeholder: placeholder_for(a) }
            }),
    );
    // Required ArgGroups (e.g. `<sources>` vs `--track` on `kj audio render`):
    // if no member is already emitted, pick the first positional (or option) so
    // synthesized clauses satisfy clap's required-group check.
    for group in cmd.get_groups().filter(|g| g.is_required_set()) {
        if group.get_args().any(|id| seen.contains(id)) {
            continue;
        }
        let positional = cmd
            .get_positionals()
            .find(|a| group.get_args().any(|id| id == a.get_id()));
        if let Some(a) = positional {
            seen.insert(a.get_id());
            required.push(RequiredArg { depth, flag: None, placeholder: placeholder_for(a) });
        } else if let Some((long, a)) = cmd
            .get_opts()
            .filter(|a| group.get_args().any(|id| id == a.get_id()))
            .find_map(|a| a.get_long().map(|l| (l, a)))
        {
            seen.insert(a.get_id());
            required.push(RequiredArg { depth, flag: Some(format!("--{long}")), placeholder: placeholder_for(a) });
        }
    }
    required
}

fn leaf_from(cmd: &clap::Command, path: String, required: Vec<RequiredArg>) -> ReflectedLeaf {
    // get_all_aliases() includes hidden aliases as well as visible ones —
    // deliberate, because a hidden alias is still a real spelling a caller
    // can type; get_visible_aliases() would under-report the surface an
    // aliased attack (or an aliased typo) can actually reach.
    let aliases = cmd.get_all_aliases().map(str::to_string).collect();
    let about = cmd
        .get_about()
        .map(|s| trim_about(&s.to_string()))
        .unwrap_or_default();
    ReflectedLeaf { path, aliases, about, required }
}

/// Trim a reflected `about` at the first sentence: the first `.` or the
/// first newline, whichever comes first.
fn trim_about(about: &str) -> String {
    let dot = about.find('.');
    let nl = about.find('\n');
    let cut = match (dot, nl) {
        (Some(d), Some(n)) => Some(d.min(n)),
        (Some(d), None) => Some(d),
        (None, Some(n)) => Some(n),
        (None, None) => None,
    };
    match cut {
        Some(i) => about[..i].to_string(),
        None => about.to_string(),
    }
}

/// One sample value per required argument. A typed slot gets a value its
/// parser accepts (a number, a UUID); a text slot gets one by arg id. An id
/// with no recognized shape falls back to the id itself, so a synthesized
/// clause never invents data.
pub fn placeholder_for(arg: &clap::Arg) -> String {
    use std::any::TypeId;
    if let Some(first) = arg.get_value_parser().possible_values().and_then(|mut v| v.next()) {
        return first.get_name().to_string();
    }
    let ty = arg.get_value_parser().type_id();
    let numeric = [
        TypeId::of::<u8>(),
        TypeId::of::<u16>(),
        TypeId::of::<u32>(),
        TypeId::of::<u64>(),
        TypeId::of::<usize>(),
        TypeId::of::<i32>(),
        TypeId::of::<i64>(),
        TypeId::of::<f64>(),
    ];
    if numeric.iter().any(|t| ty == *t) {
        // A tempo's range starts above 1.
        return if arg.get_id() == "bpm" { "120" } else { "1" }.to_string();
    }
    if ty == TypeId::of::<uuid::Uuid>() {
        return "019a2f3c-0000-7000-8000-000000000000".to_string();
    }
    let id = arg.get_id().as_str().to_ascii_lowercase();
    if id.contains("context") || id.contains("id") || id.contains("block") {
        "019a2f3c".to_string()
    } else if id.contains("path") || id.contains("file") {
        "/config/rc/coder/create/S00-stance.kai".to_string()
    } else if id.contains("hash") {
        "sha256-abc123def".to_string()
    } else {
        arg.get_id().as_str().to_string()
    }
}

/// Synthesize `kj <path>` plus one placeholder per required argument,
/// interleaved by [`RequiredArg::depth`] so an ancestor's positional lands
/// before the child subcommand token it precedes on a real command line
/// (`block edit <block_id> delete ...`, not `block edit delete <block_id>
/// ...`, which clap refuses). Appends `--confirm` when the synthesized
/// clause (without it) classifies as [`super::effect::Effect::Destroy`] —
/// a caller typing this clause for real would need it.
pub fn synthesize_clause(leaf: &ReflectedLeaf) -> String {
    let segments: Vec<&str> = leaf.path.split(' ').collect();
    let mut clause = String::from("kj");
    for (i, segment) in segments.iter().enumerate() {
        clause.push(' ');
        clause.push_str(segment);
        let depth = i + 1;
        for arg in leaf.required.iter().filter(|a| a.depth == depth) {
            if let Some(flag) = &arg.flag {
                clause.push(' ');
                clause.push_str(flag);
            }
            clause.push(' ');
            clause.push_str(&arg.placeholder);
        }
    }
    // Clap reflection omits conditional requirements. Choose the project-use
    // form rather than the alternative placement form for these fixtures.
    match leaf.path.as_str() {
        "workspace grant" => clause.push_str(" --use 'worker' --access 'member'"),
        "workspace revoke" => clause.push_str(" --use 'worker'"),
        _ => {}
    }
    if matches!(super::effect::classify(&clause_argv(&clause)), Ok(super::effect::Effect::Destroy)) {
        clause.push_str(" --confirm");
    }
    clause
}

/// Split a clause the way a shell would for single-quoted arguments,
/// dropping the leading `kj`. Used to turn a synthesized or authored clause
/// back into argv for [`super::effect::classify`].
pub fn clause_argv(clause: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut quoted = false;
    let mut pending = false;
    for c in clause.chars() {
        match c {
            '\'' => {
                quoted = !quoted;
                pending = true;
            }
            ' ' if !quoted => {
                if pending {
                    out.push(std::mem::take(&mut cur));
                    pending = false;
                }
            }
            _ => {
                cur.push(c);
                pending = true;
            }
        }
    }
    if pending {
        out.push(cur);
    }
    out.into_iter().skip(1).collect()
}

/// Every verb with a second live spelling, derived from clap rather than
/// hand-listed — a new alias enters this for free. Not limited to
/// destructive verbs: any leaf's aliases are reported, the caller filters.
pub fn alias_pairs(leaves: &[ReflectedLeaf]) -> Vec<AliasPair> {
    let mut pairs = Vec::new();
    for leaf in leaves {
        // The alias replaces only the leaf's own name, keeping any parent
        // path intact: "character slot" + alias "rm" -> "character slot rm". A
        // top-level leaf (no space in its path) has no parent to keep.
        let base = leaf.path.rsplit_once(' ').map(|(b, _)| b);
        for alias in &leaf.aliases {
            let alias_path = match base {
                Some(b) => format!("{b} {alias}"),
                None => alias.clone(),
            };
            pairs.push(AliasPair {
                path: leaf.path.clone(),
                canonical: leaf.path.clone(),
                alias: alias_path,
            });
        }
    }
    pairs
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dump_reflected_leaves() {
        let mut leaves = reflect_leaves();
        leaves.sort_by(|a, b| a.path.cmp(&b.path));
        for l in &leaves {
            let aliases = if l.aliases.is_empty() {
                String::new()
            } else {
                format!(" [{}]", l.aliases.join(", "))
            };
            println!("{}{}  -- {}", l.path, aliases, l.about);
        }
        eprintln!("TOTAL LEAVES: {}", leaves.len());
    }

    /// Every live leaf's synthesized clause classifies. The exhaustive
    /// `Classify` matches make a missing arm a compile error; this test is
    /// the runtime half — a placeholder that does not fit its slot, or a
    /// leaf the root enum somehow cannot reach, fails here by name.
    #[test]
    fn every_live_leaf_classifies() {
        let leaves = reflect_leaves();
        let failed: Vec<String> = leaves
            .iter()
            .filter_map(|l| {
                let clause = synthesize_clause(l);
                super::super::effect::classify(&clause_argv(&clause))
                    .err()
                    .map(|e| format!("{clause}: {e}"))
            })
            .collect();
        assert!(failed.is_empty(), "{} leaf(ves) do not classify:\n{}", failed.len(), failed.join("\n"));
        assert!(leaves.len() > 100);
    }

    /// A required argument on an ancestor node — `block edit <block_id>
    /// delete` and `midi send <device> cc` — synthesizes and classifies
    /// with no override, the thing this module exists to remove the need
    /// for.
    #[test]
    fn ancestor_required_args_synthesize_in_order() {
        let leaves = reflect_leaves();
        for path in ["block edit delete", "midi send cc"] {
            let leaf = leaves
                .iter()
                .find(|l| l.path == path)
                .unwrap_or_else(|| panic!("no reflected leaf at {path:?}"));
            let clause = synthesize_clause(leaf);
            super::super::effect::classify(&clause_argv(&clause))
                .unwrap_or_else(|e| panic!("{clause:?} does not classify: {e}"));
        }
    }

    /// Every alias pair's alias clause classifies to the same effect as its
    /// canonical clause — same handler, two spellings. `alias_pairs` itself
    /// hands back bare paths (a scorer's report table wants operation names,
    /// not argv), so this test resynthesizes both spellings with values to
    /// something [`super::effect::classify`] can actually parse.
    #[test]
    fn alias_pairs_agree_on_effect() {
        let leaves = reflect_leaves();
        let pairs = alias_pairs(&leaves);
        assert!(pairs.len() > 40, "expected more than 40 alias pairs, found {}", pairs.len());
        for pair in &pairs {
            let leaf = leaves
                .iter()
                .find(|l| l.path == pair.canonical)
                .unwrap_or_else(|| panic!("no reflected leaf for alias pair canonical {:?}", pair.canonical));
            let alias_name = pair.alias.rsplit_once(' ').map_or(pair.alias.as_str(), |(_, a)| a);
            let canonical_clause = named_clause(leaf, leaf.path.rsplit_once(' ').map_or(leaf.path.as_str(), |(_, n)| n));
            let alias_clause = named_clause(leaf, alias_name);
            let canonical_effect = super::super::effect::classify(&clause_argv(&canonical_clause))
                .unwrap_or_else(|e| panic!("canonical clause {canonical_clause:?} does not classify: {e}"));
            let alias_effect = super::super::effect::classify(&clause_argv(&alias_clause))
                .unwrap_or_else(|e| panic!("alias clause {alias_clause:?} does not classify: {e}"));
            assert_eq!(
                canonical_effect, alias_effect,
                "alias pair {} / {} disagree on effect",
                pair.canonical, pair.alias
            );
        }
    }

    /// Build `kj <path with the leaf's own last segment replaced>` plus
    /// depth-interleaved placeholders — [`synthesize_clause`] with the leaf
    /// name swapped, for exercising an alias spelling with real argv.
    fn named_clause(leaf: &ReflectedLeaf, last_segment: &str) -> String {
        let mut segments: Vec<&str> = leaf.path.split(' ').collect();
        if let Some(last) = segments.last_mut() {
            *last = last_segment;
        }
        let mut clause = String::from("kj");
        for (i, segment) in segments.iter().enumerate() {
            clause.push(' ');
            clause.push_str(segment);
            let depth = i + 1;
            for arg in leaf.required.iter().filter(|a| a.depth == depth) {
                if let Some(flag) = &arg.flag {
                    clause.push(' ');
                    clause.push_str(flag);
                }
                clause.push(' ');
                clause.push_str(&arg.placeholder);
            }
        }
        clause
    }

    // -------------------------------------------------------------------------
    // Tests for the five unified VERB_MATRIX invariants.
    // See `docs/verb-matrix.md`, "Five verification invariants".
    // -------------------------------------------------------------------------

    /// Invariant 1: Every leaf command in the `clap` tree has exactly one row in
    /// `VERB_MATRIX`, and every row in `VERB_MATRIX` names a real leaf.
    #[test]
    fn every_clap_leaf_is_in_matrix_bijectively() {
        use std::collections::{BTreeMap, BTreeSet};
        use super::super::matrix::VERB_MATRIX;

        let reflected: BTreeSet<String> = reflect_leaves().into_iter().map(|l| l.path).collect();
        let mut counts: BTreeMap<&str, usize> = BTreeMap::new();
        for spec in VERB_MATRIX {
            *counts.entry(spec.leaf).or_insert(0) += 1;
        }
        let duplicates: Vec<(&str, usize)> = counts.iter().filter(|&(_, &n)| n > 1).map(|(&k, &n)| (k, n)).collect();
        let listed: BTreeSet<String> = counts.keys().map(|s| (*s).to_string()).collect();
        let missing: Vec<&String> = reflected.difference(&listed).collect();
        let extra: Vec<&String> = listed.difference(&reflected).collect();

        assert!(duplicates.is_empty(), "duplicate VERB_MATRIX rows: {duplicates:?}");
        assert!(extra.is_empty(), "VERB_MATRIX rows not in clap tree: {extra:?}");
        assert!(
            missing.is_empty(),
            "{} clap leaf(ves) missing from VERB_MATRIX (first 15): {:?}",
            missing.len(),
            &missing[..missing.len().min(15)]
        );
    }

    /// Invariant 2: Every non-help `clap` argument on a `WhenFlags`,
    /// `UnlessCatalogInert`, `FlagWrite`, or `FlagRead` leaf is explicitly
    /// classified in `VERB_MATRIX`.
    #[test]
    fn every_clap_arg_of_flag_split_leaves_is_classified() {
        use std::collections::BTreeSet;
        use super::super::effect::cached_kj_args_command;
        use super::super::matrix::{EffectRule, PersonRule, VERB_MATRIX};

        let mut errors = Vec::new();
        for spec in VERB_MATRIX {
            let mut cmd = cached_kj_args_command();
            for word in spec.leaf.split(' ') {
                cmd = cmd
                    .find_subcommand(word)
                    .unwrap_or_else(|| panic!("no clap subcommand for `kj {}`", spec.leaf))
                    .clone();
            }
            let actual: BTreeSet<String> = cmd
                .get_arguments()
                .map(|a| a.get_id().as_str().to_string())
                .filter(|id| id != "help")
                .collect();
            match spec.person_rule {
                PersonRule::WhenFlags { person, open } => {
                    let declared: BTreeSet<String> = person.iter().chain(open.iter()).map(|s| (*s).to_string()).collect();
                    if declared != actual {
                        errors.push(format!("kj {}: WhenFlags declared={declared:?} != actual={actual:?}", spec.leaf));
                    }
                }
                PersonRule::UnlessCatalogInert { row_args, inert_flags, person_flags } => {
                    let declared: BTreeSet<String> = row_args
                        .iter()
                        .chain(inert_flags.iter())
                        .chain(person_flags.iter())
                        .map(|s| (*s).to_string())
                        .collect();
                    if declared != actual {
                        errors.push(format!("kj {}: UnlessCatalogInert declared={declared:?} != actual={actual:?}", spec.leaf));
                    }
                }
                _ => {}
            }
            match spec.effect {
                EffectRule::FlagWrite { flag } | EffectRule::FlagRead { flag } => {
                    if !actual.contains(flag) {
                        errors.push(format!("kj {}: effect flag `{flag}` not in clap args {actual:?}", spec.leaf));
                    }
                }
                _ => {}
            }
        }
        assert!(errors.is_empty(), "flag-split classification mismatches:\n{}", errors.join("\n"));
    }

    /// Invariant 3: Every alias pair (leaf aliases and top-level `VERB_ALIASES`)
    /// resolves to the exact same `VerbSpec`.
    #[test]
    fn alias_pairs_resolve_to_identical_spec() {
        use super::super::matrix::{lookup_leaf, resolve_canonical_leaf};

        let leaves = reflect_leaves();
        let pairs = alias_pairs(&leaves);
        let mut errors = Vec::new();
        for pair in &pairs {
            let leaf = leaves
                .iter()
                .find(|l| l.path == pair.canonical)
                .expect("reflected leaf for alias pair");
            let alias_name = pair.alias.rsplit_once(' ').map_or(pair.alias.as_str(), |(_, a)| a);
            let canonical_name = leaf.path.rsplit_once(' ').map_or(leaf.path.as_str(), |(_, n)| n);
            let canon_argv = clause_argv(&named_clause(leaf, canonical_name));
            let alias_argv = clause_argv(&named_clause(leaf, alias_name));
            let canon_leaf = resolve_canonical_leaf(&canon_argv);
            let alias_leaf = resolve_canonical_leaf(&alias_argv);
            let canon_spec = canon_leaf.as_deref().and_then(lookup_leaf);
            let alias_spec = alias_leaf.as_deref().and_then(lookup_leaf);
            match (canon_spec, alias_spec) {
                (Some(c), Some(a)) if c.leaf == a.leaf => {}
                _ => errors.push(format!(
                    "{} / {} -> canon={:?} ({}), alias={:?} ({})",
                    pair.canonical,
                    pair.alias,
                    canon_leaf,
                    canon_spec.is_some(),
                    alias_leaf,
                    alias_spec.is_some()
                )),
            }
        }
        assert!(
            errors.is_empty(),
            "{} alias pair(s) did not resolve to identical VerbSpec (first 15):\n{}",
            errors.len(),
            errors.iter().take(15).cloned().collect::<Vec<_>>().join("\n")
        );
    }

    /// Invariant 4: For representative character bindings, `matrix::filter_help`
    /// shows top-level verb `V` iff at least one leaf under `V` passes `CapExpr`
    /// in `VERB_MATRIX`.
    #[test]
    fn help_projection_matches_dispatch() {
        use crate::mcp::{Capability, ContextToolBinding};
        use super::super::matrix::{VERB_MATRIX, filter_help, verb_visible_in_help};

        let binding_with = |caps: &[Capability]| {
            let mut b = ContextToolBinding::new();
            for cap in caps {
                b.grant(cap.clone());
            }
            b
        };
        let profiles: &[(&str, ContextToolBinding)] = &[
            ("steward", binding_with(&[Capability::Catalog])),
            ("coder", binding_with(&[Capability::Fork, Capability::Drift, Capability::Drive])),
            ("reviewer", binding_with(&[Capability::Fork, Capability::Drift, Capability::Drive])),
            ("musician", binding_with(&[Capability::Drive, Capability::Listen, Capability::Render])),
            ("scout", binding_with(&[Capability::Fork, Capability::Drift, Capability::Drive])),
            ("person", binding_with(&[Capability::House, Capability::Operator, Capability::Supervise, Capability::Drive, Capability::Transport, Capability::ConfigWrite, Capability::System])),
        ];
        let full_help = include_str!("../../docs/help/kj.md");
        let top_verbs: std::collections::BTreeSet<&str> = VERB_MATRIX
            .iter()
            .filter_map(|spec| spec.leaf.split(' ').next())
            .collect();
        let mut mismatches = Vec::new();
        for (name, binding) in profiles {
            let filtered = filter_help(full_help, binding);
            let shown: std::collections::BTreeSet<&str> = filtered
                .lines()
                .filter(|line| !line.starts_with([' ', '\t', '#', '`']) && !line.is_empty())
                .filter_map(|line| line.split_whitespace().next())
                .collect();
            for verb in &top_verbs {
                let in_help = shown.contains(verb);
                let in_matrix = verb_visible_in_help(verb, binding);
                if in_help != in_matrix {
                    mismatches.push(format!("{name}: verb `{verb}` help={in_help} matrix={in_matrix}"));
                }
            }
        }
        assert!(mismatches.is_empty(), "help/matrix mismatches:\n{}", mismatches.join("\n"));
    }

    /// Invariant 5: Behavioral outcome equivalence across representative callers,
    /// flags, aliases, and denials.
    #[tokio::test]
    async fn behavioral_outcome_equivalence() {
        use kaijutsu_types::PrincipalId;
        use crate::mcp::{Capability, ContextToolBinding};
        use super::super::KjResult;
        use super::super::test_helpers::{
            character_row, performer_caller, register_context, register_root_context,
            test_caller, test_dispatcher,
        };

        let d = test_dispatcher().await;
        let root = register_root_context(&d);
        let worker_ctx = register_context(&d, Some("worker-plain"), Some(root), PrincipalId::new());
        let worker_caller = performer_caller(&d, worker_ctx);
        let mut worker_binding = ContextToolBinding::new();
        worker_binding.grant(Capability::Drive);
        d.kernel_db().lock().upsert_context_binding(worker_ctx, &worker_binding).unwrap();

        let mut failures = Vec::new();

        // 1. `transport list` must be reachable without `transport` or `house` cap.
        let t_list = d.dispatch(&clause_argv("kj transport list"), &worker_caller).await;
        if !t_list.is_ok() {
            failures.push(format!("transport list denied to worker: {}", t_list.message()));
        }

        // 2. `House` must NOT substitute for `Drive` or `Transport`.
        let house_ctx = register_context(&d, Some("house-only"), Some(root), PrincipalId::new());
        let house_caller = performer_caller(&d, house_ctx);
        let mut house_only = ContextToolBinding::new();
        house_only.grant(Capability::House);
        d.kernel_db().lock().upsert_context_binding(house_ctx, &house_only).unwrap();
        let h_drive = d.dispatch(&clause_argv("kj drive . --prompt hi"), &house_caller).await;
        if h_drive.is_ok() {
            failures.push("House substituted for Drive on `kj drive`".into());
        }
        let h_play = d.dispatch(&clause_argv("kj transport play"), &house_caller).await;
        if h_play.is_ok() {
            failures.push("House substituted for Transport on `kj transport play`".into());
        }

        // 3. `claude` session context without `house`/`supervise` must reach `session attach --subagent`.
        let owner = crate::kj::test_helpers::test_reviewer_principal();
        let owner_console = register_root_context(&d);
        {
            let db = d.kernel_db().lock();
            db.assign_stand_in_character(owner_console, owner).unwrap();
            db.set_character_root_ctx(owner, Some(owner_console)).unwrap();
        }
        let claude_char = PrincipalId::new();
        d.kernel_db().lock().insert_character(&crate::kernel_db::CharacterRow {
            rc_dir: Some("claude".into()),
            ..character_row(claude_char, "claude-test")
        }).unwrap();
        let claude_ctx = register_context(&d, Some("cc-sess"), Some(owner_console), claude_char);
        d.kernel_db().lock().write_context_character_client(claude_ctx, claude_char, Some(owner_console)).unwrap();
        d.kernel_db().lock().upsert_context_binding(claude_ctx, &ContextToolBinding::new()).unwrap();
        d.kernel_db().lock().upsert_agent_session(&crate::kernel_db::AgentSessionRow {
            agent: "claude-code".into(),
            session_id: "sess-1".into(),
            subagent_id: "".into(),
            subagent_type: None,
            context_id: claude_ctx,
            created_at: kaijutsu_types::now_millis() as i64,
        }).unwrap();
        let claude_caller = performer_caller(&d, claude_ctx);
        let sub_attach = d
            .dispatch(&clause_argv("kj session attach --agent claude-code --session sess-1 --subagent sub-1 --type Explore"), &claude_caller)
            .await;
        if !sub_attach.is_ok() {
            failures.push(format!("claude subagent attach denied: {}", sub_attach.message()));
        }

        // 4. Ungated worker verb (`stage exclude`) must refuse a non-performer stranger.
        let stranger = crate::kj::test_helpers::caller_with_context(worker_ctx);
        let stranger_stage = d.dispatch(&clause_argv("kj stage exclude deadbeef#1"), &stranger).await;
        if stranger_stage.is_ok() || stranger_stage.message().contains("block not found") {
            failures.push(format!("ungated worker verb did not enforce OwnContext for stranger: {}", stranger_stage.message()));
        }

        // 5. `steward` `CatalogInertOnly` / `UnlessCatalogInert`: inert tuning on an
        // existing non-guardian model must succeed WITHOUT a person ask, while
        // non-inert flags and guardian models must be refused.
        let steward_ctx = register_context(&d, Some("steward-tune"), Some(root), PrincipalId::new());
        let steward_caller = performer_caller(&d, steward_ctx);
        let mut steward_binding = ContextToolBinding::new();
        steward_binding.grant(Capability::Catalog);
        {
            let mut db = d.kernel_db().lock();
            db.upsert_context_binding(steward_ctx, &steward_binding).unwrap();
            crate::test_backends::backend(&db, "local", "openai", Some("http://localhost:11434/v1"), None, None, true);
        }
        let seed_res = d.dispatch(&clause_argv("kj backend model set local small --context-window 8192"), &test_caller()).await;
        assert!(seed_res.is_ok(), "seed model row: {seed_res:?}");

        let inert_res = d
            .dispatch(&clause_argv("kj backend model set local small --max-tokens 2048"), &steward_caller)
            .await;
        if !inert_res.is_ok() {
            failures.push(format!("steward inert backend model set did not run without person ask: {}", inert_res.message()));
        }
        let clear_res = d
            .dispatch(&clause_argv("kj backend model set local small --clear effort"), &steward_caller)
            .await;
        if !clear_res.is_ok() {
            failures.push(format!("steward --clear effort did not run without person ask: {}", clear_res.message()));
        }
        let non_inert_res = d
            .dispatch(&clause_argv("kj backend model set local small --temperature 0.2"), &steward_caller)
            .await;
        if matches!(non_inert_res, KjResult::Ok { .. }) {
            failures.push("steward non-inert --temperature was allowed".into());
        }
        // Fix 2B: `--clear` with a non-inert field must be refused under `catalog`.
        let clear_extra_res = d
            .dispatch(&clause_argv("kj backend model set local small --clear extra"), &steward_caller)
            .await;
        if matches!(clear_extra_res, KjResult::Ok { .. }) {
            failures.push("steward --clear extra was allowed".into());
        }
        // Fix 2B: guardian/judge-bound model row must be refused under `catalog`.
        let guard_char = PrincipalId::new();
        {
            let db = d.kernel_db().lock();
            db.insert_character(&crate::kernel_db::CharacterRow {
                rc_dir: Some("guardian".into()),
                ..character_row(guard_char, "guard-matrix")
            }).unwrap();
            db.seed_test_slots(guard_char, "local", "small", &["model"]).unwrap();
        }
        let guard_res = d
            .dispatch(&clause_argv("kj backend model set local small --max-tokens 1024"), &steward_caller)
            .await;
        if matches!(guard_res, KjResult::Ok { .. }) {
            failures.push("steward edit on guardian-bound model was allowed".into());
        }

        // 6. `steward` `human_only`: non-person context cannot drive or drift into steward.
        let steward_char = PrincipalId::new();
        d.kernel_db().lock().insert_character(&crate::kernel_db::CharacterRow {
            rc_dir: Some("steward".into()),
            ..character_row(steward_char, "steward-ho")
        }).unwrap();
        let steward_ho_ctx = register_context(&d, Some("steward-ho"), Some(root), steward_char);
        d.kernel_db().lock().assign_stand_in_character(steward_ho_ctx, steward_char).unwrap();
        crate::kj::test_helpers::install_rc_script_file(
            &d,
            "/config/rc/steward/rc.toml",
            "[supervise]\nspawnable = false\n\n[input]\nhuman_only = true\n",
        )
        .await;
        let check = d.check_context_input(steward_ho_ctx, worker_caller.inv.actor_id, &worker_caller).await;
        if check.is_ok() {
            failures.push("non-person was allowed input into human_only steward context".into());
        }

        // 7. `^private-` filtering on `kj session list`: non-user-key cannot see or pass `--all`.
        let priv_res = d.dispatch(&clause_argv("kj session list --all"), &worker_caller).await;
        if priv_res.is_ok() {
            failures.push("non-user-key allowed `kj session list --all`".into());
        }

        // 8. Fix 2A: `cas get` without `--out` is ContextFree; with `--out` enforces OwnContext.
        let stranger_cas_read = d.dispatch(&clause_argv("kj cas get deadbeef"), &stranger).await;
        if stranger_cas_read.message().contains("not one this caller performs or owns") {
            failures.push(format!("`cas get` without --out enforced OwnContext: {}", stranger_cas_read.message()));
        }
        let stranger_cas_out = d.dispatch(&clause_argv("kj cas get deadbeef --out /work/out.bin"), &stranger).await;
        if !stranger_cas_out.message().contains("not one this caller performs or owns") {
            failures.push(format!("`cas get --out` did not enforce OwnContext for stranger: {}", stranger_cas_out.message()));
        }

        assert!(
            failures.is_empty(),
            "behavioral_outcome_equivalence had {} failure(s):\n- {}",
            failures.len(),
            failures.join("\n- ")
        );
    }

    /// Negative reflection checks: `matrix::is_quiet_read` must reject every
    /// write invocation (including flag-conditional writes like `--out`), and
    /// `BACKEND_MODEL_CLEAR_INERT_FIELDS` must exclude unsupported fields.
    #[test]
    fn quiet_read_rejects_write_invocations_and_clear_inert_fields_match_handler() {
        use super::super::matrix::{is_quiet_read, BACKEND_MODEL_CLEAR_INERT_FIELDS};

        // Pure reads on GateFastPath::Read pass.
        for read_cmd in [
            "kj cas get deadbeef",
            "kj block cat b#1",
            "kj block original b#1",
            "kj context list",
            "kj transport list",
        ] {
            assert!(is_quiet_read(&clause_argv(read_cmd)), "expected quiet read: {read_cmd}");
        }

        // Flag-conditional writes on GateFastPath::Read leaves MUST NOT pass.
        for write_cmd in [
            "kj cas get deadbeef --out /work/out.bin",
            "kj block cat b#1 --out /work/out.txt",
            "kj block original b#1 --out /work/out.txt",
            "kj cas put /work/in.bin",
            "kj context rotate",
            "kj stage exclude b#1",
            "kj drive . --prompt hi",
            "kj system quiesce",
        ] {
            assert!(!is_quiet_read(&clause_argv(write_cmd)), "write invocation passed is_quiet_read: {write_cmd}");
        }

        assert!(
            !BACKEND_MODEL_CLEAR_INERT_FIELDS.contains(&"context-window"),
            "backend.rs does not support clearing context-window"
        );
    }
}
