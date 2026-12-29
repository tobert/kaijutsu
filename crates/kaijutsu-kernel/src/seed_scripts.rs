//! Built-in rc lifecycle scripts, embedded at build time and seeded onto
//! the deployed `/config/rc` tree (`~/.config/kaijutsu/config/rc/`) on first boot.
//!
//! A seed whose whole body is a path naming another seed is written as a real
//! symlink, not as a file holding that text — this is the init.d composition
//! format, and `include_dir!` cannot carry a link. See `docs/rc.md`.
//!
//! These are the defaults a fresh kernel bootstraps with:
//!
//! - `/config/rc/<dir>/**` — the directories the shipped characters run
//!   (`person`, `banto`, `collaborator`, `mcp`, `toolie`, `musician`,
//!   `council`, and the rest; `docs/character.md`, "rc"). Most ship an
//!   `S00-stance` `.kai` script that authors instructions, reading `.md` data
//!   when needed, so the kernel-side contract is self-contained (independent of
//!   any per-client CLAUDE.md), a binding loadout, and the prompt-cache recipe
//!   (`kj cache --help`).
//! - `/config/rc/lib/**` — the shared bodies those directories link to, the
//!   hook bodies, `lib/recipes/`, scripts a player runs on demand, and
//!   `lib/attach/`, opt-in per-attach hooks (`S20-cold-cache.kai`).
//!
//! ## Storage
//!
//! rc scripts are **files**, not table rows. The bodies live as real files
//! under `assets/defaults/rc/` (a 1:1 mirror of the `/config/rc` tree),
//! embedded here via [`include_dir!`]. The embedded tree IS the manifest:
//! adding or removing a seed is just adding or removing a file under
//! `assets/defaults/rc/` — no Rust edit. Dispatch reads the deployed files;
//! see `rc/mod.rs`.
//!
//! ## Seed contract — bootstrap-once, not a floor
//!
//! The deployed tree is the **live source of truth**: what you edit (via the
//! in-app `vi`, the file tools, or host `vim`) and what dispatch runs. The
//! embedded defaults bootstrap it **once**, on a genuinely fresh install:
//!
//! - Fresh install (rc tree absent/empty): [`ensure_rc_seed_files`] writes
//!   every embedded default. The server only calls it when the tree is fresh
//!   (see `kaijutsu-server` rpc bootstrap).
//! - Re-open with files intact: untouched. Boot never auto-writes the live
//!   tree again — a script you `rm`'d stays gone, a repo-dropped seed does
//!   not linger or resurrect. Live is truth.
//! - Botched an edit? `kaijutsu-server rc reseed` reinstalls anything
//!   missing from the embedded seed ([`seed_body`]), and `--force` also
//!   restores what differs — recovery without the repo checked out. It runs
//!   off the kernel, so a botched rc script cannot lock you out of the fix.
//!   The scripts are host files, so `git checkout` reaches them too.
//!
//! ## Updating the seed
//!
//! Edit (or add/remove) the asset file under `assets/defaults/rc/` to change
//! what fresh installs bootstrap with. This does not touch already-deployed
//! trees (live is truth); `kaijutsu-server rc reseed [--force]` is the
//! explicit pull.

use include_dir::{include_dir, Dir, DirEntry};

/// The embedded `/config/rc` seed tree — a 1:1 mirror of `assets/defaults/rc/`,
/// embedded at build time. This is the manifest: every `.kai`, `.md`, or
/// `.json` file under it is a seed, keyed by its path.
static RC_SEED_DIR: Dir<'static> = include_dir!("$CARGO_MANIFEST_DIR/../../assets/defaults/rc");

/// The VFS root every rc canonical path lives under. Re-exported from
/// [`kaijutsu_types::paths::RC_ROOT`] — the single source of truth — so this
/// name keeps working for existing callers/doc links without redeclaring the
/// string. The deployed tree (`~/.config/kaijutsu/rc/...`) and the embedded
/// mirror (`assets/defaults/rc/`) drop this prefix (plus the separating `/`)
/// — the host path is `root.join(relpath)`, the embedded lookup key is
/// `relpath`.
pub use kaijutsu_types::paths::RC_ROOT as RC_VFS_ROOT;

/// Strip the `/config/rc/` prefix from a canonical rc path. Returns `None`
/// for a path that isn't under the rc root.
fn rc_relpath(canonical: &str) -> Option<&str> {
    canonical.strip_prefix(RC_VFS_ROOT)?.strip_prefix('/')
}

/// Recursively collect every embedded `.kai`, `.md`, or `.json` seed file as
/// `(canonical /config/rc path, body)`.
fn collect_seeds(dir: &'static Dir<'static>, out: &mut Vec<(String, &'static str)>) {
    for entry in dir.entries() {
        match entry {
            DirEntry::Dir(sub) => collect_seeds(sub, out),
            DirEntry::File(file) => {
                let rel = match file.path().to_str() {
                    Some(r) => r,
                    None => continue, // non-UTF-8 path: not a canonical rc file
                };
                // An rc directory's own `rc.toml` ships with it; a character's
                // `authority.toml` is host-only and never embedded.
                let declaration = rel.rsplit('/').next() == Some(crate::rc::rc_toml::RC_TOML);
                if !(rel.ends_with(".kai") || rel.ends_with(".md") || rel.ends_with(".json") || declaration) {
                    continue;
                }
                let body = file
                    .contents_utf8()
                    .expect("embedded rc seed must be valid UTF-8");
                out.push((format!("{RC_VFS_ROOT}/{rel}"), body));
            }
        }
    }
}

/// The embedded seed set as `(canonical /config/rc path, body)` pairs, derived
/// by walking [`RC_SEED_DIR`]. The path encodes
/// `rc_dir / verb / sort_key / name / ext`; nothing else is stored
/// (provenance comes from the kernel block's principal on write).
pub fn seed_files() -> Vec<(String, &'static str)> {
    let mut out = Vec::new();
    collect_seeds(&RC_SEED_DIR, &mut out);
    out.sort_by(|a, b| a.0.cmp(&b.0));
    out
}

/// The embedded rc directories that no shipped character is named for:
/// `lib/` holds shared bodies, root characters (persons) run `person/`,
/// MCP bridge sessions run `mcp/`, and `collaborator/` ships an opt-in rc
/// directory that bootstrap must not provision as a character.
pub const NON_CHARACTER_RC_DIRS: &[&str] = &["collaborator", "lib", "mcp", "person"];

/// The characters a kernel ships, sorted: one for each top-level directory
/// of the embedded rc seed except [`NON_CHARACTER_RC_DIRS`], named for its
/// directory. A directory added under `assets/defaults/rc/` ships a
/// character without a Rust edit.
pub fn shipped_characters() -> Vec<&'static str> {
    let mut names: Vec<&'static str> = RC_SEED_DIR
        .dirs()
        .filter_map(|dir| dir.path().to_str())
        .filter(|name| !NON_CHARACTER_RC_DIRS.contains(name))
        .collect();
    names.sort_unstable();
    names
}

/// The embedded seed body for one canonical rc path, or `None` if no seed
/// ships for it. Powers `kaijutsu-server rc reseed`: restore-from-default
/// without the repo checked out, and the seed half of `kj rc list`'s
/// in-sync/differs comparison.
pub fn seed_body(canonical_path: &str) -> Option<&'static str> {
    let rel = rc_relpath(canonical_path)?;
    RC_SEED_DIR.get_file(rel).and_then(|f| f.contents_utf8())
}

/// Write the embedded seed tree into `root` (the host dir mounted at
/// `/config/rc`), creating only files that don't already exist. Returns the
/// number of files newly written.
///
/// This is **bootstrap**, not a per-boot floor: the caller invokes it only
/// when the deployed tree is fresh (absent/empty). Within that single call,
/// "write if absent" lets a legacy migration that pre-wrote some files keep
/// them while the rest are filled in.
///
/// Per the crash-over-corruption stance this surfaces I/O errors rather than
/// swallowing them: a half-written seed tree is corruption, and the caller
/// decides whether a fork can proceed without its stance script.
pub fn ensure_rc_seed_files(root: &std::path::Path) -> std::io::Result<usize> {
    reseed_rc_files(root, false).map(|r| r.written)
}

/// What one reseed did, per entry in the embedded set.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct RcSeedReport {
    /// Entries that were absent and are now installed.
    pub written: usize,
    /// Entries that existed, differed from their seed, and were replaced.
    /// Always 0 without `force`.
    pub replaced: usize,
    /// Entries already identical to their embedded seed. Nothing to do.
    pub unchanged: usize,
    /// Paths, relative to the rc root, that exist and differ from their
    /// embedded seed and were left alone. Always empty with `force`, where
    /// the same entries are counted in `replaced` instead.
    ///
    /// Named rather than counted on purpose: presence and agreement are
    /// different facts, and a count folds them together. A caller that only
    /// learns "73 left alone" cannot tell a pristine tree from 73 edits —
    /// which is exactly the question worth answering when an rc root is
    /// pointed somewhere other than its default.
    pub diverged: Vec<String>,
    /// Seed paths with a `<path>.keep` file beside them, left as
    /// they are (present, edited, or absent), even with `force`.
    pub kept: Vec<String>,
}

/// Write the embedded seed tree into `root` (the host directory mounted at
/// `/config/rc`).
///
/// Without `force` this is install-if-absent: an entry that exists is left
/// alone, so an edit survives and a script you removed stays removed. That is
/// the bootstrap the server runs on a fresh tree. It still *compares* every
/// entry it leaves alone, and names the ones that differ from their seed in
/// [`RcSeedReport::diverged`] — leaving a file alone silently and leaving it
/// alone loudly cost the same, and only one of them tells you your rc root
/// is not what you thought.
///
/// With `force` an entry whose content differs from its embedded seed is
/// replaced, and a removed one comes back. A composed seed is restored **as a
/// symlink** even if something replaced it with a regular file — the entry is
/// removed and recreated rather than written through, because writing through
/// a link would edit the shared body instead of restoring the link.
///
/// A seed path with a `<path>.keep` file beside it is left exactly
/// as it is, present, edited, or absent, with or without `force`, and named in
/// [`RcSeedReport::kept`]. That is how a local edit survives a routine forced
/// reseed, and how a removed stock script stays removed.
///
/// Per the crash-over-corruption stance this surfaces I/O errors rather than
/// swallowing them: a half-written seed tree is corruption.
pub fn reseed_rc_files(
    root: &std::path::Path,
    force: bool,
) -> std::io::Result<RcSeedReport> {
    let seeds = seed_files();
    let known: std::collections::HashSet<String> =
        seeds.iter().map(|(p, _)| p.clone()).collect();
    let mut report = RcSeedReport::default();
    // Resolve every slot before writing: a conflict must not leave a partial reseed.
    let slots = seeds.iter().map(|(path, _)| {
        let rel = rc_relpath(path).expect("embedded rc seed under rc root");
        installed_slot(root, path, rel)
    }).collect::<std::io::Result<Vec<_>>>()?;
    for ((path, content), (rel, kept)) in seeds.iter().zip(slots) {
        let rel = rel.as_str();
        let dest = root.join(rel);
        if kept {
            report.kept.push(rel.to_string());
            continue;
        }
        // `symlink_metadata`, not `exists()`: `exists()` follows the link, so
        // a composed link whose target is not written yet would read as absent
        // and be created twice.
        let present = std::fs::symlink_metadata(&dest).is_ok();
        if present {
            // Compare before consulting `force`: whether the entry agrees
            // with its seed is worth reporting either way, and only the
            // decision about what to DO with a disagreement depends on the
            // flag.
            if seed_entry_matches(&dest, path, content, &known) {
                report.unchanged += 1;
                continue;
            }
            if !force {
                report.diverged.push(rel.to_string());
                continue;
            }
            // Remove and recreate rather than write through: a composed seed
            // is a symlink, and writing through it would edit the shared body.
            std::fs::remove_file(&dest)?;
            report.replaced += 1;
        } else {
            report.written += 1;
        }
        if let Some(parent) = dest.parent() {
            std::fs::create_dir_all(parent)?;
        }
        match seed_link_target(path, content, &known) {
            // An init.d-style composed seed becomes a real symlink. The body
            // carries the target as a `/config/rc` path, which is meaningless on
            // disk, so it is rewritten relative to the link — that keeps the
            // tree valid wherever it is mounted or copied.
            Some(target) => {
                let canonical = canonical_link_target(path, &target);
                let Some(target_rel) = rc_relpath(&canonical) else {
                    continue;
                };
                std::os::unix::fs::symlink(relative_link(rel, target_rel), &dest)?;
            }
            None => std::fs::write(&dest, content)?,
        }
    }
    report.kept.sort();
    Ok(report)
}

/// Retain the installed script spelling even on a forced refresh. A marker
/// beside either spelling protects the slot, including an intentional absence.
fn installed_slot(root: &std::path::Path, path: &str, rel: &str) -> std::io::Result<(String, bool)> {
    let Some(alias) = crate::rc::script_alias(path) else {
        return Ok((rel.to_string(), is_kept(root, rel)));
    };
    let alt = rc_relpath(&alias).expect("alias in the same rc directory");
    let present = |name: &str| match std::fs::symlink_metadata(root.join(name)) {
        Ok(_) => Ok(true),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e),
    };
    let kept = is_kept(root, rel) || is_kept(root, alt);
    match (present(rel)?, present(alt)?) {
        (true, true) => Err(std::io::Error::new(std::io::ErrorKind::AlreadyExists,
            format!("duplicate rc script aliases: {rel} and {alt}; remove one before reseeding"))),
        (false, true) => Ok((alt.to_string(), kept)),
        _ => Ok((rel.to_string(), kept)),
    }
}

/// True if `<rel>.keep` exists beside a seed path: the player owns that entry,
/// whether they edited it, replaced a link with a file, or removed it. Rc
/// discovery ignores the marker, since only `[S]XX-name.kai` names run.
fn is_kept(root: &std::path::Path, rel: &str) -> bool {
    std::fs::symlink_metadata(root.join(format!("{rel}.keep"))).is_ok()
}

/// True if the entry at `dest` already is what the embedded seed says it
/// should be — a link pointing at the right target, or a file with the right
/// bytes. Used by a forced reseed so an untouched tree reports no churn.
fn seed_entry_matches(
    dest: &std::path::Path,
    canonical: &str,
    content: &str,
    known: &std::collections::HashSet<String>,
) -> bool {
    match seed_link_target(canonical, content, known) {
        Some(target) => {
            let want = canonical_link_target(canonical, &target);
            let Some(target_rel) = rc_relpath(&want) else {
                return false;
            };
            let Some(link_rel) = rc_relpath(canonical) else {
                return false;
            };
            std::fs::read_link(dest)
                .map(|got| got.to_string_lossy() == relative_link(link_rel, target_rel))
                .unwrap_or(false)
        }
        None => std::fs::symlink_metadata(dest)
            .map(|m| !m.file_type().is_symlink())
            .unwrap_or(false)
            && std::fs::read_to_string(dest).map(|got| got == *content).unwrap_or(false),
    }
}

/// Normalize an absolute path string: collapse `//`, drop `.`, resolve `..`
/// (popping the prior segment). Returns a clean absolute path (`/a/b/c`).
pub(crate) fn normalize_abs(path: &str) -> String {
    let mut out: Vec<&str> = Vec::new();
    for seg in path.split('/') {
        match seg {
            "" | "." => {}
            ".." => {
                out.pop();
            }
            s => out.push(s),
        }
    }
    format!("/{}", out.join("/"))
}

/// If `body` is a **seed symlink** — its sole content a path resolving to
/// another seeded path in `known` — return the raw target string; otherwise
/// `None` (seed it as a literal file).
///
/// This is the in-repo init.d composition format: a checked-in seed file whose
/// content is just the target path seeds as a symlink instead of a literal
/// file. `include_dir!` can't carry real symlinks (it follows them and embeds
/// the target's bytes), so the link relationship rides in the file *content*
/// and is reconstructed here. Detection is deliberately confined to the
/// authored, closed seed set and guarded by "the target must be a real seeded
/// path", so a one-line script can't be mistaken for a link.
pub(crate) fn seed_link_target(
    link_path: &str,
    body: &str,
    known: &std::collections::HashSet<String>,
) -> Option<String> {
    let t = body.trim();
    // A link body is a single path token, not a script: one line, path-shaped.
    if t.is_empty() || t.contains('\n') || !t.contains('/') {
        return None;
    }
    let resolved = if t.starts_with('/') {
        normalize_abs(t)
    } else {
        let parent = link_path.rsplit_once('/').map_or("", |(p, _)| p);
        normalize_abs(&format!("{parent}/{t}"))
    };
    (resolved != link_path && known.contains(&resolved)).then(|| t.to_string())
}

/// Resolve a seed link body — or a live on-disk symlink's raw readlink
/// target — to its canonical `/config/rc` path. Absolute resolves as-is;
/// relative (what a real host symlink carries, `relative_link` below)
/// resolves against the link's own directory. `pub(crate)` so `kj rc`'s
/// seed-staleness comparison (`kj/rc.rs`) can canonicalize a live target to
/// the same coordinate the seed body is already in.
pub(crate) fn canonical_link_target(link_path: &str, target: &str) -> String {
    if target.starts_with('/') {
        normalize_abs(target)
    } else {
        let parent = link_path.rsplit_once('/').map_or("", |(p, _)| p);
        normalize_abs(&format!("{parent}/{target}"))
    }
}

/// A `../`-prefixed path from `link_rel`'s directory to `target_rel`, both
/// relative to the rc root. Relative targets are what let the deployed tree be
/// moved, copied, or checked into git somewhere else and still resolve.
fn relative_link(link_rel: &str, target_rel: &str) -> String {
    let depth = link_rel.matches('/').count();
    let mut out = String::new();
    for _ in 0..depth {
        out.push_str("../");
    }
    out.push_str(target_rel);
    out
}

/// A shipped path and the unified diff (installed old, shipped new) or note
/// that describes it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RcDiffFile {
    pub path: String,
    pub diff: String,
}

/// A path whose kind differs between the shipped and installed trees: a link
/// against a file, a different link target, a directory, or a symlinked
/// parent. Described, never diffed through.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RcTypeChange {
    pub path: String,
    pub shipped: String,
    pub installed: String,
    /// A `<path>.keep` file sits beside it.
    pub kept: bool,
}

/// How an installed rc tree differs from the embedded defaults, from
/// [`diff_rc_tree`]. Nothing here was written; every installed path was read
/// with `symlink_metadata` first and no symlink was followed.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct RcDiffReport {
    /// False when the rc root itself is absent; every shipped path is then missing.
    pub root_exists: bool,
    /// Shipped, absent from the install, no `.keep`. File content is an all-`+` hunk.
    pub missing: Vec<RcDiffFile>,
    /// Shipped and absent, with a `<path>.keep` beside it: absent on purpose.
    pub absent_kept: Vec<String>,
    /// Regular files whose content differs.
    pub differs: Vec<RcDiffFile>,
    /// Like `differs`, with a `<path>.keep` beside the file.
    pub kept_differs: Vec<RcDiffFile>,
    /// Kind or link-target differences.
    pub type_changes: Vec<RcTypeChange>,
    /// Installed paths that are not shipped. A symlink whose
    /// target runs out of the rc root says so.
    pub local_only: Vec<String>,
    /// Character authority files (`<dir>/authority.toml`), by path and status
    /// only: never diffed, read, or followed.
    pub protected: Vec<String>,
    /// Shipped paths identical to their install.
    pub unchanged: usize,
}

/// Compare the installed rc tree at `root` with the embedded seeds and write
/// nothing: no directory is created, and no symlink is followed (a symlinked
/// parent directory is reported, not entered). A missing `root` reports every
/// shipped path missing. Link escapes are judged lexically from the link's own
/// directory; a chain of links is not resolved.
pub fn diff_rc_tree(root: &std::path::Path) -> std::io::Result<RcDiffReport> {
    use std::collections::BTreeSet;
    use std::io::{Error, ErrorKind};

    let mut report = RcDiffReport::default();
    match std::fs::metadata(root) {
        Ok(m) if m.is_dir() => report.root_exists = true,
        Ok(_) => {
            return Err(Error::new(ErrorKind::InvalidInput, format!("{} is not a directory", root.display())));
        }
        Err(e) if e.kind() == ErrorKind::NotFound => {}
        Err(e) => return Err(e),
    }

    let seeds = seed_files();
    let known: std::collections::HashSet<String> = seeds.iter().map(|(p, _)| p.clone()).collect();
    let mut claimed: BTreeSet<String> = BTreeSet::new();
    // Installed is the before side, shipped the after side. The paths carry
    // the side so a viewer's `a/` and `b/` prefixes read `a/installed/<rel>`.
    let unified = |rel: &str, shipped: &str, old: Option<&str>, new: &str| -> std::io::Result<String> {
        let (old_path, new_path) = (format!("installed/{rel}"), format!("shipped/{shipped}"));
        let spec = match old {
            Some(before) => kaijutsu_diff::FileSpec {
                old_path: &old_path,
                new_path: &new_path,
                change: kaijutsu_diff::FileChange::Modified,
                before,
                after: new,
            },
            None => kaijutsu_diff::FileSpec::added(&new_path, new),
        };
        match kaijutsu_diff::diff(&[spec], &kaijutsu_diff::DiffOptions::default()) {
            Ok(model) => Ok(kaijutsu_diff::format(&model)),
            Err(kaijutsu_diff::DiffError::LineEndingsOnly { .. }) => {
                Ok("the files differ only in line endings; no diff shown\n".to_string())
            }
            Err(e) => Err(Error::new(ErrorKind::InvalidData, format!("{rel}: {e}"))),
        }
    };

    for (path, content) in &seeds {
        let Some(rel) = rc_relpath(path) else { continue };
        claimed.insert(rel.to_string());
        if is_authority_path(rel) {
            report.protected.push(authority_status(root, rel)?);
            continue;
        }
        let want_link = seed_link_target(path, content, &known).and_then(|t| {
            let target_rel = rc_relpath(&canonical_link_target(path, &t))?.to_string();
            Some(relative_link(rel, &target_rel))
        });
        let shipped_desc = match &want_link {
            Some(t) => format!("symlink -> {t}"),
            None => "regular file".to_string(),
        };

        // A symlink or file standing where a parent directory belongs blocks the path.
        let mut blocked: Option<(String, String)> = None;
        let mut absent_parent = false;
        let mut prefix = String::new();
        for part in rel.split('/').take(rel.matches('/').count()) {
            if !prefix.is_empty() {
                prefix.push('/');
            }
            prefix.push_str(part);
            match std::fs::symlink_metadata(root.join(&prefix)) {
                Ok(m) if m.is_dir() => {}
                Ok(m) if m.file_type().is_symlink() => {
                    let t = std::fs::read_link(root.join(&prefix))?.to_string_lossy().into_owned();
                    blocked = Some((prefix.clone(), format!("parent {prefix}/ is a symlink -> {t}; not followed")));
                    break;
                }
                Ok(_) => {
                    blocked = Some((prefix.clone(), format!("parent {prefix} is not a directory")));
                    break;
                }
                Err(e) if e.kind() == ErrorKind::NotFound => {
                    absent_parent = true;
                    break;
                }
                Err(e) => return Err(e),
            }
        }
        if let Some((_, installed)) = blocked {
            report.type_changes.push(RcTypeChange { path: rel.to_string(), shipped: shipped_desc, installed, kept: false });
            continue;
        }

        let shipped = rel;
        let (installed, kept) = installed_slot(root, path, shipped)?;
        let rel = installed.as_str();
        if let Some(alias) = crate::rc::script_alias(path) {
            claimed.insert(rc_relpath(&alias).unwrap().to_string());
        }
        let meta = if absent_parent {
            None
        } else {
            match std::fs::symlink_metadata(root.join(rel)) {
                Ok(m) => Some(m),
                Err(e) if e.kind() == ErrorKind::NotFound => None,
                Err(e) => return Err(e),
            }
        };
        let Some(meta) = meta else {
            if kept {
                report.absent_kept.push(rel.to_string());
            } else {
                let diff = match &want_link {
                    Some(t) => format!("symlink -> {t}\n"),
                    None => unified(rel, shipped, None, content)?,
                };
                report.missing.push(RcDiffFile { path: rel.to_string(), diff });
            }
            continue;
        };

        let dest = root.join(rel);
        let installed_desc = if meta.file_type().is_symlink() {
            let t = std::fs::read_link(&dest)?.to_string_lossy().into_owned();
            let esc = if link_escapes(rel, &t) { " (target escapes the rc root; not read)" } else { "" };
            Some(format!("symlink -> {t}{esc}"))
        } else if meta.is_dir() {
            Some("directory".to_string())
        } else if !meta.is_file() {
            Some("special file".to_string())
        } else {
            None
        };
        match (&want_link, installed_desc) {
            (Some(want), Some(got)) if got == format!("symlink -> {want}") => report.unchanged += 1,
            (_, Some(got)) => {
                report.type_changes.push(RcTypeChange { path: rel.to_string(), shipped: shipped_desc, installed: got, kept });
            }
            (Some(_), None) => {
                report.type_changes.push(RcTypeChange {
                    path: rel.to_string(),
                    shipped: shipped_desc,
                    installed: "regular file".to_string(),
                    kept,
                });
            }
            (None, None) => {
                let bytes = std::fs::read(&dest)?;
                match String::from_utf8(bytes) {
                    Ok(got) if got == *content => report.unchanged += 1,
                    Ok(got) => {
                        let file = RcDiffFile { path: rel.to_string(), diff: unified(rel, shipped, Some(&got), content)? };
                        if kept { report.kept_differs.push(file) } else { report.differs.push(file) }
                    }
                    Err(_) => {
                        let file = RcDiffFile {
                            path: rel.to_string(),
                            diff: "installed file is not valid UTF-8; no diff shown\n".to_string(),
                        };
                        if kept { report.kept_differs.push(file) } else { report.differs.push(file) }
                    }
                }
            }
        }
    }

    // Local-only: walk the install without following symlinks.
    fn walk(
        root: &std::path::Path,
        rel: &str,
        claimed: &std::collections::BTreeSet<String>,
        out: &mut Vec<String>,
        protected: &mut Vec<String>,
    ) -> std::io::Result<()> {
        let mut names: Vec<String> = std::fs::read_dir(root.join(rel))?
            .map(|e| e.map(|e| e.file_name().to_string_lossy().into_owned()))
            .collect::<std::io::Result<_>>()?;
        names.sort();
        for name in names {
            let child = if rel.is_empty() { name } else { format!("{rel}/{name}") };
            let meta = std::fs::symlink_metadata(root.join(&child))?;
            if is_authority_path(&child) {
                if !claimed.contains(&child) {
                    protected.push(authority_status(root, &child)?);
                }
            } else if meta.is_dir() {
                walk(root, &child, claimed, out, protected)?;
            } else if claimed.contains(&child) || child.strip_suffix(".keep").is_some_and(|base| claimed.contains(base))
            {
                continue;
            } else if meta.file_type().is_symlink() {
                let t = std::fs::read_link(root.join(&child))?.to_string_lossy().into_owned();
                let esc = if link_escapes(&child, &t) { " (target escapes the rc root)" } else { "" };
                out.push(format!("{child} -> {t}{esc}"));
            } else {
                out.push(child);
            }
        }
        Ok(())
    }
    if report.root_exists {
        walk(root, "", &claimed, &mut report.local_only, &mut report.protected)?;
    }
    report.protected.sort();
    Ok(report)
}

/// An authority file's status from its metadata alone.
fn authority_status(root: &std::path::Path, rel: &str) -> std::io::Result<String> {
    let status = match std::fs::symlink_metadata(root.join(rel)) {
        Ok(m) if m.file_type().is_symlink() => "symlink; not followed",
        Ok(m) if m.is_file() => "present",
        Ok(_) => "not a regular file",
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => "absent",
        Err(e) => return Err(e),
    };
    Ok(format!("{rel} ({status})"))
}

/// True for a character's host-only file: `authority.toml` or
/// `config-writes.toml` at least one directory below the rc root (a character
/// name may contain `/`). A diff names it and never reads it.
pub fn is_authority_path(rel: &str) -> bool {
    let segments: Vec<&str> = rel.split('/').collect();
    match segments.split_last() {
        Some((last, dirs))
            if last.eq_ignore_ascii_case("authority.toml") || last.eq_ignore_ascii_case(crate::vfs::CONFIG_WRITES_FILE) =>
        {
            !dirs.is_empty() && dirs.iter().all(|d| !d.is_empty())
        }
        _ => false,
    }
}

/// True if the symlink at `link_rel` (relative to the rc root) with target
/// `target` points outside the root, judged lexically. An absolute target
/// counts as escaping.
fn link_escapes(link_rel: &str, target: &str) -> bool {
    if target.starts_with('/') {
        return true;
    }
    let mut depth = link_rel.matches('/').count() as i64;
    for seg in target.split('/') {
        match seg {
            "" | "." => {}
            ".." => depth -= 1,
            _ => depth += 1,
        }
        if depth < 0 {
            return true;
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read(root: &std::path::Path, rel: &str) -> Option<String> {
        std::fs::read_to_string(root.join(rel)).ok()
    }

    #[test]
    fn rc_compat_reseed_recognizes_numeric_links_and_absent_keep() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        ensure_rc_seed_files(root).unwrap();
        let old = "gemini/create/S16-handoff.kai";
        let new = "gemini/create/16-handoff.kai";
        std::fs::rename(root.join(old), root.join(new)).unwrap();
        assert_eq!(reseed_rc_files(root, false).unwrap().written, 0);
        assert_eq!(diff_rc_tree(root).unwrap().unchanged, seed_files().len());
        std::fs::remove_file(root.join(new)).unwrap();
        std::fs::write(root.join(new), "echo local").unwrap();
        assert_eq!(reseed_rc_files(root, true).unwrap().replaced, 1);
        assert_eq!(std::fs::read_link(root.join(new)).unwrap(), std::path::Path::new("../../lib/create/S16-handoff.kai"));
        assert!(!root.join(old).exists());
        std::fs::remove_file(root.join(new)).unwrap();
        std::fs::write(root.join(format!("{new}.keep")), "").unwrap();
        assert_eq!(reseed_rc_files(root, true).unwrap().written, 0);
        let diff = diff_rc_tree(root).unwrap();
        assert_eq!(diff.absent_kept, [old]);
        assert!(diff.local_only.is_empty());
    }

    #[test]
    fn rc_compat_reseed_preserves_live_spelling_and_overrides() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let old = "gemini/create/S00-stance.kai";
        let new = "gemini/create/00-stance.kai";
        std::fs::create_dir_all(root.join("gemini/create")).unwrap();
        std::fs::write(root.join(new), "echo local").unwrap();
        let report = reseed_rc_files(root, false).unwrap();
        assert!(!root.join(old).exists());
        assert!(report.diverged.iter().any(|p| p == new));
        assert_eq!(read(root, new).as_deref(), Some("echo local"));
        let diff = diff_rc_tree(root).unwrap();
        assert!(diff.missing.is_empty() && diff.local_only.is_empty());
        assert!(diff.differs.iter().any(|f| f.path == new));
        std::fs::write(root.join(format!("{old}.keep")), "").unwrap();
        reseed_rc_files(root, true).unwrap();
        assert_eq!(read(root, new).as_deref(), Some("echo local"));
        std::fs::remove_file(root.join(format!("{old}.keep"))).unwrap();
        reseed_rc_files(root, true).unwrap();
        assert!(!root.join(old).exists());
        assert_eq!(read(root, new).as_deref(), seed_body(&format!("{RC_VFS_ROOT}/{old}")));
        std::fs::write(root.join(old), "echo duplicate").unwrap();
        let earlier = root.join("claude/rc.toml");
        std::fs::remove_file(&earlier).unwrap();
        assert!(reseed_rc_files(root, false).is_err());
        assert!(!earlier.exists(), "must preflight all slots before filling a gap");
        assert!(reseed_rc_files(root, true).is_err());
        assert_eq!(read(root, old).as_deref(), Some("echo duplicate"));
    }

    #[test]
    fn supervisor_reseed_adds_the_guide_but_preserves_an_installed_stance() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let stance = "supervisor/create/S00-stance.md";
        std::fs::create_dir_all(root.join("supervisor/create")).unwrap();
        std::fs::write(root.join(stance), "local instructions").unwrap();
        let report = reseed_rc_files(root, false).unwrap();
        assert!(report.diverged.iter().any(|p| p == stance));
        assert_eq!(read(root, stance).as_deref(), Some("local instructions"));
        let entry = root.join("supervisor/create/06-coordination.kai");
        assert_eq!(std::fs::read_link(&entry).unwrap(), std::path::Path::new("../../lib/create/06-markdown.kai"));
        assert!(entry.is_file());
        assert!(entry.with_extension("md").is_file());
        for name in ["06-coordination.kai", "S06-coordination.kai"] {
            assert!(seed_body(&format!("{RC_VFS_ROOT}/astra/create/{name}")).is_none());
        }
    }

    #[test]
    fn rc_compat_reseed_keeps_lib_and_data_paths_literal() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        for path in ["lib/create/16-handoff.kai", "gemini/create/00-stance.md"] {
            std::fs::create_dir_all(root.join(path).parent().unwrap()).unwrap();
            std::fs::write(root.join(path), "local").unwrap();
        }
        reseed_rc_files(root, true).unwrap();
        for path in ["lib/create/S16-handoff.kai", "gemini/create/S00-stance.md"] {
            assert!(root.join(path).is_file());
            assert_eq!(read(root, &path.replace("/S", "/")).as_deref(), Some("local"));
        }
    }

    /// An rc directory's `rc.toml` is a seed like its scripts, so a fresh
    /// tree and a reseed install `claude`'s client-session declaration.
    #[test]
    fn an_rc_directory_declaration_is_seeded() {
        let seeds = seed_files();
        assert!(seeds.iter().any(|(path, _)| path == "/config/rc/claude/rc.toml"), "claude/rc.toml is a seed");
        let tmp = tempfile::tempdir().unwrap();
        ensure_rc_seed_files(tmp.path()).unwrap();
        assert_eq!(read(tmp.path(), "claude/rc.toml").as_deref(), seed_body("/config/rc/claude/rc.toml"));
    }

    /// Every seed directory but the non-character ones ships a character,
    /// each with a `create/` bundle, and each non-character name still names
    /// a seed directory.
    #[test]
    fn each_character_directory_ships_a_character() {
        let shipped = shipped_characters();
        for name in ["astra", "supervisor", "actor", "coder", "reviewer", "steward", "banto", "judge", "toolie"] {
            assert!(shipped.contains(&name), "{name} ships: {shipped:?}");
        }
        assert!(!shipped.contains(&"sol"), "sol is retired: {shipped:?}");
        for name in NON_CHARACTER_RC_DIRS {
            assert!(RC_SEED_DIR.get_dir(name).is_some(), "{name}/ is a seed directory");
            assert!(!shipped.contains(name), "{name} is no character: {shipped:?}");
        }
        for name in &shipped {
            assert!(RC_SEED_DIR.get_dir(format!("{name}/create")).is_some(), "{name}/ has a create bundle");
        }
    }

    /// `coder/` ships as actor's coding specialization; `actor/` stays pure
    /// and both declare themselves supervise-spawnable.
    #[test]
    fn coder_ships_as_actors_coding_specialization() {
        let shipped = shipped_characters();
        assert!(shipped.contains(&"coder"), "coder ships: {shipped:?}");
        for dir in ["actor", "coder", "reviewer"] {
            let path = format!("/config/rc/{dir}/rc.toml");
            let body = seed_body(&path).unwrap_or_else(|| panic!("missing {path}"));
            assert!(body.contains("[supervise]") && body.contains("spawnable = true"), "{path}: {body}");
        }
        assert!(seed_body("/config/rc/actor/create/S30-build-cache.kai").is_none(),
            "actor ships no coding build-cache script");
        for path in [
            "/config/rc/actor/create/S45-shell-guard.kai",
            "/config/rc/actor/create/S46-commit-guard.kai",
            "/config/rc/coder/create/S30-build-cache.kai",
            "/config/rc/coder/create/S31-worktree.kai",
            "/config/rc/coder/create/S45-shell-guard.kai",
            "/config/rc/coder/create/S46-commit-guard.kai",
        ] {
            assert!(seed_body(path).is_some(), "missing {path}");
        }
        for (path, target) in [
            ("/config/rc/coder/create/S10-binding.kai", "/config/rc/actor/create/S10-binding.kai"),
            ("/config/rc/coder/done/S10-notify.kai", "/config/rc/actor/done/S10-notify.kai"),
            ("/config/rc/coder/create/S30-build-cache.kai", "/config/rc/lib/create/S30-build-cache.kai"),
            ("/config/rc/coder/create/S18-arrival.kai", "/config/rc/lib/create/S18-arrival.kai"),
        ] {
            assert_eq!(seed_body(path).unwrap().trim(), target, "{path}");
        }
        let worktree = seed_body("/config/rc/coder/create/S31-worktree.kai").expect("S31-worktree.kai");
        assert!(
            worktree.contains("KJ_WORKTREE_ROOT=$HOME/src/wt") && worktree.contains("kj context set . --env"),
            "S31-worktree.kai sets the default worktree root through context env: {worktree}"
        );
        assert_ne!(
            seed_body("/config/rc/coder/create/S00-stance.md"),
            seed_body("/config/rc/actor/create/S00-stance.md"),
            "coder owns its coding stance"
        );
        let coder_stance = seed_body("/config/rc/coder/create/S00-stance.md").unwrap();
        let stance_words = coder_stance.split_whitespace().count();
        assert!((80..=160).contains(&stance_words), "coder stance is {stance_words} words");
        for path in [
            "/config/rc/actor/create/S00-stance.md",
            "/config/rc/actor/create/S05-env.md",
        ] {
            let flat = seed_body(path).unwrap().to_ascii_lowercase();
            for coding in ["cargo", "worktree", "git commit", "build cache"] {
                assert!(!flat.contains(coding), "{path} stays general-purpose, found {coding:?}");
            }
        }
    }

    #[test]
    fn steward_ships_on_demand_with_optional_catalog_in_authority() {
        assert!(shipped_characters().contains(&"steward"));
        let binding = seed_body("/config/rc/steward/create/S10-binding.kai").unwrap();
        assert!(!binding.contains("kj binding allow"), "steward grants live in authority.toml: {binding}");
        let auth = crate::authority_seed::authority_template("steward").unwrap();
        for grant in ["facade:shell", "builtin.tool_search", "builtin.turn"] {
            assert!(auth.contains(&format!("\"{grant}\"")), "steward.toml grants {grant}: {auth}");
        }
        let parsed = crate::authority::parse(auth).expect("valid steward.toml");
        let native = parsed.native.expect("steward native table");
        assert!(!native.grants.allows(&crate::mcp::Capability::Catalog), "catalog must be optional, not default grant: {auth}");
        assert!(native.optional.contains(&crate::mcp::Capability::Catalog), "steward.toml offers optional catalog: {auth}");
        for script in ["S11-person-input", "S16-handoff", "S18-arrival", "S20-cache", "S25-datetime",
            "S35-orient", "S36-house-rules", "S45-shell-guard", "S46-commit-guard", "S50-council-seats"] {
            let link = seed_body(&format!("/config/rc/steward/create/{script}.kai")).unwrap();
            assert_eq!(link.trim(), format!("/config/rc/lib/create/{script}.kai"));
        }
        for (path, _) in seed_files().into_iter().filter(|(p, _)| p.starts_with("/config/rc/steward/")) {
            assert!(!path.contains("/tick/") && !path.contains("/S30-") && !path.contains("/S31-"), "{path}");
        }
        assert!(seed_body("/config/rc/steward/authority.toml").is_none());
    }

    #[test]
    fn scout_ships_as_a_read_only_recon_scout() {
        let shipped = shipped_characters();
        assert!(shipped.contains(&"scout"), "scout ships: {shipped:?}");
        assert!(
            seed_body("/config/rc/scout/rc.toml").unwrap().contains("[supervise]\nspawnable = true"),
            "scout declares itself spawnable"
        );
        let binding = seed_body("/config/rc/scout/create/S10-binding.kai").unwrap();
        assert!(!binding.contains("kj binding allow"), "scout grants live in authority.toml: {binding}");
        let auth = crate::authority_seed::authority_template("scout").unwrap();
        let parsed = crate::authority::parse(auth).expect("valid scout.toml");
        let native = parsed.native.expect("scout native table");
        for denied in [
            crate::mcp::Capability::Exec,
            crate::mcp::Capability::House,
            crate::mcp::Capability::ConfigWrite,
            crate::mcp::Capability::Operator,
        ] {
            assert!(!native.ceiling.allows(&denied), "scout.toml must not allow {denied:?}: {auth}");
        }
        assert!(auth.contains("\"facade:shell_readonly\""), "scout uses readonly shell: {auth}");
        assert!(auth.contains("\"builtin.file:read\""), "scout reads files: {auth}");
        assert!(auth.contains("\"builtin.resources\""), "scout reads resources: {auth}");
        let stance = seed_body("/config/rc/scout/create/S00-stance.md").unwrap();
        let words = stance.split_whitespace().count();
        assert!((80..=160).contains(&words), "scout stance is {words} words");
        assert!(seed_body("/config/rc/scout/authority.toml").is_none());
    }

    /// `reviewer/` ships as the read-only review specialization: its own
    /// stance and environment, a binding with no edit/write/editor, the shared
    /// build cache and lifecycle scripts, and no worktree creation.
    #[test]
    fn reviewer_ships_as_a_read_only_reviewer() {
        let shipped = shipped_characters();
        assert!(shipped.contains(&"reviewer"), "reviewer ships: {shipped:?}");
        assert!(
            seed_body("/config/rc/reviewer/rc.toml").unwrap().contains("[supervise]\nspawnable = true"),
            "reviewer declares itself spawnable"
        );
        for path in [
            "/config/rc/reviewer/create/S30-build-cache.kai",
            "/config/rc/reviewer/create/S45-shell-guard.kai",
            "/config/rc/reviewer/create/S46-commit-guard.kai",
            "/config/rc/reviewer/create/S50-council-seats.kai",
            "/config/rc/reviewer/done/S10-notify.kai",
        ] {
            assert!(seed_body(path).is_some(), "missing {path}");
        }
        assert!(
            seed_body("/config/rc/reviewer/create/S31-worktree.kai").is_none(),
            "a reviewer inspects existing checkouts and worktrees without creating new ones"
        );
        for (path, target) in [
            ("/config/rc/reviewer/create/S18-arrival.kai", "/config/rc/lib/create/S18-arrival.kai"),
            ("/config/rc/reviewer/create/S30-build-cache.kai", "/config/rc/lib/create/S30-build-cache.kai"),
            ("/config/rc/reviewer/done/S10-notify.kai", "/config/rc/actor/done/S10-notify.kai"),
        ] {
            assert_eq!(seed_body(path).unwrap().trim(), target, "{path}");
        }
        let binding = seed_body("/config/rc/reviewer/create/S10-binding.kai").unwrap();
        assert!(!binding.contains("kj binding allow"), "reviewer grants live in authority.toml: {binding}");
        let auth = crate::authority_seed::authority_template("reviewer").unwrap();
        for granted in [
            "facade:shell",
            "builtin.file:read",
            "builtin.tasks",
            "builtin.tool_search",
            "builtin.turn",
            "fork",
            "drift",
            "drive",
            "exec",
        ] {
            assert!(
                auth.contains(&format!("\"{granted}\"")),
                "reviewer.toml grants {granted}: {auth}"
            );
        }
        for denied in [
            "builtin.file:edit",
            "builtin.file:write",
            "\"editor\"",
            "\"house\"",
            "\"operator\"",
            "\"transport\"",
            "\"system\"",
        ] {
            assert!(
                !auth.contains(denied),
                "reviewer.toml must not grant {denied}: {auth}"
            );
        }
        let loaded: String = binding
            .lines()
            .filter(|l| l.trim_start().starts_with("kj tool load"))
            .collect::<Vec<_>>()
            .join("\n");
        for tool in ["builtin.shell:shell", "builtin.tool_search:tool_search", "builtin.turn:done", "builtin.file:read"] {
            assert!(loaded.contains(tool), "reviewer loads {tool}: {loaded}");
        }
        assert!(
            !loaded.contains("builtin.file:edit") && !loaded.contains("builtin.file:write"),
            "reviewer loads no edit or write tool: {loaded}"
        );
        let stance = seed_body("/config/rc/reviewer/create/S00-stance.md").unwrap();
        let words = stance.split_whitespace().count();
        assert!((80..=160).contains(&words), "reviewer stance is {words} words");
        assert_ne!(stance, seed_body("/config/rc/coder/create/S00-stance.md").unwrap());
        assert_ne!(stance, seed_body("/config/rc/actor/create/S00-stance.md").unwrap());
        let env = seed_body("/config/rc/reviewer/create/S05-env.md").unwrap();
        assert!(env.contains("review-by-counterexample") && env.contains("no edit or write tool"), "{env}");
    }

    /// The collaborator rc directory is seeded and reseedable without becoming
    /// a shipped character: bootstrap lists characters from
    /// `shipped_characters`, so exclusion leaves provisioning to an explicit
    /// opt-in.
    #[test]
    fn collaborator_seed_is_available_without_automatic_roster() {
        let shipped = shipped_characters();
        assert!(!shipped.contains(&"collaborator"), "collaborator must stay out of the shipped roster: {shipped:?}");
        assert!(NON_CHARACTER_RC_DIRS.contains(&"collaborator"));
        let path = "/config/rc/collaborator/create/S10-binding.kai";
        let body = seed_body(path).expect("collaborator binding seed");
        assert!(!body.contains("kj binding allow"), "collaborator grants live in authority.toml: {body}");
        let auth = crate::authority_seed::authority_template("collaborator").unwrap();
        assert!(auth.contains("\"facade:edit_input\"") && auth.contains("\"facade:submit_input\""), "{auth}");
        assert!(seed_files().iter().any(|(p, _)| p == path));

        let dir = tempfile::tempdir().expect("tmpdir");
        let written = ensure_rc_seed_files(dir.path()).expect("fresh seed");
        assert_eq!(written, seed_files().len(), "fresh seed writes every embedded file");
        assert_eq!(
            read(dir.path(), "collaborator/create/S10-binding.kai"),
            Some(body.to_string())
        );
    }

    #[test]
    fn collaborator_seed_reseeds_but_stays_out_of_the_roster() {
        let dir = tempfile::tempdir().expect("tmpdir");
        ensure_rc_seed_files(dir.path()).expect("fresh seed");
        let rel = "collaborator/create/S10-binding.kai";
        let path = format!("/config/rc/{rel}");
        let body = seed_body(&path).expect("collaborator binding seed");

        std::fs::remove_file(dir.path().join(rel)).expect("remove seeded binding");
        let restored = reseed_rc_files(dir.path(), false).expect("reseed after removal");
        assert_eq!(read(dir.path(), rel), Some(body.to_string()));
        assert!(restored.written >= 1, "missing seed is installed: {restored:?}");

        std::fs::write(dir.path().join(rel), "set -e\nexit 0\n").expect("diverge locally");
        let plain = reseed_rc_files(dir.path(), false).expect("reseed plain");
        assert!(plain.diverged.iter().any(|p| p == rel), "{plain:?}");
        assert_eq!(read(dir.path(), rel), Some("set -e\nexit 0\n".to_string()));
        let forced = reseed_rc_files(dir.path(), true).expect("reseed force");
        assert_eq!(read(dir.path(), rel), Some(body.to_string()));
        assert!(forced.replaced >= 1, "{forced:?}");
        assert!(!shipped_characters().contains(&"collaborator"));
    }

    #[test]
    fn reseed_adds_instruction_scripts_without_overwriting_custom_data() {
        let dir = tempfile::tempdir().unwrap();
        let data = dir.path().join("actor/create/S00-stance.md");
        std::fs::create_dir_all(data.parent().unwrap()).unwrap();
        std::fs::write(&data, "custom instructions\n").unwrap();
        let report = reseed_rc_files(dir.path(), false).unwrap();
        assert!(report.diverged.contains(&"actor/create/S00-stance.md".to_string()));
        assert_eq!(std::fs::read_to_string(&data).unwrap(), "custom instructions\n");
        assert!(read(dir.path(), "actor/create/S00-stance.kai").unwrap().contains("kj block create"));
        assert!(dir.path().join("actor/create/S20-cache.kai").is_symlink());
        reseed_rc_files(dir.path(), true).unwrap();
        assert_eq!(std::fs::read_to_string(data).unwrap(), seed_body("/config/rc/actor/create/S00-stance.md").unwrap());
    }

    #[test]
    fn fresh_tree_gets_the_shared_and_actor_seeds() {
        let dir = tempfile::tempdir().expect("tmpdir");
        let n = ensure_rc_seed_files(dir.path()).expect("seed");
        assert_eq!(n, seed_files().len(), "every seed file should be written");

        for rel in [
            "actor/create/S20-cache.kai",
            "actor/fork/S30-cache.kai",
            "actor/drift/S40-cache.kai",
            "actor/create/S00-stance.kai",
            "banto/create/S20-cache.kai",
            // The init.d-style canonical bodies the per-type scripts link to.
            "lib/create/S20-cache.kai",
            "lib/create/S10-binding.kai",
        ] {
            assert!(read(dir.path(), rel).is_some(), "missing seed: {rel}");
        }
        // Cache recipe content lives once in lib/ (the canonical body)…
        assert!(read(dir.path(), "lib/create/S20-cache.kai")
            .unwrap()
            .contains("kj cache add --target=tools"));
        // …and the per-type copy is a symlink to it, so reading through
        // reaches the same body. `composed_seeds_become_real_symlinks` pins
        // the link-ness; this pins that the composition resolves.
        assert_eq!(
            read(dir.path(), "actor/create/S20-cache.kai"),
            read(dir.path(), "lib/create/S20-cache.kai"),
            "composed seed must read as its canonical body"
        );
    }

    /// Characters compose their own instructions. Astra owns her stance and
    /// shares the supervisor environment.
    #[test]
    fn rc_ships_no_shared_base_and_each_character_selects_a_stance() {
        let seeds = seed_files();
        let shared: Vec<&String> = seeds.iter().map(|(path, _)| path)
            .filter(|path| path.contains("S00-base")).collect();
        assert!(shared.is_empty(), "no shared base seed may ship: {shared:?}");

        // An mcp context's performer is an outside agent with its own system
        // prompt; nothing reads instruction text stored in that context.
        assert!(seed_body("/config/rc/mcp/create/S00-stance.md").is_none());
        assert!(seed_body("/config/rc/mcp/create/S00-stance.kai").is_none());

        for dir in shipped_characters() {
            let path = format!("/config/rc/{dir}/create/S00-stance.md");
            let stance = seed_body(&path).unwrap_or_else(|| panic!("missing {path}"));
            if dir == "astra" {
                assert!(stance.starts_with("You are Astra"), "astra owns her stance: {stance}");
            }
            assert!(
                !stance.trim().is_empty(),
                "{dir} owns a non-empty stance"
            );
        }
    }

    /// Every shipped character directory except `judge` (which runs a shadow
    /// with no model turn of its own) ships `create/S10-binding.kai` so
    /// contexts created for it have a loadout.
    #[test]
    fn every_shipped_character_directory_binds_a_loadout_except_judge() {
        for dir in ["astra", "banto", "companion", "actor", "coder", "reviewer", "musician", "supervisor", "storyteller", "toolie", "assistant", "council", "person", "mcp"] {
            let path = format!("/config/rc/{dir}/create/S10-binding.kai");
            assert!(
                seed_body(&path).is_some(),
                "{dir} is missing {path}"
            );
        }
        assert!(seed_body("/config/rc/judge/create/S10-binding.kai").is_none());
    }

    #[test]
    fn reseed_force_restores_a_diverged_file_and_a_clobbered_link() {
        let dir = tempfile::tempdir().expect("tmpdir");
        let root = dir.path();
        ensure_rc_seed_files(root).expect("seed");

        // Diverge a real script, and replace a composed link with a file.
        let script = root.join("lib/create/S20-cache.kai");
        std::fs::write(&script, "# diverged\n").expect("diverge");
        let link = root.join("actor/create/S20-cache.kai");
        std::fs::remove_file(&link).expect("remove link");
        std::fs::write(&link, "# not a link any more\n").expect("clobber");

        let report = reseed_rc_files(root, true).expect("reseed --force");
        assert!(report.replaced >= 2, "both divergences should be replaced");

        assert!(
            std::fs::read_to_string(&script)
                .unwrap()
                .contains("kj cache add --target=tools"),
            "a diverged script is restored from its embedded seed"
        );
        assert!(
            std::fs::symlink_metadata(&link)
                .unwrap()
                .file_type()
                .is_symlink(),
            "a link clobbered into a file is restored AS A LINK, not as a file \
             holding the target path"
        );
    }

    #[test]
    fn reseed_without_force_leaves_a_diverged_file_alone() {
        let dir = tempfile::tempdir().expect("tmpdir");
        let root = dir.path();
        ensure_rc_seed_files(root).expect("seed");

        let script = root.join("lib/create/S20-cache.kai");
        std::fs::write(&script, "# mine\n").expect("diverge");

        let report = reseed_rc_files(root, false).expect("reseed");
        assert_eq!(report.replaced, 0, "install-if-absent must replace nothing");
        assert_eq!(report.written, 0, "nothing is absent");
        assert_eq!(
            std::fs::read_to_string(&script).unwrap(),
            "# mine\n",
            "an edit survives a non-forced reseed"
        );
    }

    /// A non-forced reseed must NAME what it left alone, not just count it.
    ///
    /// Presence and agreement are different facts, and reporting only the
    /// count conflates them: seventy-three files matching their seed and
    /// seventy-three hand-edits print the same line. Naming the divergent
    /// ones is what makes an rc tree pointed at a checkout obvious instead
    /// of silent.
    ///
    /// Falsified by reporting presence without comparing (the shape this
    /// replaced): `diverged` comes back empty and `unchanged` counts the
    /// edited file. Reverted afterward.
    #[test]
    fn reseed_without_force_names_the_files_it_left_alone() {
        let dir = tempfile::tempdir().expect("tmpdir");
        let root = dir.path();
        ensure_rc_seed_files(root).expect("seed");

        std::fs::write(root.join("lib/create/S20-cache.kai"), "# mine\n").expect("diverge");

        let report = reseed_rc_files(root, false).expect("reseed");
        assert_eq!(
            report.diverged,
            vec!["lib/create/S20-cache.kai".to_string()],
            "the one edited script must be named, not folded into a count"
        );
        assert!(report.unchanged > 0, "the rest of the tree still matches its seed");
        assert_eq!(report.replaced, 0, "naming is not overwriting");

        // And with --force the same entry moves from `diverged` to `replaced`.
        let forced = reseed_rc_files(root, true).expect("forced reseed");
        assert!(forced.diverged.is_empty(), "force leaves nothing merely reported");
        assert_eq!(forced.replaced, 1, "the named file is the one overwritten");
    }

    /// An untouched tree reports no divergence at all — the quiet case has to
    /// stay quiet, or the warning is noise and gets ignored.
    #[test]
    fn reseed_on_an_untouched_tree_names_nothing() {
        let dir = tempfile::tempdir().expect("tmpdir");
        let root = dir.path();
        ensure_rc_seed_files(root).expect("seed");

        let report = reseed_rc_files(root, false).expect("reseed");
        assert!(report.diverged.is_empty(), "a pristine tree diverges nowhere: {report:?}");
        assert_eq!(report.written, 0, "nothing is absent");
        assert!(report.unchanged > 0, "every entry matched");
    }

    /// A `.keep` beside a seeded entry is how a local edit survives the
    /// routine `--force`: the entry is named as kept, never replaced.
    ///
    /// Falsified by ignoring the marker: force restores the seed body and
    /// counts it in `replaced`.
    #[test]
    fn reseed_force_leaves_a_kept_file_alone() {
        let dir = tempfile::tempdir().expect("tmpdir");
        let root = dir.path();
        ensure_rc_seed_files(root).expect("seed");

        let script = root.join("lib/create/S20-cache.kai");
        std::fs::write(&script, "# mine\n").expect("diverge");
        std::fs::write(root.join("lib/create/S20-cache.kai.keep"), "").expect("keep");
        // A composed link replaced by a local file is kept the same way.
        let link = root.join("actor/create/S20-cache.kai");
        std::fs::remove_file(&link).expect("remove link");
        std::fs::write(&link, "# local, not a link\n").expect("clobber");
        std::fs::write(root.join("actor/create/S20-cache.kai.keep"), "").expect("keep");

        for force in [false, true] {
            let report = reseed_rc_files(root, force).expect("reseed");
            assert_eq!(
                report.kept,
                vec![
                    "actor/create/S20-cache.kai".to_string(),
                    "lib/create/S20-cache.kai".to_string()
                ],
                "force={force}: {report:?}"
            );
            assert!(report.diverged.is_empty(), "force={force}: a kept file is not also diverged");
            assert_eq!(report.replaced, 0, "force={force}: nothing replaced");
        }
        assert_eq!(std::fs::read_to_string(&script).unwrap(), "# mine\n");
        assert!(!std::fs::symlink_metadata(&link).unwrap().file_type().is_symlink());
        assert_eq!(std::fs::read_to_string(&link).unwrap(), "# local, not a link\n");
    }

    /// Removing a seeded script and keeping the removal is how a stock
    /// script is turned off locally: reseed never writes it back.
    #[test]
    fn a_kept_removal_stays_removed() {
        let dir = tempfile::tempdir().expect("tmpdir");
        let root = dir.path();
        ensure_rc_seed_files(root).expect("seed");

        let script = root.join("storyteller/submit/S10-reminder.kai");
        std::fs::remove_file(&script).expect("remove");
        std::fs::write(root.join("storyteller/submit/S10-reminder.kai.keep"), "").expect("keep");

        for force in [false, true] {
            let report = reseed_rc_files(root, force).expect("reseed");
            assert_eq!(report.written, 0, "force={force}: the removed script is not written back");
            assert_eq!(report.kept, vec!["storyteller/submit/S10-reminder.kai".to_string()]);
        }
        assert!(std::fs::symlink_metadata(&script).is_err(), "still removed");
    }

    #[test]
    fn reseed_force_restores_a_removed_script() {
        let dir = tempfile::tempdir().expect("tmpdir");
        let root = dir.path();
        ensure_rc_seed_files(root).expect("seed");

        let script = root.join("lib/create/S20-cache.kai");
        std::fs::remove_file(&script).expect("remove");
        let report = reseed_rc_files(root, true).expect("reseed --force");
        assert!(report.written >= 1, "a removed script comes back");
        assert!(script.exists(), "restored");
    }

    #[test]
    fn composed_seeds_become_real_symlinks() {
        let dir = tempfile::tempdir().expect("tmpdir");
        ensure_rc_seed_files(dir.path()).expect("seed");
        let root = dir.path();

        // The per-type copy is a composed link, not a file whose body is a
        // path. Reading through it reaches the canonical body in lib/.
        let link = root.join("actor/create/S20-cache.kai");
        let md = std::fs::symlink_metadata(&link).expect("stat link");
        assert!(
            md.file_type().is_symlink(),
            "composed seed must be a real symlink, not a file holding a path"
        );
        let target = std::fs::read_link(&link).expect("readlink");
        assert!(
            target.is_relative(),
            "link target must be relative so the tree relocates: got {}",
            target.display()
        );
        assert!(
            std::fs::read_to_string(&link)
                .expect("read through link")
                .contains("kj cache add --target=tools"),
            "link must resolve to the canonical body"
        );

        // The canonical body itself stays a regular file.
        assert!(
            !std::fs::symlink_metadata(root.join("lib/create/S20-cache.kai"))
                .expect("stat canonical")
                .file_type()
                .is_symlink(),
            "the canonical body is the link's target, never a link itself"
        );

        // Nothing is left un-materialized: no seeded regular file may hold a
        // body that `seed_link_target` would have called a link. This is the
        // assertion that fires when a new composed seed is added and the
        // seeder does not learn about it.
        let known: std::collections::HashSet<String> =
            seed_files().into_iter().map(|(p, _)| p).collect();
        for (canonical, _) in seed_files() {
            let rel = rc_relpath(&canonical).expect("rc path");
            let dest = root.join(rel);
            if std::fs::symlink_metadata(&dest)
                .expect("stat seed")
                .file_type()
                .is_symlink()
            {
                continue;
            }
            let body = std::fs::read_to_string(&dest).expect("read seed");
            assert!(
                seed_link_target(&canonical, &body, &known)
                    .is_none(),
                "{canonical} seeded as a literal file but its body names another \
                 seed \u{2014} it should have been materialized as a symlink"
            );
        }
    }

    #[test]
    fn ensure_is_idempotent_user_edits_persist() {
        let dir = tempfile::tempdir().expect("tmpdir");
        ensure_rc_seed_files(dir.path()).expect("seed 1");

        // Edit a seed file, then re-run ensure: the edit must survive
        // (file exists → skipped). The server only calls ensure on a fresh
        // tree, but the within-call "skip existing" contract is what keeps a
        // partial (migrated) tree from being clobbered.
        // Edit a real file, not a composed link: writing through a link
        // would land in lib/ and this assertion would then be reading back
        // its own clobber. `edit_through_a_composed_link_reaches_the_shared_body`
        // covers that path deliberately.
        let target = dir.path().join("lib/create/S20-cache.kai");
        std::fs::write(&target, "# user-edited body").expect("edit");
        let n = ensure_rc_seed_files(dir.path()).expect("seed 2");
        assert_eq!(n, 0, "second ensure should write nothing");
        assert_eq!(
            std::fs::read_to_string(&target).unwrap(),
            "# user-edited body",
            "edit was clobbered by re-seed"
        );
    }

    #[test]
    fn edit_through_a_composed_link_reaches_the_shared_body() {
        // On disk a composed seed is an ordinary symlink, so writing through
        // it changes the body every linking rc directory runs. The document
        // backend refused this through an rc verb; the filesystem does not,
        // and that is the accepted trade for plain files. Pinned so the change
        // in meaning is a decision on the record rather than a surprise.
        let dir = tempfile::tempdir().expect("tmpdir");
        ensure_rc_seed_files(dir.path()).expect("seed");
        let root = dir.path();

        std::fs::write(root.join("banto/create/S20-cache.kai"), "# edited\n")
            .expect("write through link");

        assert_eq!(
            std::fs::read_to_string(root.join("lib/create/S20-cache.kai")).unwrap(),
            "# edited\n",
            "the shared body is what a write through the link reaches"
        );
        assert_eq!(
            std::fs::read_to_string(root.join("actor/create/S20-cache.kai")).unwrap(),
            "# edited\n",
            "and every other linking type sees it"
        );
        assert!(
            std::fs::symlink_metadata(root.join("banto/create/S20-cache.kai"))
                .unwrap()
                .file_type()
                .is_symlink(),
            "writing through a link must not replace the link with a file"
        );
    }

    #[test]
    fn seed_files_derived_from_embedded_tree() {
        let paths: Vec<String> = seed_files().into_iter().map(|(p, _)| p).collect();
        // Spot-check the roles the embedded tree ships.
        for expected in [
            "/config/rc/actor/create/S20-cache.kai",
            "/config/rc/actor/create/S00-stance.kai",
            "/config/rc/musician/tick/S10-drive.kai",
            "/config/rc/musician/create/S00-stance.md",
        ] {
            assert!(paths.contains(&expected.to_string()), "missing seed: {expected}");
        }
        // Only .kai/.md/.json and rc.toml are seeds: no stray extension, and
        // never an authority.toml, leaks in.
        assert!(
            paths.iter().all(|p| p.ends_with(".kai") || p.ends_with(".md") || p.ends_with(".json") || p.ends_with("/rc.toml")),
            "non-script file embedded as a seed: {paths:?}"
        );
    }

    /// The cold-cache attach tooltip ships under `lib/attach/` and stays
    /// opt-in: no shipped character links it into its `attach/` verb.
    #[test]
    fn cold_cache_attach_tooltip_is_an_opt_in_lib_seed() {
        let path = "/config/rc/lib/attach/S20-cold-cache.kai";
        let seeds = seed_files();
        assert!(seeds.iter().any(|(p, _)| p == path), "missing seed: {path}");
        let body = seed_body(path).expect("cold-cache tooltip seed resolves");
        assert!(body.contains("kj block create --role system --kind notification --ephemeral"), "{body}");
        assert!(body.ends_with("exit 0\n"), "the script ends with a literal exit 0: {body}");
        let linked: Vec<&str> = seeds.iter()
            .map(|(p, _)| p.as_str())
            .filter(|p| p.ends_with("/attach/S20-cold-cache.kai") && *p != path)
            .collect();
        assert!(linked.is_empty(), "the tooltip stays opt-in, not linked into shipped characters: {linked:?}");
    }

    #[test]
    fn seed_body_resolves_embedded_default() {
        // The canonical cache body lives in lib/ …
        let body = seed_body("/config/rc/lib/create/S20-cache.kai")
            .expect("lib cache seed must exist");
        assert!(body.contains("kj cache add --target=tools"));
        // …and a per-type path's seed body is just the link target (a seed
        // symlink — reconstructed into an actual link by `reseed_rc_files`).
        assert_eq!(
            seed_body("/config/rc/actor/create/S20-cache.kai").unwrap().trim(),
            "/config/rc/lib/create/S20-cache.kai"
        );
        // …and a path with no embedded seed is None, which is what marks it
        // `no seed` in `kj rc list` rather than `differs`.
        assert!(
            seed_body("/config/rc/none/create/S00-noop.kai").is_none(),
            "unseeded path must not resolve a body"
        );
    }

    /// The musician ships a `tick` (beat) verb script and a stance — the beat
    /// hook and persona that make a created musician self-compose.
    #[test]
    fn musician_seeds_include_beat_tick_verb() {
        assert!(
            seed_body("/config/rc/musician/tick/S10-drive.kai").is_some(),
            "musician must seed a tick/beat script"
        );
        assert!(
            seed_body("/config/rc/musician/create/S00-stance.md").is_some(),
            "musician must seed a stance"
        );
        // The tick verb is wired into the rc path grammar.
        let parts = crate::rc::parse_rc_path("/config/rc/musician/tick/S10-drive.kai")
            .expect("tick rc path must parse");
        assert_eq!(parts.rc_dir, "musician");
        assert_eq!(parts.verb, "tick");
    }

    /// The shell tools' descriptions carry the one statement of kaish, so no
    /// seat seeds a second one, and reseed removes the copies earlier seeds
    /// installed.
    #[test]
    fn no_seat_seeds_a_kaish_primer() {
        for ty in ["sol", "default", "mcp", "director", "banto", "toolie", "musician", "lib"] {
            let rel = format!("{ty}/create/S05-kaish.kai");
            assert!(seed_body(&format!("/config/rc/{rel}")).is_none(), "{rel} is still seeded");
        }
    }

    /// The musician ALSO seeds a fork-side hydration script — the create script
    /// doesn't run on fork, so a forked player needs its own window re-established
    /// (else it drives at tempo with full history). It branches on KJ_FORK_INFO:
    /// window a thin fork, and set none on a full clone, whose window the kernel
    /// carries over or defaults.
    #[test]
    fn musician_fork_seeds_include_hydration_window() {
        let body = seed_body("/config/rc/musician/fork/S40-hydrate.kai")
            .expect("musician must seed a fork-side hydration script");
        assert!(
            body.contains("kj context hydrate"),
            "the fork hydrate seed must set a window via `kj context hydrate`"
        );
        assert!(
            body.contains("KJ_FORK_INFO") && body.contains("full"),
            "the fork hydrate seed must branch on fork kind (no window of its own on a full clone)"
        );
    }

    /// Every seed body that is a bare path token must resolve to another
    /// seeded path. The init.d composition format carries a symlink as a file
    /// whose whole content is its target (`include_dir!` cannot embed real
    /// links), and `seed_link_target` reconstructs the link only when that
    /// target is itself in the seed set. A target that is missing — renamed,
    /// moved, or typo'd — does not fail: the body is written as a literal
    /// file whose entire content is a path string, which then runs as an rc
    /// script. This is the check that turns that silent degradation into a
    /// failing test at the moment the rename lands.
    #[test]
    fn every_bare_path_seed_body_resolves_to_a_seeded_target() {
        let seeds = seed_files();
        let known: std::collections::HashSet<String> =
            seeds.iter().map(|(p, _)| p.clone()).collect();

        let mut broken = Vec::new();
        for (path, body) in &seeds {
            let t = body.trim();
            // A link body is one bare path token. Anything carrying whitespace
            // is a script line (`. /config/rc/lib/x.kai`), not a link, and is
            // correctly seeded as content.
            let bare_path_token =
                !t.is_empty() && t.contains('/') && !t.contains(char::is_whitespace);
            if !bare_path_token {
                continue;
            }
            if seed_link_target(path, body, &known).is_none() {
                broken.push(format!("{path} → {t}"));
            }
        }

        assert!(
            broken.is_empty(),
            "these seeds look like symlinks but their targets are not seeded paths, \
             so each would silently become a file containing a path string: {broken:#?}"
        );
    }

    /// A seat ships `S45-shell-guard.kai`, the pre_call hook that denies a
    /// `shell_write` command handing text to a second shell, exactly when its
    /// `create/S10-binding.kai` grants exec-capable authority: `"*"`,
    /// `"exec"`, or `"facade:shell_write"`. A binding that grants exec but
    /// skips it is a seat where `sh -c` runs past the gate unseen; a seat
    /// holding only the read-only `shell` cannot start a program, so the
    /// guard has nothing to guard there.
    #[test]
    fn exactly_the_exec_granting_seats_ship_the_shell_guard() {
        let seeds = seed_files();
        let by_path: std::collections::HashMap<&str, &str> =
            seeds.iter().map(|(p, b)| (p.as_str(), *b)).collect();
        let known: std::collections::HashSet<String> =
            seeds.iter().map(|(p, _)| p.clone()).collect();

        // Every type directory named in the seed set, one level below
        // RC_ROOT, excluding `lib` (a shared script library, not a seat).
        let mut types: Vec<&str> = seeds
            .iter()
            .filter_map(|(p, _)| rc_relpath(p))
            .filter_map(|rel| rel.split('/').next())
            .filter(|t| *t != "lib")
            .collect();
        types.sort_unstable();
        types.dedup();

        const EXEC_GRANTS: [&str; 3] = ["\"*\"", "\"exec\"", "\"facade:shell\""];

        let mut missing = Vec::new();
        let mut unneeded = Vec::new();
        for ty in types {
            let binding_path = format!("{RC_VFS_ROOT}/{ty}/create/S10-binding.kai");
            let Some(&body) = by_path.get(binding_path.as_str()) else {
                continue; // no binding at all: no grant, nothing to score
            };
            let resolved = crate::authority_seed::authority_template(ty).unwrap_or_else(|| {
                match seed_link_target(&binding_path, body, &known) {
                    Some(target) => {
                        let canonical = canonical_link_target(&binding_path, &target);
                        by_path.get(canonical.as_str()).copied().unwrap_or(body)
                    }
                    None => body,
                }
            });
            let grants_exec = EXEC_GRANTS.iter().any(|g| resolved.contains(g));
            for script in ["S45-shell-guard.kai", "S46-commit-guard.kai"] {
                let guard = format!("{RC_VFS_ROOT}/{ty}/create/{script}");
                match (grants_exec, by_path.contains_key(guard.as_str())) {
                    (true, false) => missing.push(guard),
                    (false, true) => unneeded.push(guard),
                    _ => {}
                }
            }
        }

        assert!(
            missing.is_empty(),
            "exec-granting seats missing the shell guard: {missing:#?}"
        );
        assert!(
            unneeded.is_empty(),
            "seats without exec that ship the shell guard: {unneeded:#?}"
        );
    }

    /// Every seat that ships the shell guard can run `shell_write`, so the
    /// council may gate it: its create lifecycle, and its fork lifecycle
    /// when it has one, ship `S50-council-seats.kai`, which builds the
    /// seat's council seats ahead of its first decision. person and mcp are
    /// the exceptions: person is every root character's own space, and mcp
    /// is the debugging and admin seat, and neither is put under a council.
    /// No other seat ships it.
    #[test]
    fn the_gated_seats_build_their_council_seats_at_create_and_fork() {
        let seeds = seed_files();
        let has = |path: String| seeds.iter().any(|(p, _)| *p == path);
        let mut types: Vec<&str> = seeds
            .iter()
            .filter_map(|(p, _)| rc_relpath(p))
            .filter_map(|rel| rel.split('/').next())
            .filter(|t| *t != "lib")
            .collect();
        types.sort_unstable();
        types.dedup();
        let mut wrong = Vec::new();
        for ty in types {
            let gated = has(format!("{RC_VFS_ROOT}/{ty}/create/S45-shell-guard.kai")) && !["person", "mcp"].contains(&ty);
            let forks = seeds.iter().any(|(p, _)| p.starts_with(&format!("{RC_VFS_ROOT}/{ty}/fork/")));
            for (verb, wanted) in [("create", gated), ("fork", gated && forks)] {
                let path = format!("{RC_VFS_ROOT}/{ty}/{verb}/S50-council-seats.kai");
                if has(path.clone()) != wanted {
                    wrong.push((path, wanted));
                }
            }
        }
        assert!(wrong.is_empty(), "council-seat scripts missing (true) or unneeded (false): {wrong:#?}");
    }

    /// A test kernel seeds this tree (`SshServerConfig::ephemeral`), and a
    /// test kernel must never reach the network. No seed body registers or
    /// calls `curl`; an rc hook that needs the network is an operator's own
    /// file, not a default.
    #[test]
    fn no_seed_reaches_the_network() {
        let reaching: Vec<String> = seed_files()
            .into_iter()
            .filter(|(_, body)| {
                body.lines().any(|line| {
                    let code = line.split('#').next().unwrap_or("");
                    code.contains("kaish-tools curl") || code.contains("curl ")
                })
            })
            .map(|(path, _)| path)
            .collect();
        assert!(reaching.is_empty(), "seeds that reach the network: {reaching:#?}");
    }

    /// banto, supervisor, and actor speak of characters and their rc directories,
    /// not of types or seats, and author markdown stance blocks.
    #[test]
    fn orchestration_stances_use_current_character_terms() {
        let stale_words = [
            "/config/rc/<type>",
            "each in the type",
            "context types",
            "context character",
            "a type that selects",
            "seat",
        ];
        for dir in ["banto", "supervisor", "actor", "coder", "reviewer"] {
            let script_path = format!("/config/rc/{dir}/create/S00-stance.kai");
            let script = seed_body(&script_path).unwrap_or_else(|| panic!("missing {script_path}"));
            assert!(
                script.contains("kj block create --role system") && script.contains("text/markdown"),
                "{dir}: {script}"
            );
            let stance_path = format!("/config/rc/{dir}/create/S00-stance.md");
            let stance = seed_body(&stance_path).unwrap_or_else(|| panic!("missing {stance_path}"));
            let flat = stance.split_whitespace().collect::<Vec<_>>().join(" ");
            for stale in stale_words {
                assert!(!flat.contains(stale), "{dir}'s stance still speaks of {stale:?}: {flat}");
            }
        }
        let help = seed_body("/config/rc/banto/create/S05-env.md").expect("banto env");
        let help_flat = help.split_whitespace().collect::<Vec<_>>().join(" ");
        for stale in stale_words {
            assert!(!help_flat.contains(stale), "banto's kj help still speaks of {stale:?}: {help_flat}");
        }
    }

    /// The person and banto directories carry their bindings in `authority.toml`.
    #[test]
    fn the_person_and_banto_directories_bind() {
        let person = crate::authority_seed::authority_template("person").expect("person authority.toml");
        let banto = crate::authority_seed::authority_template("banto").expect("banto authority.toml");
        for grant in ["admin", "house", "operator", "system", "exec", "facade:shell"] {
            let token = format!("\"{grant}\"");
            assert!(person.contains(&token), "person.toml grants {grant}");
            assert!(!banto.contains(&token) || grant == "facade:shell", "banto.toml grants {grant}");
        }
        let shared_input = seed_body("/config/rc/lib/create/S11-person-input.kai").expect("shared person input");
        assert!(shared_input.contains("kj binding allow \"facade:submit_input\"\n"));
        for dir in ["assistant", "astra", "banto", "companion", "council", "actor", "coder", "reviewer", "person", "supervisor", "storyteller", "toolie"] {
            let link = seed_body(&format!("/config/rc/{dir}/create/S11-person-input.kai"))
                .unwrap_or_else(|| panic!("{dir}/create/S11-person-input.kai missing"));
            if dir == "toolie" {
                assert!(link.contains(". /config/rc/lib/create/S11-person-input.kai"), "{link}");
            } else {
                assert_eq!(link.trim(), "/config/rc/lib/create/S11-person-input.kai");
            }
        }
        assert!(banto.contains("\"drive\""), "banto.toml drives the contexts it starts");
        assert!(!person.contains("\"drive\""), "a person refuses drives");
        for script in ["S05-env.kai", "S16-handoff.kai", "S17-predecessor.kai", "S20-cache.kai", "S25-datetime.kai",
                       "S45-shell-guard.kai", "S50-council-seats.kai"] {
            assert!(seed_body(&format!("/config/rc/banto/create/{script}")).is_some(), "banto/create/{script}");
        }
        assert!(seed_body("/config/rc/person/create/S45-shell-guard.kai").is_some());
    }

    // --- diff_rc_tree ---

    /// Recursive listing with kind, size, mtime, link target for before/after checks.
    fn snapshot(root: &std::path::Path) -> Vec<String> {
        use std::os::unix::fs::MetadataExt;
        fn walk(root: &std::path::Path, rel: &str, out: &mut Vec<String>) {
            let mut names: Vec<_> = std::fs::read_dir(root.join(rel)).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().into_owned()).collect();
            names.sort();
            for n in names {
                let child = if rel.is_empty() { n } else { format!("{rel}/{n}") };
                let m = std::fs::symlink_metadata(root.join(&child)).unwrap();
                let extra = if m.file_type().is_symlink() {
                    std::fs::read_link(root.join(&child)).unwrap().to_string_lossy().into_owned()
                } else if m.is_file() {
                    std::fs::read_to_string(root.join(&child)).unwrap_or_default()
                } else {
                    String::new()
                };
                out.push(format!("{child}|{}|{}|{}|{extra}", m.mode(), m.size(), m.mtime_nsec()));
                if m.is_dir() {
                    walk(root, &child, out);
                }
            }
        }
        let mut out = Vec::new();
        walk(root, "", &mut out);
        out
    }

    fn first_file_seed() -> (String, String) {
        seed_files().into_iter().map(|(p, b)| (rc_relpath(&p).unwrap().to_string(), b.to_string()))
            .find(|(_, b)| !b.contains('\n') || b.lines().count() > 1).unwrap()
    }

    #[test]
    fn diff_of_a_fresh_tree_is_clean_and_writes_nothing() {
        let dir = tempfile::tempdir().unwrap();
        ensure_rc_seed_files(dir.path()).unwrap();
        let before = snapshot(dir.path());
        let r = diff_rc_tree(dir.path()).unwrap();
        assert!(r.root_exists);
        assert!(r.missing.is_empty() && r.differs.is_empty() && r.type_changes.is_empty());
        assert!(r.local_only.is_empty() && r.kept_differs.is_empty());
        assert_eq!(r.unchanged, seed_files().len());
        assert_eq!(before, snapshot(dir.path()));
    }

    #[test]
    fn diff_of_a_missing_root_reports_everything_missing_and_creates_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("nope/rc");
        let r = diff_rc_tree(&root).unwrap();
        assert!(!r.root_exists);
        assert_eq!(r.missing.len(), seed_files().len());
        assert!(!dir.path().join("nope").exists(), "a diff must not create the root");
        let (rel, body) = first_file_seed();
        let m = r.missing.iter().find(|m| m.path == rel).unwrap();
        assert!(m.diff.contains("/dev/null") && m.diff.contains(&format!("b/shipped/{rel}")));
        assert!(m.diff.lines().any(|l| l.starts_with('+') && !l.starts_with("+++")) || body.is_empty());
    }

    #[test]
    fn diff_does_not_create_a_missing_subdirectory() {
        let dir = tempfile::tempdir().unwrap();
        ensure_rc_seed_files(dir.path()).unwrap();
        std::fs::remove_dir_all(dir.path().join("actor")).unwrap();
        let before = snapshot(dir.path());
        let r = diff_rc_tree(dir.path()).unwrap();
        assert!(r.missing.iter().any(|m| m.path.starts_with("actor/")));
        assert!(!dir.path().join("actor").exists());
        assert_eq!(before, snapshot(dir.path()));
    }

    #[test]
    fn diff_shows_installed_as_old_and_shipped_as_new() {
        let dir = tempfile::tempdir().unwrap();
        ensure_rc_seed_files(dir.path()).unwrap();
        let (rel, body) = first_file_seed();
        std::fs::write(dir.path().join(&rel), format!("{body}local line\n")).unwrap();
        let r = diff_rc_tree(dir.path()).unwrap();
        let d = r.differs.iter().find(|d| d.path == rel).expect("differs");
        assert!(d.diff.contains(&format!("--- a/installed/{rel}")), "{}", d.diff);
        assert!(d.diff.contains(&format!("+++ b/shipped/{rel}")));
        assert!(d.diff.contains("-local line"), "installed-only line is a deletion: {}", d.diff);
        assert_eq!(r.unchanged, seed_files().len() - 1);
    }

    #[test]
    fn diff_separates_kept_absence_and_kept_divergence() {
        let dir = tempfile::tempdir().unwrap();
        ensure_rc_seed_files(dir.path()).unwrap();
        let files: Vec<_> = seed_files().into_iter().filter(|(p, b)| {
            let known: std::collections::HashSet<String> = seed_files().into_iter().map(|(p, _)| p).collect();
            seed_link_target(p, b, &known).is_none()
        }).collect();
        let a = rc_relpath(&files[0].0).unwrap().to_string();
        let b = rc_relpath(&files[1].0).unwrap().to_string();
        std::fs::remove_file(dir.path().join(&a)).unwrap();
        std::fs::write(dir.path().join(format!("{a}.keep")), "").unwrap();
        std::fs::write(dir.path().join(&b), "edited\n").unwrap();
        std::fs::write(dir.path().join(format!("{b}.keep")), "").unwrap();
        let r = diff_rc_tree(dir.path()).unwrap();
        assert_eq!(r.absent_kept, vec![a.clone()]);
        assert!(!r.missing.iter().any(|m| m.path == a));
        assert!(r.kept_differs.iter().any(|d| d.path == b));
        assert!(!r.differs.iter().any(|d| d.path == b));
        assert!(!r.local_only.iter().any(|p| p.ends_with(".keep")), "{:?}", r.local_only);
    }

    fn composed_link() -> String {
        let dir = tempfile::tempdir().unwrap();
        ensure_rc_seed_files(dir.path()).unwrap();
        "actor/create/S20-cache.kai".to_string()
    }

    #[test]
    fn diff_reports_link_file_and_target_type_changes_without_reading_through() {
        let dir = tempfile::tempdir().unwrap();
        ensure_rc_seed_files(dir.path()).unwrap();
        let link = composed_link();
        // symlink -> regular file
        std::fs::remove_file(dir.path().join(&link)).unwrap();
        std::fs::write(dir.path().join(&link), "mine\n").unwrap();
        // regular file -> symlink (target outside the root)
        let (rel, _) = first_file_seed();
        std::fs::remove_file(dir.path().join(&rel)).unwrap();
        std::os::unix::fs::symlink("../../../elsewhere/x.kai", dir.path().join(&rel)).unwrap();
        let r = diff_rc_tree(dir.path()).unwrap();
        let a = r.type_changes.iter().find(|t| t.path == link).expect("link->file");
        assert!(a.shipped.starts_with("symlink -> ") && a.installed == "regular file", "{a:?}");
        let b = r.type_changes.iter().find(|t| t.path == rel).expect("file->link");
        assert_eq!(b.shipped, "regular file");
        assert!(b.installed.contains("elsewhere/x.kai") && b.installed.contains("escapes"), "{b:?}");
        assert!(!r.differs.iter().any(|d| d.path == rel || d.path == link));
    }

    #[test]
    fn diff_reports_a_link_with_a_different_target_and_a_directory_in_a_file_slot() {
        let dir = tempfile::tempdir().unwrap();
        ensure_rc_seed_files(dir.path()).unwrap();
        let link = composed_link();
        std::fs::remove_file(dir.path().join(&link)).unwrap();
        std::os::unix::fs::symlink("../../lib/create/S10-other.kai", dir.path().join(&link)).unwrap();
        let (rel, _) = first_file_seed();
        std::fs::remove_file(dir.path().join(&rel)).unwrap();
        std::fs::create_dir(dir.path().join(&rel)).unwrap();
        let r = diff_rc_tree(dir.path()).unwrap();
        let a = r.type_changes.iter().find(|t| t.path == link).unwrap();
        assert!(a.installed.contains("S10-other.kai") && !a.installed.contains("escapes"), "{a:?}");
        let b = r.type_changes.iter().find(|t| t.path == rel).unwrap();
        assert_eq!(b.installed, "directory");
    }

    #[test]
    fn diff_does_not_enter_a_symlinked_directory() {
        let dir = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        std::fs::write(outside.path().join("secret.kai"), "x").unwrap();
        std::fs::create_dir(outside.path().join("create")).unwrap();
        std::fs::write(outside.path().join("create/S00-stance.kai.keep"), "").unwrap();
        ensure_rc_seed_files(dir.path()).unwrap();
        std::fs::remove_dir_all(dir.path().join("actor")).unwrap();
        std::os::unix::fs::symlink(outside.path(), dir.path().join("actor")).unwrap();
        std::os::unix::fs::symlink(outside.path(), dir.path().join("mine")).unwrap();
        let r = diff_rc_tree(dir.path()).unwrap();
        let t = r.type_changes.iter().find(|t| t.path.starts_with("actor/")).expect("blocked by symlinked parent");
        assert!(t.installed.contains("is a symlink") && t.installed.contains("not followed"));
        assert!(r.type_changes.iter().any(|t| t.path == "actor/create/S00-stance.kai" && !t.kept),
            "a marker behind a blocked parent must not be probed");
        assert!(r.local_only.iter().any(|p| p.starts_with("mine -> ") && p.contains("escapes")), "{:?}", r.local_only);
        assert!(!r.local_only.iter().any(|p| p.contains("secret")));
    }

    #[test]
    fn diff_names_authority_files_without_reading_them() {
        let dir = tempfile::tempdir().unwrap();
        ensure_rc_seed_files(dir.path()).unwrap();
        std::fs::create_dir_all(dir.path().join("claude")).unwrap();
        std::fs::write(dir.path().join("claude/authority.toml"), "exec = 'GRANT-MARKER'\n").unwrap();
        std::os::unix::fs::symlink("../claude/authority.toml", dir.path().join("actor/authority.toml")).unwrap();
        std::os::unix::fs::symlink("../claude/authority.toml", dir.path().join("actor/create/S98-peek")).unwrap();
        let before = snapshot(dir.path());
        let r = diff_rc_tree(dir.path()).unwrap();
        assert_eq!(
            r.protected,
            vec!["actor/authority.toml (symlink; not followed)".to_string(), "claude/authority.toml (present)".to_string()]
        );
        assert!(!r.local_only.iter().any(|p| p.contains("authority.toml (") || p.starts_with("claude/")), "{:?}", r.local_only);
        assert!(!format!("{r:?}").contains("GRANT-MARKER"), "authority contents leaked: {r:?}");
        assert_eq!(snapshot(dir.path()), before);
    }

    #[test]
    fn a_slashed_character_authority_file_is_protected_in_the_diff() {
        for rel in ["kohai/authority.toml", "audio/host/authority.toml", "a/b/c/authority.toml"] {
            assert!(is_authority_path(rel), "{rel}");
        }
        for rel in ["kohai/Authority.toml", "a/b/AUTHORITY.TOML", "kohai/config-writes.toml", "audio/host/Config-Writes.toml"] {
            assert!(is_authority_path(rel), "{rel}");
        }
        for rel in ["authority.toml", "kohai/create/S10-x.kai", "kohai/authority.toml/x", "/authority.toml", "a//authority.toml"] {
            assert!(!is_authority_path(rel), "{rel}");
        }
    }

    /// Musician tick weather coupling is strictly opt-in behind `KJ_LISTEN_SYSTEM=1`,
    /// reads `/run/pulse/weather.json`, skips stale snapshots, and keeps Rust paths
    /// out of model/operator-facing RC prose (`docs/writing.md`).
    #[test]
    fn musician_tick_weather_coupling_is_opt_in_and_clean() {
        let body = seed_body("/config/rc/musician/tick/S10-drive.kai")
            .expect("musician tick script seeded");
        assert!(
            body.contains("if [[ \"${KJ_LISTEN_SYSTEM:-}\" = \"1\" ]]; then"),
            "system weather coupling must be strictly gated on KJ_LISTEN_SYSTEM=1"
        );
        assert!(body.contains("/run/pulse/weather.json"));
        assert!(body.contains(".stale == false"));
        assert!(body.contains("all(type == \"number\")"));
        assert!(body.contains("rig_health="));
        assert!(
            !body.contains("::"),
            "RC scripts must not contain internal Rust module paths"
        );
    }
}
