//! Embedded default character authority templates (`assets/defaults/authority/`).
//!
//! These templates live outside `assets/defaults/rc/` so `kaijutsu-server rc reseed`
//! never embeds or overwrites host-only `<config-root>/rc/<character>/authority.toml`
//! files.

use std::io;
use std::path::Path;

use include_dir::{include_dir, Dir};

static AUTHORITY_TEMPLATES: Dir<'static> =
    include_dir!("$CARGO_MANIFEST_DIR/../../assets/defaults/authority");

/// The shipped authority template for `name` (for example `"actor"`, `"person"`,
/// `"collaborator"`, or `"mcp"`), if one exists.
pub fn authority_template(name: &str) -> Option<&'static str> {
    if name.is_empty() || name.contains('/') || name.contains('\\') || name == "." || name == ".." {
        return None;
    }
    AUTHORITY_TEMPLATES
        .get_file(format!("{name}.toml"))
        .and_then(|file| file.contents_utf8())
}

/// Every embedded `(name, toml_body)` authority template, sorted by name.
pub fn authority_templates() -> Vec<(&'static str, &'static str)> {
    let mut out = Vec::new();
    for file in AUTHORITY_TEMPLATES.files() {
        let Some(stem) = file.path().file_stem().and_then(|s| s.to_str()) else {
            continue;
        };
        if file.path().extension().and_then(|s| s.to_str()) != Some("toml") {
            continue;
        }
        let body = file
            .contents_utf8()
            .expect("embedded authority template must be valid UTF-8");
        out.push((stem, body));
    }
    out.sort_by_key(|(name, _)| *name);
    out
}

/// Write `<rc_root>/<character>/authority.toml` with `body` only if it does not
/// already exist. Refuses symlinked path components below `rc_root` and creates
/// missing character directories along the way. Returns `Ok(true)` if the file
/// was created, `Ok(false)` if it already existed.
pub fn write_authority_file_if_absent(
    rc_root: &Path,
    character: &str,
    body: &str,
) -> io::Result<bool> {
    use rustix::fs::{mkdirat, open, openat, Mode, OFlags};
    use rustix::io::Errno;
    use std::io::Write;

    if character.is_empty()
        || character.contains('\\')
        || character.split('/').any(|seg| matches!(seg, "" | "." | ".."))
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("character name '{character}' maps to no authority file"),
        ));
    }

    std::fs::create_dir_all(rc_root)?;
    let dir_flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    let mut dir = open(rc_root, OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC, Mode::empty())
        .map_err(io::Error::from)?;
    for segment in character.split('/') {
        match mkdirat(&dir, segment, Mode::from_raw_mode(0o755)) {
            Ok(()) | Err(Errno::EXIST) => {}
            Err(e) => return Err(io::Error::from(e)),
        }
        dir = openat(&dir, segment, dir_flags, Mode::empty()).map_err(|e| match e {
            Errno::LOOP | Errno::NOTDIR => io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("'{segment}' is not a real directory (symlinks are refused)"),
            ),
            other => io::Error::from(other),
        })?;
    }

    // Refuse symlinks at the final component (`O_CREAT|O_EXCL|O_NOFOLLOW`
    // reports EEXIST on Linux for symlinks, hiding the difference from a real
    // regular file).
    use rustix::fs::{linkat, statat, unlinkat, AtFlags, FileType};
    match statat(&dir, crate::authority::AUTHORITY_FILE, AtFlags::SYMLINK_NOFOLLOW) {
        Ok(st) if FileType::from_raw_mode(st.st_mode) == FileType::Symlink => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("{} is a symlink; refusing to write through it", crate::authority::AUTHORITY_FILE),
            ));
        }
        Ok(_) => return Ok(false),
        Err(Errno::NOENT) => {}
        Err(e) => return Err(io::Error::from(e)),
    }

    // Write atomically via a temp file + fsync + linkat so a partial write can
    // never leave a truncated authority.toml behind, and linkat fails with
    // EEXIST if anything raced into place.
    let tmp_name = format!(
        ".authority.toml.tmp.{}.{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    );
    let flags = OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    let fd = openat(&dir, &tmp_name, flags, Mode::from_raw_mode(0o644)).map_err(io::Error::from)?;
    let write_res = (|| -> io::Result<()> {
        let mut file = std::fs::File::from(fd);
        file.write_all(body.as_bytes())?;
        file.sync_all()
    })();
    if let Err(e) = write_res {
        let _ = unlinkat(&dir, &tmp_name, AtFlags::empty());
        return Err(e);
    }
    let linked = linkat(&dir, &tmp_name, &dir, crate::authority::AUTHORITY_FILE, AtFlags::empty());
    let _ = unlinkat(&dir, &tmp_name, AtFlags::empty());
    match linked {
        Ok(()) => Ok(true),
        Err(Errno::EXIST) => match statat(&dir, crate::authority::AUTHORITY_FILE, AtFlags::SYMLINK_NOFOLLOW) {
            Ok(st) if FileType::from_raw_mode(st.st_mode) == FileType::Symlink => Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("{} is a symlink; refusing to write through it", crate::authority::AUTHORITY_FILE),
            )),
            _ => Ok(false),
        },
        Err(e) => Err(io::Error::from(e)),
    }
}

/// Seed missing `authority.toml` templates for every shipped character, plus
/// `collaborator`, `mcp`, and optionally `<root_name>` (from `person.toml`).
/// Existing files are left untouched. Returns the number of files written.
pub fn seed_shipped_authority_files(
    rc_root: &Path,
    root_name: Option<&str>,
) -> io::Result<usize> {
    let mut written = 0usize;
    for (name, body) in authority_templates() {
        if write_authority_file_if_absent(rc_root, name, body)? {
            written += 1;
        }
    }
    if let Some(root) = root_name
        && let Some(person_body) = authority_template("person")
        && write_authority_file_if_absent(rc_root, root, person_body)?
    {
        written += 1;
    }
    Ok(written)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_shipped_character_plus_reserved_roles_has_a_valid_template() {
        let mut expected: Vec<&str> = crate::seed_scripts::shipped_characters();
        expected.extend(["collaborator", "mcp", "person"]);
        expected.sort_unstable();
        expected.dedup();
        for name in expected {
            let body = authority_template(name)
                .unwrap_or_else(|| panic!("missing assets/defaults/authority/{name}.toml"));
            crate::authority::parse(body)
                .unwrap_or_else(|e| panic!("invalid template {name}.toml: {}", e.detail));
        }
        // rc reseed must never include authority.toml
        for (path, _) in crate::seed_scripts::seed_files() {
            assert!(
                !path.ends_with("/authority.toml"),
                "rc seed must never embed authority.toml: {path}"
            );
        }
    }

    #[test]
    fn write_authority_file_if_absent_does_not_overwrite_or_follow_symlinks() {
        let root = tempfile::tempdir().unwrap();
        assert!(write_authority_file_if_absent(root.path(), "coder", "version = 1\n[native]\ngrants = []\n").unwrap());
        assert!(!write_authority_file_if_absent(root.path(), "coder", "version = 1\n[native]\ngrants = [\"*\"]\n").unwrap());
        let text = std::fs::read_to_string(root.path().join("coder/authority.toml")).unwrap();
        assert_eq!(text, "version = 1\n[native]\ngrants = []\n");

        let outside = tempfile::tempdir().unwrap();
        std::os::unix::fs::symlink(outside.path(), root.path().join("link")).unwrap();
        assert!(write_authority_file_if_absent(root.path(), "link", "version = 1\n").is_err());

        // A symlink at the final authority.toml file must be refused, not treated as already existing.
        let target = outside.path().join("target.toml");
        std::fs::write(&target, "version = 1\n[native]\ngrants = []\n").unwrap();
        std::fs::create_dir_all(root.path().join("symfile")).unwrap();
        std::os::unix::fs::symlink(&target, root.path().join("symfile/authority.toml")).unwrap();
        assert!(
            write_authority_file_if_absent(root.path(), "symfile", "version = 1\n[native]\ngrants = []\n").is_err(),
            "symlinked authority.toml must be refused"
        );
    }
}
