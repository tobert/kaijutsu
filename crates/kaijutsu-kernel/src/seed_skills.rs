//! Built-in Markdown skill seeds, embedded at build time and seeded onto the
//! `/config/skills` tree on first boot.
//!
//! A skill is one small portable Markdown file at `<slug>/SKILL.md`. The
//! body lives under `assets/defaults/skills/` and is embedded here via
//! [`include_dir!`]; that embedded tree is the manifest. Only the exact
//! `<slug>/SKILL.md` shape is collected, so scripts and other files under the
//! seed tree are refused rather than seeded.
//!
//! Same seed contract as rc/config: the deployed tree is live truth. Boot
//! installs missing defaults on a fresh tree; `kaijutsu-server skills reseed`
//! installs missing defaults, names files that differ from their default and
//! leaves them alone, and `--force` explicitly replaces them. `--diff` only
//! reads. Reseeding never follows a symlink out of the skills root and writes
//! no scripts or grants.

use std::io::{Error, ErrorKind};
use std::path::Path;

use include_dir::{include_dir, Dir, DirEntry};

/// Largest shipped skill file accepted. The skill reader refuses anything
/// above this size.
pub const MAX_SKILL_BYTES: usize = 64 * 1024;

/// The embedded `/config/skills` seed tree, a 1:1 mirror of
/// `assets/defaults/skills/`.
static SKILLS_SEED_DIR: Dir<'static> =
    include_dir!("$CARGO_MANIFEST_DIR/../../assets/defaults/skills");

/// The VFS root every skill lives under. Re-exported from
/// [`kaijutsu_types::paths::SKILLS_ROOT`] — the single source of truth.
pub use kaijutsu_types::paths::SKILLS_ROOT as SKILLS_VFS_ROOT;

/// Strip the `/config/skills/` prefix from a canonical skill path.
fn skills_relpath(canonical: &str) -> Option<&str> {
    canonical.strip_prefix(SKILLS_VFS_ROOT)?.strip_prefix('/')
}

/// A portable skill directory name: 1..=64 bytes, lowercase ASCII letters and
/// digits in hyphen-separated non-empty groups.
fn valid_slug(name: &str) -> bool {
    (1..=64).contains(&name.len())
        && name.split('-').all(|part| {
            !part.is_empty()
                && part.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
        })
}

/// Collect the embedded `<slug>/SKILL.md` seeds. Any other embedded file or
/// directory shape panics loudly: the shipped default set may only contain
/// small portable Markdown skills, never scripts or nested assets.
fn collect_seeds(dir: &'static Dir<'static>, out: &mut Vec<(String, &'static str)>) {
    for entry in dir.entries() {
        match entry {
            DirEntry::Dir(sub) => {
                let name = sub.path().to_str().unwrap_or_else(|| {
                    panic!("embedded skill directory has a non-UTF-8 path")
                });
                assert!(valid_slug(name), "invalid embedded skill slug '{name}'");
                let entries = sub.entries();
                assert_eq!(
                    entries.len(),
                    1,
                    "embedded skill '{name}' may contain only SKILL.md"
                );
                let body = match &entries[0] {
                    DirEntry::File(file)
                        if file.path().file_name().and_then(|n| n.to_str()) == Some("SKILL.md") =>
                    {
                        let body = file
                            .contents_utf8()
                            .expect("embedded skill must be valid UTF-8");
                        assert!(
                            body.len() <= MAX_SKILL_BYTES,
                            "embedded skill {name}/SKILL.md exceeds 64 KiB"
                        );
                        body
                    }
                    _ => panic!("embedded skill '{name}' may contain only SKILL.md"),
                };
                out.push((format!("{SKILLS_VFS_ROOT}/{name}/SKILL.md"), body));
            }
            DirEntry::File(file) => {
                let rel = file.path().to_str().unwrap_or("<non-UTF-8>");
                panic!("embedded skills tree has non-skill file '{rel}'; only <slug>/SKILL.md may ship");
            }
        }
    }
}

/// The embedded seed set as `(canonical /config/skills/<slug>/SKILL.md path,
/// body)` pairs, sorted by path.
pub fn seed_files() -> Vec<(String, &'static str)> {
    let mut out = Vec::new();
    collect_seeds(&SKILLS_SEED_DIR, &mut out);
    out.sort_by(|a, b| a.0.cmp(&b.0));
    out
}

/// The embedded seed body for one canonical skill path, or `None` if no seed
/// ships for it.
pub fn seed_body(canonical_path: &str) -> Option<&'static str> {
    let rel = skills_relpath(canonical_path)?;
    let (slug, file) = rel.split_once('/')?;
    if file != "SKILL.md" || !valid_slug(slug) {
        return None;
    }
    SKILLS_SEED_DIR.get_file(rel).and_then(|f| f.contents_utf8())
}

/// True if `<rel>.keep` exists beside a seed path: the player owns that entry,
/// whether they edited it, replaced it with a link, or removed it.
fn is_kept(root: &Path, rel: &str) -> bool {
    std::fs::symlink_metadata(root.join(format!("{rel}.keep"))).is_ok()
}

/// Write a new regular file without following a symlink or replacing one that
/// appeared concurrently. The caller has already removed any forced target.
fn write_new_skill(dest: &Path, content: &str) -> std::io::Result<()> {
    use std::io::Write;
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(dest)?;
    file.write_all(content.as_bytes())
}

/// What one skills reseed did, per entry in the embedded set.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct SkillsSeedReport {
    /// Entries that were absent and are now installed.
    pub written: usize,
    /// Entries that existed, differed from their seed, and were replaced.
    /// Always 0 without `force`.
    pub replaced: usize,
    /// Entries already identical to their embedded seed. Nothing to do.
    pub unchanged: usize,
    /// Paths, relative to the skills root, that exist and differ from their
    /// embedded seed and were left alone. Always empty with `force`, where
    /// the same entries are counted in `replaced` instead.
    pub diverged: Vec<String>,
    /// Seed paths with a `<path>.keep` file beside them, left as they are
    /// (present, edited, or absent), even with `force`.
    pub kept: Vec<String>,
}

/// Write the embedded skill seeds into `root` (the host directory mounted at
/// `/config/skills`).
///
/// Without `force` this is install-if-absent: an existing file is left alone,
/// so an edit survives, while an absent seed is installed (boot only runs
/// this on a fresh tree, so a file removed from a live tree is not resurrected
/// by an ordinary boot). It still compares each existing entry and names the
/// ones that differ in [`SkillsSeedReport::diverged`]. With `force` a file
/// whose content differs is replaced and a removed one comes back. A
/// symlinked skill directory or `SKILL.md` is never followed; `force` removes
/// the link itself and writes a real directory/file under the root.
///
/// A seed path with `<path>.keep` beside it is left exactly as it is, present,
/// edited, or absent, with or without `force`, and named in
/// [`SkillsSeedReport::kept`].
pub fn reseed_skills_files(root: &Path, force: bool) -> std::io::Result<SkillsSeedReport> {
    let mut report = SkillsSeedReport::default();
    for (path, content) in seed_files() {
        let Some(rel) = skills_relpath(&path) else { continue };
        let Some((slug, _)) = rel.split_once('/') else { continue };
        if is_kept(root, rel) {
            report.kept.push(rel.to_string());
            continue;
        }
        let dir = root.join(slug);
        let dest = dir.join("SKILL.md");

        match std::fs::symlink_metadata(&dir) {
            Ok(meta) if meta.is_dir() => {}
            Ok(_) => {
                // A symlink or non-directory standing where the skill
                // directory belongs is never followed.
                if !force {
                    report.diverged.push(rel.to_string());
                    continue;
                }
                std::fs::remove_file(&dir)?;
                std::fs::create_dir_all(&dir)?;
                report.replaced += 1;
                write_new_skill(&dest, content)?;
                continue;
            }
            Err(e) if e.kind() == ErrorKind::NotFound => {
                std::fs::create_dir_all(&dir)?;
                report.written += 1;
                write_new_skill(&dest, content)?;
                continue;
            }
            Err(e) => return Err(e),
        }

        match std::fs::symlink_metadata(&dest) {
            Ok(meta) if meta.file_type().is_symlink() => {
                if !force {
                    report.diverged.push(rel.to_string());
                    continue;
                }
                std::fs::remove_file(&dest)?;
                report.replaced += 1;
                write_new_skill(&dest, content)?;
            }
            Ok(meta) if meta.is_file() => {
                let matches = std::fs::read(&dest)
                    .map(|got| got == content.as_bytes())
                    .unwrap_or(false);
                if matches {
                    report.unchanged += 1;
                    continue;
                }
                if !force {
                    report.diverged.push(rel.to_string());
                    continue;
                }
                std::fs::remove_file(&dest)?;
                report.replaced += 1;
                write_new_skill(&dest, content)?;
            }
            Ok(_) => {
                if !force {
                    report.diverged.push(rel.to_string());
                    continue;
                }
                return Err(Error::new(
                    ErrorKind::InvalidInput,
                    format!("{} is not a regular file", dest.display()),
                ));
            }
            Err(e) if e.kind() == ErrorKind::NotFound => {
                report.written += 1;
                write_new_skill(&dest, content)?;
            }
            Err(e) => return Err(e),
        }
    }
    report.diverged.sort();
    report.kept.sort();
    Ok(report)
}

/// Write the embedded default skills into a fresh tree. Returns the number of
/// files newly written.
pub fn ensure_skills_seed_files(root: &Path) -> std::io::Result<usize> {
    reseed_skills_files(root, false).map(|r| r.written)
}

/// A shipped path and the unified diff (installed old, shipped new).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SkillsDiffFile {
    pub path: String,
    pub diff: String,
}

/// A path whose kind differs between the shipped and installed skills trees.
/// Described, never diffed or followed through.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SkillsTypeChange {
    pub path: String,
    pub shipped: String,
    pub installed: String,
    /// A `<path>.keep` file sits beside it.
    pub kept: bool,
}

/// How an installed skills tree differs from the embedded defaults, from
/// [`diff_skills_tree`]. Nothing here was written; every installed path was
/// read with `symlink_metadata` first and no symlink was followed.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct SkillsDiffReport {
    /// False when the skills root itself is absent; every shipped path is then missing.
    pub root_exists: bool,
    /// Shipped, absent from the install, no `.keep`. File content is an all-`+` hunk.
    pub missing: Vec<SkillsDiffFile>,
    /// Shipped and absent, with a `<path>.keep` beside it: absent on purpose.
    pub absent_kept: Vec<String>,
    /// Regular files whose content differs.
    pub differs: Vec<SkillsDiffFile>,
    /// Like `differs`, with a `<path>.keep` beside the file.
    pub kept_differs: Vec<SkillsDiffFile>,
    /// Kind or symlink differences.
    pub type_changes: Vec<SkillsTypeChange>,
    /// Installed paths that are neither shipped nor their `.keep` marker. A
    /// symlink whose target runs out of the skills root says so.
    pub local_only: Vec<String>,
    /// Shipped paths identical to their install.
    pub unchanged: usize,
}

/// Compare the installed skills tree at `root` with the embedded seeds and
/// write nothing: no directory is created, and no symlink is followed (a
/// symlinked skill directory is reported, not entered). A missing `root`
/// reports every shipped path missing.
pub fn diff_skills_tree(root: &Path) -> std::io::Result<SkillsDiffReport> {
    use std::collections::BTreeSet;

    let mut report = SkillsDiffReport::default();
    match std::fs::metadata(root) {
        Ok(m) if m.is_dir() => report.root_exists = true,
        Ok(_) => {
            return Err(Error::new(
                ErrorKind::InvalidInput,
                format!("{} is not a directory", root.display()),
            ));
        }
        Err(e) if e.kind() == ErrorKind::NotFound => {}
        Err(e) => return Err(e),
    }

    let seeds = seed_files();
    let mut claimed: BTreeSet<String> = BTreeSet::new();
    let unified = |rel: &str, old: Option<&str>, new: &str| -> std::io::Result<String> {
        let (old_path, new_path) = (format!("installed/{rel}"), format!("shipped/{rel}"));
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
        let Some(rel) = skills_relpath(path) else { continue };
        claimed.insert(rel.to_string());
        let kept = is_kept(root, rel);
        let Some((slug, _)) = rel.split_once('/') else { continue };
        let dir = root.join(slug);
        let dir_meta = match std::fs::symlink_metadata(&dir) {
            Ok(m) => Some(m),
            Err(e) if e.kind() == ErrorKind::NotFound => None,
            Err(e) => return Err(e),
        };
        if let Some(meta) = &dir_meta {
            if meta.file_type().is_symlink() {
                let t = std::fs::read_link(&dir)?.to_string_lossy().into_owned();
                report.type_changes.push(SkillsTypeChange {
                    path: rel.to_string(),
                    shipped: "regular file".to_string(),
                    installed: format!("parent {slug}/ is a symlink -> {t}; not followed"),
                    kept,
                });
                continue;
            }
            if !meta.is_dir() {
                report.type_changes.push(SkillsTypeChange {
                    path: rel.to_string(),
                    shipped: "regular file".to_string(),
                    installed: format!("parent {slug} is not a directory"),
                    kept,
                });
                continue;
            }
        }
        let meta = if dir_meta.is_none() {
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
                report.missing.push(SkillsDiffFile {
                    path: rel.to_string(),
                    diff: unified(rel, None, content)?,
                });
            }
            continue;
        };

        let dest = root.join(rel);
        if meta.file_type().is_symlink() {
            let t = std::fs::read_link(&dest)?.to_string_lossy().into_owned();
            let esc = if link_escapes(rel, &t) {
                " (target escapes the skills root; not read)"
            } else {
                ""
            };
            report.type_changes.push(SkillsTypeChange {
                path: rel.to_string(),
                shipped: "regular file".to_string(),
                installed: format!("symlink -> {t}{esc}"),
                kept,
            });
            continue;
        }
        if meta.is_dir() {
            report.type_changes.push(SkillsTypeChange {
                path: rel.to_string(),
                shipped: "regular file".to_string(),
                installed: "directory".to_string(),
                kept,
            });
            continue;
        }
        if !meta.is_file() {
            report.type_changes.push(SkillsTypeChange {
                path: rel.to_string(),
                shipped: "regular file".to_string(),
                installed: "special file".to_string(),
                kept,
            });
            continue;
        }
        let bytes = std::fs::read(&dest)?;
        match String::from_utf8(bytes) {
            Ok(got) if got == *content => report.unchanged += 1,
            Ok(got) => {
                let file = SkillsDiffFile {
                    path: rel.to_string(),
                    diff: unified(rel, Some(&got), content)?,
                };
                if kept {
                    report.kept_differs.push(file);
                } else {
                    report.differs.push(file);
                }
            }
            Err(_) => {
                let file = SkillsDiffFile {
                    path: rel.to_string(),
                    diff: "installed file is not valid UTF-8; no diff shown\n".to_string(),
                };
                if kept {
                    report.kept_differs.push(file);
                } else {
                    report.differs.push(file);
                }
            }
        }
    }

    fn walk(
        root: &Path,
        rel: &str,
        claimed: &std::collections::BTreeSet<String>,
        out: &mut Vec<String>,
    ) -> std::io::Result<()> {
        let mut names: Vec<String> = std::fs::read_dir(root.join(rel))?
            .map(|e| e.map(|e| e.file_name().to_string_lossy().into_owned()))
            .collect::<std::io::Result<_>>()?;
        names.sort();
        for name in names {
            let child = if rel.is_empty() { name } else { format!("{rel}/{name}") };
            let meta = std::fs::symlink_metadata(root.join(&child))?;
            if meta.is_dir() {
                walk(root, &child, claimed, out)?;
            } else if claimed.contains(&child)
                || child
                    .strip_suffix(".keep")
                    .is_some_and(|base| claimed.contains(base))
            {
                continue;
            } else if meta.file_type().is_symlink() {
                let t = std::fs::read_link(root.join(&child))?
                    .to_string_lossy()
                    .into_owned();
                let esc = if link_escapes(&child, &t) {
                    " (target escapes the skills root)"
                } else {
                    ""
                };
                out.push(format!("{child} -> {t}{esc}"));
            } else {
                out.push(child);
            }
        }
        Ok(())
    }
    if report.root_exists {
        walk(root, "", &claimed, &mut report.local_only)?;
    }
    Ok(report)
}

/// True if the symlink at `link_rel` (relative to the skills root) with
/// target `target` points outside the root, judged lexically. An absolute
/// target counts as escaping.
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
