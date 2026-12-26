//! `kaijutsu-server rc reseed --diff` through the real binary: it must print
//! the installed-vs-shipped differences and leave the tree byte for byte alone.

use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::process::Command;

/// Every entry with kind, mode, size, mtime, content or link target.
fn snapshot(root: &Path) -> Vec<String> {
    fn walk(root: &Path, rel: &str, out: &mut Vec<String>) {
        let mut names: Vec<String> = std::fs::read_dir(root.join(rel))
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        for n in names {
            let child = if rel.is_empty() { n } else { format!("{rel}/{n}") };
            let m = std::fs::symlink_metadata(root.join(&child)).unwrap();
            let body = if m.file_type().is_symlink() {
                std::fs::read_link(root.join(&child)).unwrap().to_string_lossy().into_owned()
            } else if m.is_file() {
                format!("{:?}", std::fs::read(root.join(&child)).unwrap())
            } else {
                String::new()
            };
            out.push(format!("{child}|{}|{}|{}.{}|{body}", m.mode(), m.size(), m.mtime(), m.mtime_nsec()));
            if m.is_dir() {
                walk(root, &child, out);
            }
        }
    }
    let mut out = Vec::new();
    walk(root, "", &mut out);
    out
}

fn server(args: &[&str]) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_kaijutsu-server")).args(args).output().unwrap()
}

#[test]
fn rc_reseed_diff_reads_a_customized_tree_and_writes_nothing() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("rc");
    let dir = root.to_str().unwrap();
    assert!(server(&["rc", "reseed", "--dir", dir]).status.success());
    std::fs::write(root.join("actor/create/S99-mine.kai"), "echo hi\n").unwrap();
    std::fs::remove_file(root.join("actor/create/S20-cache.kai")).unwrap();
    std::fs::write(root.join("actor/create/S20-cache.kai"), "mine\n").unwrap();
    std::fs::create_dir_all(root.join("director/create")).unwrap();
    std::fs::write(root.join("director/create/S10-old.kai"), "echo old\n").unwrap();
    let edited = std::fs::read_dir(root.join("supervisor/create")).unwrap().map(|e| e.unwrap().path())
        .find(|p| std::fs::symlink_metadata(p).unwrap().is_file()).unwrap();
    std::fs::write(&edited, "edited\n").unwrap();
    std::fs::create_dir_all(root.join("claude")).unwrap();
    std::fs::write(root.join("claude/authority.toml"), "exec = 'GRANT-MARKER'\n").unwrap();
    let before = snapshot(&root);

    let out = server(&["rc", "reseed", "--diff", "--dir", dir]);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let text = String::from_utf8(out.stdout).unwrap();
    assert!(text.contains("does not show which side changed"), "{text}");
    assert!(text.contains("== differs (1)"), "{text}");
    assert!(text.contains("--- a/installed/supervisor/create/"), "{text}");
    assert!(text.contains("== type or symlink changes (1)"), "{text}");
    assert!(text.contains("director/create/S10-old.kai"), "{text}");
    assert!(text.contains("actor/create/S99-mine.kai"), "{text}");
    assert!(text.contains("claude/authority.toml (present)"), "{text}");
    assert!(!text.contains("GRANT-MARKER"), "authority contents leaked: {text}");
    assert_eq!(before, snapshot(&root), "--diff must not change the tree");

    // A root that does not exist stays absent.
    let absent = tmp.path().join("absent");
    let out = server(&["rc", "reseed", "--diff", "--dir", absent.to_str().unwrap()]);
    assert!(out.status.success());
    assert!(String::from_utf8_lossy(&out.stdout).contains("does not exist"));
    assert!(!absent.exists());
}

#[test]
fn client_placement_tomls_seed_fresh_and_reseed_preserves_local_choices() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("rc");
    kaijutsu_kernel::seed_scripts::ensure_rc_seed_files(&root).unwrap();
    for name in ["claude", "gemini"] {
        let path = root.join(name).join("rc.toml");
        let contents = std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("fresh {name}/rc.toml: {e}"));
        let manifest: toml::Value = toml::from_str(&contents).unwrap();
        assert_eq!(manifest["sessions"]["placement"].as_str(), Some("client"), "{name}");
        // The absence of a [sessions] table deliberately keeps kernel placement.
        std::fs::write(path, "# Local override: use kernel placement for sessions.\n").unwrap();
    }

    let out = server(&["rc", "reseed", "--dir", root.to_str().unwrap()]);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    for name in ["claude", "gemini"] {
        let contents = std::fs::read_to_string(root.join(name).join("rc.toml")).unwrap();
        assert_eq!(contents, "# Local override: use kernel placement for sessions.\n", "{name}");
    }
}

#[test]
fn rc_reseed_diff_with_force_is_refused() {
    let tmp = tempfile::tempdir().unwrap();
    let out = server(&["rc", "reseed", "--diff", "--force", "--dir", tmp.path().to_str().unwrap()]);
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("cannot be used with"), "{}", String::from_utf8_lossy(&out.stderr));
    assert_eq!(std::fs::read_dir(tmp.path()).unwrap().count(), 0);
}
