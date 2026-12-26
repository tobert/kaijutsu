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
//! reads. Every path component below the skills root is opened fd-relative
//! with `O_NOFOLLOW`; reseeding never follows a symlink out of the tree, never
//! accepts a symlinked root, and bounds every installed-file read to 64 KiB.

use std::io::{Error, ErrorKind};
use std::path::Path;

use include_dir::{include_dir, Dir, DirEntry};
use rustix::fd::OwnedFd;
use rustix::io::Errno;

/// Largest shipped skill file accepted. The skill reader refuses anything
/// above this size.
pub const MAX_SKILL_BYTES: usize = 64 * 1024;

const SKILL_FILE: &str = "SKILL.md";
const KEEP_FILE: &str = "SKILL.md.keep";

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
    if file != SKILL_FILE || !valid_slug(slug) {
        return None;
    }
    SKILLS_SEED_DIR.get_file(rel).and_then(|f| f.contents_utf8())
}

#[test]
fn steward_tuning_examples_parse_as_literal_kj_commands() {
    let guide = seed_body("/config/skills/steward-tuning/SKILL.md").unwrap();
    let mut examples = Vec::new();
    for line in guide.lines().filter(|line| line.starts_with("kj ")) {
        let args = crate::kj::yield_intent::standalone_kj(line).expect(line);
        crate::kj::kj_command().try_get_matches_from(args).unwrap_or_else(|e| panic!("{line}: {e}"));
        examples.push(line);
    }
    for command in ["kj price set ", "kj price set-tool ", "kj price import ", "kj backend model set ", "kj gate check"] {
        assert!(examples.iter().any(|line| line.starts_with(command)), "missing recipe: {command}");
    }
}

/// Open the skills root itself as a real directory: a symlinked root is
/// refused, never followed. `Ok(None)` only when the root is absent.
fn open_root_nofollow(root: &Path) -> std::io::Result<Option<OwnedFd>> {
    use rustix::fs::{Mode, OFlags, open};
    match open(
        root,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    ) {
        Ok(fd) => Ok(Some(fd)),
        Err(Errno::NOENT) => Ok(None),
        Err(e) => Err(std::io::Error::from(e)),
    }
}

/// Open one skill directory below `parent` without following a link.
fn open_dir_nofollow(parent: &OwnedFd, name: &str) -> Result<OwnedFd, Errno> {
    use rustix::fs::{Mode, OFlags, openat};
    openat(
        parent,
        name,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    )
}

/// Open one regular file below `parent` without following a link or blocking
/// on a special file.
fn open_file_nofollow(parent: &OwnedFd, name: &str) -> Result<OwnedFd, Errno> {
    use rustix::fs::{Mode, OFlags, openat};
    openat(
        parent,
        name,
        OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::NONBLOCK,
        Mode::empty(),
    )
}

/// Read at most `limit` bytes from `fd`; `None` means the file is larger.
/// The read is bounded even when the installed file is unbounded.
fn read_bounded(fd: OwnedFd, limit: usize) -> std::io::Result<Option<Vec<u8>>> {
    use std::io::Read;
    let mut file = std::fs::File::from(fd);
    let mut buf = Vec::new();
    file.by_ref().take((limit as u64) + 1).read_to_end(&mut buf)?;
    if buf.len() > limit {
        Ok(None)
    } else {
        Ok(Some(buf))
    }
}

/// The link target next to `parent`, read without following it.
fn link_target(parent: &OwnedFd, name: &str) -> std::io::Result<String> {
    use rustix::fs::readlinkat;
    let target = readlinkat(parent, name, Vec::new()).map_err(std::io::Error::from)?;
    Ok(String::from_utf8_lossy(target.as_bytes()).into_owned())
}

/// True if `<dir>/SKILL.md.keep` exists. `statat` does not follow the sentinel
/// itself, and the parent directory fd is already known not to be a link.
fn has_keep(dir: &OwnedFd) -> std::io::Result<bool> {
    use rustix::fs::{AtFlags, statat};
    match statat(dir, KEEP_FILE, AtFlags::SYMLINK_NOFOLLOW) {
        Ok(_) => Ok(true),
        Err(Errno::NOENT) => Ok(false),
        Err(e) => Err(std::io::Error::from(e)),
    }
}

/// Create one slug directory relative to the root fd, then open it without
/// following a link.
fn make_slug_dir(root: &OwnedFd, slug: &str) -> std::io::Result<OwnedFd> {
    use rustix::fs::{Mode, mkdirat};
    match mkdirat(root, slug, Mode::from_raw_mode(0o755)) {
        Ok(()) => {}
        Err(Errno::EXIST) => {}
        Err(e) => return Err(std::io::Error::from(e)),
    }
    open_dir_nofollow(root, slug).map_err(std::io::Error::from)
}

/// Write a new regular file into an open directory without following a link
/// or replacing one that appeared concurrently.
fn write_new_skill_at(dir: &OwnedFd, name: &str, content: &str) -> std::io::Result<()> {
    use rustix::fs::{Mode, OFlags, openat};
    use std::io::Write;
    let fd = openat(
        dir,
        name,
        OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::from_raw_mode(0o644),
    )
    .map_err(std::io::Error::from)?;
    let mut file = std::fs::File::from(fd);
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
/// whose content differs is replaced and a removed one comes back. The root
/// itself and every component below it is opened without following symlinks;
/// `force` removes a link itself rather than writing through it.
///
/// A seed path with `<path>.keep` beside it is left exactly as it is, present,
/// edited, or absent, with or without `force`, and named in
/// [`SkillsSeedReport::kept`]. The sentinel is checked through the opened
/// skill-directory fd, so a symlinked skill directory cannot supply one.
pub fn reseed_skills_files(root: &Path, force: bool) -> std::io::Result<SkillsSeedReport> {
    use rustix::fs::{AtFlags, Mode, mkdirat, unlinkat};

    let mut report = SkillsSeedReport::default();
    let root_fd = match open_root_nofollow(root)? {
        Some(fd) => fd,
        None => {
            std::fs::create_dir_all(root)?;
            open_root_nofollow(root)?.ok_or_else(|| {
                Error::new(
                    ErrorKind::NotFound,
                    format!("{} could not be opened after creation", root.display()),
                )
            })?
        }
    };
    for (path, content) in seed_files() {
        let Some(rel) = skills_relpath(&path) else { continue };
        let Some((slug, _)) = rel.split_once('/') else { continue };
        let dir = match open_dir_nofollow(&root_fd, slug) {
            Ok(fd) => fd,
            Err(Errno::NOENT) => {
                let dir = make_slug_dir(&root_fd, slug)?;
                report.written += 1;
                write_new_skill_at(&dir, SKILL_FILE, content)?;
                continue;
            }
            Err(Errno::LOOP) | Err(Errno::NOTDIR) => {
                if !force {
                    report.diverged.push(rel.to_string());
                    continue;
                }
                unlinkat(&root_fd, slug, AtFlags::empty()).map_err(std::io::Error::from)?;
                mkdirat(&root_fd, slug, Mode::from_raw_mode(0o755))
                    .map_err(std::io::Error::from)?;
                let dir = open_dir_nofollow(&root_fd, slug).map_err(std::io::Error::from)?;
                report.replaced += 1;
                write_new_skill_at(&dir, SKILL_FILE, content)?;
                continue;
            }
            Err(e) => return Err(std::io::Error::from(e)),
        };
        if has_keep(&dir)? {
            report.kept.push(rel.to_string());
            continue;
        }
        match open_file_nofollow(&dir, SKILL_FILE) {
            Ok(fd) => {
                let stat = rustix::fs::fstat(&fd).map_err(std::io::Error::from)?;
                if rustix::fs::FileType::from_raw_mode(stat.st_mode)
                    != rustix::fs::FileType::RegularFile
                {
                    if !force {
                        report.diverged.push(rel.to_string());
                        continue;
                    }
                    return Err(Error::new(
                        ErrorKind::InvalidInput,
                        format!("{} is not a regular file", root.join(rel).display()),
                    ));
                }
                match read_bounded(fd, MAX_SKILL_BYTES)? {
                    Some(bytes) if bytes == content.as_bytes() => {
                        report.unchanged += 1;
                    }
                    _ => {
                        if !force {
                            report.diverged.push(rel.to_string());
                            continue;
                        }
                        unlinkat(&dir, SKILL_FILE, AtFlags::empty())
                            .map_err(std::io::Error::from)?;
                        report.replaced += 1;
                        write_new_skill_at(&dir, SKILL_FILE, content)?;
                    }
                }
            }
            Err(Errno::NOENT) => {
                report.written += 1;
                write_new_skill_at(&dir, SKILL_FILE, content)?;
            }
            Err(Errno::LOOP) | Err(Errno::NOTDIR) => {
                if !force {
                    report.diverged.push(rel.to_string());
                    continue;
                }
                unlinkat(&dir, SKILL_FILE, AtFlags::empty()).map_err(std::io::Error::from)?;
                report.replaced += 1;
                write_new_skill_at(&dir, SKILL_FILE, content)?;
            }
            Err(e) => return Err(std::io::Error::from(e)),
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
/// opened fd-relative with `O_NOFOLLOW` and reads are bounded.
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
/// write nothing: no directory is created, no symlink is followed (a
/// symlinked root is refused; a symlinked child is reported, not entered),
/// and installed files are read through a 64 KiB bound.
pub fn diff_skills_tree(root: &Path) -> std::io::Result<SkillsDiffReport> {
    use std::collections::BTreeSet;

    let mut report = SkillsDiffReport::default();
    let root_fd = match open_root_nofollow(root)? {
        Some(fd) => {
            report.root_exists = true;
            Some(fd)
        }
        None => None,
    };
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
        let Some((slug, _)) = rel.split_once('/') else { continue };
        let Some(root_fd) = &root_fd else {
            report.missing.push(SkillsDiffFile {
                path: rel.to_string(),
                diff: unified(rel, None, content)?,
            });
            continue;
        };
        let dir = match open_dir_nofollow(root_fd, slug) {
            Ok(fd) => fd,
            Err(Errno::NOENT) => {
                report.missing.push(SkillsDiffFile {
                    path: rel.to_string(),
                    diff: unified(rel, None, content)?,
                });
                continue;
            }
            Err(Errno::LOOP) | Err(Errno::NOTDIR) => {
                let installed = match link_target(root_fd, slug) {
                    Ok(t) => format!("parent {slug}/ is a symlink -> {t}; not followed"),
                    Err(_) => format!("parent {slug} is not a directory"),
                };
                report.type_changes.push(SkillsTypeChange {
                    path: rel.to_string(),
                    shipped: "regular file".to_string(),
                    installed,
                    kept: false,
                });
                continue;
            }
            Err(e) => return Err(std::io::Error::from(e)),
        };
        let kept = has_keep(&dir)?;
        match open_file_nofollow(&dir, SKILL_FILE) {
            Ok(fd) => {
                let stat = rustix::fs::fstat(&fd).map_err(std::io::Error::from)?;
                let kind = rustix::fs::FileType::from_raw_mode(stat.st_mode);
                if kind != rustix::fs::FileType::RegularFile {
                    let installed = if kind == rustix::fs::FileType::Directory {
                        "directory"
                    } else {
                        "special file"
                    };
                    report.type_changes.push(SkillsTypeChange {
                        path: rel.to_string(),
                        shipped: "regular file".to_string(),
                        installed: installed.to_string(),
                        kept,
                    });
                    continue;
                }
                match read_bounded(fd, MAX_SKILL_BYTES)? {
                    None => {
                        let file = SkillsDiffFile {
                            path: rel.to_string(),
                            diff: "installed file exceeds 64 KiB; no diff shown\n".to_string(),
                        };
                        if kept {
                            report.kept_differs.push(file);
                        } else {
                            report.differs.push(file);
                        }
                    }
                    Some(bytes) => match String::from_utf8(bytes) {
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
                                diff: "installed file is not valid UTF-8; no diff shown\n"
                                    .to_string(),
                            };
                            if kept {
                                report.kept_differs.push(file);
                            } else {
                                report.differs.push(file);
                            }
                        }
                    },
                }
            }
            Err(Errno::NOENT) => {
                if kept {
                    report.absent_kept.push(rel.to_string());
                } else {
                    report.missing.push(SkillsDiffFile {
                        path: rel.to_string(),
                        diff: unified(rel, None, content)?,
                    });
                }
            }
            Err(Errno::LOOP) | Err(Errno::NOTDIR) => {
                let installed = match link_target(&dir, SKILL_FILE) {
                    Ok(t) => {
                        let esc = if link_escapes(rel, &t) {
                            " (target escapes the skills root; not read)"
                        } else {
                            ""
                        };
                        format!("symlink -> {t}{esc}")
                    }
                    Err(_) => "not a regular file".to_string(),
                };
                report.type_changes.push(SkillsTypeChange {
                    path: rel.to_string(),
                    shipped: "regular file".to_string(),
                    installed,
                    kept,
                });
            }
            Err(e) => return Err(std::io::Error::from(e)),
        }
    }

    fn walk(
        dir: &OwnedFd,
        rel: &str,
        claimed: &std::collections::BTreeSet<String>,
        out: &mut Vec<String>,
    ) -> std::io::Result<()> {
        use rustix::fs::{AtFlags, Dir, FileType, statat};
        let mut names: Vec<String> = Vec::new();
        for entry in Dir::read_from(dir).map_err(std::io::Error::from)? {
            let entry = entry.map_err(std::io::Error::from)?;
            // Unlike std::fs::read_dir, rustix returns both dot entries.
            // Never recurse into the current directory or its parent.
            let name = entry.file_name().to_str().map_err(|_| {
                std::io::Error::new(std::io::ErrorKind::InvalidData, "non-UTF-8 skills entry")
            })?;
            if !matches!(name, "." | "..") {
                names.push(name.to_owned());
            }
        }
        names.sort();
        for name in names {
            let child = if rel.is_empty() {
                name.clone()
            } else {
                format!("{rel}/{name}")
            };
            let stat = statat(dir, name.as_str(), AtFlags::SYMLINK_NOFOLLOW)
                .map_err(std::io::Error::from)?;
            let kind = FileType::from_raw_mode(stat.st_mode);
            if kind == FileType::Directory {
                let sub = open_dir_nofollow(dir, name.as_str()).map_err(std::io::Error::from)?;
                walk(&sub, &child, claimed, out)?;
                continue;
            }
            // A non-directory standing where a shipped skill's parent belongs
            // was already reported as that seed's type change; do not list it
            // a second time as local-only.
            if claimed.contains(&child)
                || child
                    .strip_suffix(".keep")
                    .is_some_and(|base| claimed.contains(base))
                || claimed.iter().any(|c| c.starts_with(&format!("{child}/")))
            {
                continue;
            }
            if kind == FileType::Symlink {
                let t = link_target(dir, name.as_str())?;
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
    if let Some(root_fd) = &root_fd {
        walk(root_fd, "", &claimed, &mut report.local_only)?;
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
