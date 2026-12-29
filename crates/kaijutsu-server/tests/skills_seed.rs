//! Offline temp-dir coverage for `/config/skills` seeding, reseed and diff:
//! the CLI must install the shipped skill only when absent, preserve edits
//! without `--force`, report diffs without writing, and never follow a
//! symlink out of the skills tree.

use std::path::Path;
use std::process::{Command, Output};

use kaijutsu_kernel::vfs::VfsOps;

use crate::support;

const SKILL_REL: &str = "review-by-counterexample/SKILL.md";
const SKILL_CANONICAL: &str = "/config/skills/review-by-counterexample/SKILL.md";

fn server_bin() -> &'static str {
    env!("CARGO_BIN_EXE_kaijutsu-server")
}

fn expected_skill() -> String {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../assets/defaults/skills")
        .join(SKILL_REL);
    std::fs::read_to_string(&path)
        .unwrap_or_else(|e| panic!("shipped skill asset {}: {e}", path.display()))
}

fn run_err(args: &[&str]) -> (bool, String, String) {
    let out: Output = Command::new(server_bin()).args(args).output().expect("run kaijutsu-server");
    (
        out.status.success(),
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    )
}

fn skills_cmd(root: &Path, extra: &[&str]) -> (bool, String, String) {
    let mut args: Vec<String> = vec![
        "skills".into(),
        "reseed".into(),
        "--dir".into(),
        root.to_string_lossy().into_owned(),
    ];
    args.extend(extra.iter().map(|s| (*s).to_owned()));
    let refs: Vec<&str> = args.iter().map(String::as_str).collect();
    run_err(&refs)
}

#[test]
fn skills_reseed_installs_missing_preserves_edits_and_force_restores() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("skills");

    let (ok, stdout, stderr) = skills_cmd(&root, &[]);
    assert!(ok, "plain reseed of a fresh tree failed: {stderr}");
    let seeds = kaijutsu_kernel::seed_skills::seed_files();
    assert!(stdout.contains(&format!("{} written", seeds.len())), "{stdout}");
    let catalog = kaijutsu_kernel::skills::SkillCatalog::new(root.clone());
    let entries = catalog.list().expect("read the installed catalog");
    assert_eq!(entries.len(), seeds.len(), "{entries:?}");
    for (path, body) in &seeds {
        let rel = path.strip_prefix("/config/skills/").unwrap();
        let (name, _) = rel.split_once('/').unwrap();
        assert!(entries.iter().any(|entry| entry.name == name), "missing {name}: {entries:?}");
        assert_eq!(std::fs::read_to_string(root.join(rel)).unwrap(), *body, "{rel}");
    }
    let file = root.join(SKILL_REL);
    assert_eq!(std::fs::read_to_string(&file).unwrap(), expected_skill());
    assert!(std::fs::symlink_metadata(&file).unwrap().is_file());

    // An edit survives a plain reseed and is named as differing.
    std::fs::write(&file, "---\nname: review-by-counterexample\ndescription: edited\n---\n# edited\n").unwrap();
    let (ok, stdout, stderr) = skills_cmd(&root, &[]);
    assert!(ok, "plain reseed over an edit failed: {stderr}");
    assert!(stdout.contains(SKILL_REL) && stdout.contains("left alone"), "{stdout}");
    assert_eq!(std::fs::read_to_string(&file).unwrap(), "---\nname: review-by-counterexample\ndescription: edited\n---\n# edited\n");

    // A missing shipped file is restored even without force.
    std::fs::remove_file(&file).unwrap();
    let (ok, stdout, stderr) = skills_cmd(&root, &[]);
    assert!(ok, "plain reseed of a missing file failed: {stderr}");
    assert!(stdout.contains("1 written"), "{stdout}");
    assert_eq!(std::fs::read_to_string(&file).unwrap(), expected_skill());

    // Explicit force is the only mode that overwrites an edit.
    std::fs::write(&file, "edited\n").unwrap();
    let (ok, stdout, stderr) = skills_cmd(&root, &["--force"]);
    assert!(ok, "force reseed failed: {stderr}");
    assert!(stdout.contains("1 replaced"), "{stdout}");
    assert_eq!(std::fs::read_to_string(&file).unwrap(), expected_skill());

    // A second force run reports no churn.
    let (ok, stdout, stderr) = skills_cmd(&root, &["--force"]);
    assert!(ok, "idempotent force reseed failed: {stderr}");
    assert!(stdout.contains(&format!("{} unchanged", seeds.len())), "{stdout}");
}

#[test]
fn skills_diff_reports_edits_missing_and_local_only_without_writing() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("skills");
    let (ok, _, stderr) = skills_cmd(&root, &[]);
    assert!(ok, "initial reseed failed: {stderr}");

    let file = root.join(SKILL_REL);
    let edited = "---\nname: review-by-counterexample\ndescription: edited\n---\n# edited\n";
    std::fs::write(&file, edited).unwrap();
    let local = root.join("review-by-counterexample/notes.md");
    std::fs::write(&local, "mine\n").unwrap();
    let before_file = std::fs::read(&file).unwrap();
    let before_local = std::fs::read(&local).unwrap();

    let (ok, stdout, stderr) = skills_cmd(&root, &["--diff"]);
    assert!(ok, "diff failed: {stderr}");
    assert!(stdout.contains("skills diff:"), "{stdout}");
    assert!(stdout.contains("== differs (1)"), "{stdout}");
    assert!(stdout.contains(SKILL_REL), "{stdout}");
    assert!(stdout.contains("review-by-counterexample/notes.md"), "{stdout}");
    assert_eq!(std::fs::read(&file).unwrap(), before_file, "--diff must not write");
    assert_eq!(std::fs::read(&local).unwrap(), before_local, "--diff must not write");
    assert!(!stdout.contains("+++ b/installed/"));

    let (ok, _, stderr) = skills_cmd(&root, &["--diff", "--force"]);
    assert!(!ok, "diff + force must be refused: {stderr}");
    assert!(stderr.contains("cannot be used with"), "{stderr}");

    // Missing root: nothing created, every shipped path reported missing.
    let absent = tmp.path().join("absent");
    let (ok, stdout, stderr) = skills_cmd(&absent, &["--diff"]);
    assert!(ok, "diff of a missing root failed: {stderr}");
    assert!(stdout.contains("does not exist"), "{stdout}");
    assert!(!absent.exists(), "--diff must not create the skills root");
}

#[test]
fn skills_reseed_never_follows_symlinks_out_of_the_tree() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("skills");
    let outside = tmp.path().join("outside");
    std::fs::create_dir_all(&outside).unwrap();
    std::fs::write(outside.join("SKILL.md"), "outside sentinel\n").unwrap();
    std::fs::create_dir_all(&root).unwrap();
    std::os::unix::fs::symlink(&outside, root.join("review-by-counterexample")).unwrap();

    // Plain reseed leaves the link and the outside body alone.
    let (ok, stdout, stderr) = skills_cmd(&root, &[]);
    assert!(ok, "plain reseed over a symlink failed: {stderr}");
    assert!(stdout.contains("review-by-counterexample"), "{stdout}");
    assert_eq!(std::fs::read_to_string(outside.join("SKILL.md")).unwrap(), "outside sentinel\n");
    assert!(std::fs::symlink_metadata(root.join("review-by-counterexample")).unwrap().file_type().is_symlink());

    // Force replaces the link itself with a real directory and shipped file;
    // the outside sentinel stays untouched.
    let (ok, _, stderr) = skills_cmd(&root, &["--force"]);
    assert!(ok, "force reseed over a symlink failed: {stderr}");
    assert_eq!(std::fs::read_to_string(outside.join("SKILL.md")).unwrap(), "outside sentinel\n");
    let file = root.join(SKILL_REL);
    assert!(std::fs::symlink_metadata(&file).unwrap().is_file(), "the link must become a regular file");
    assert!(!std::fs::symlink_metadata(root.join("review-by-counterexample")).unwrap().file_type().is_symlink());
    assert_eq!(std::fs::read_to_string(&file).unwrap(), expected_skill());
}

#[test]
fn skills_root_symlink_is_refused_without_touching_target() {
    let tmp = tempfile::tempdir().unwrap();
    let outside = tmp.path().join("outside");
    std::fs::create_dir_all(&outside).unwrap();
    let root = tmp.path().join("skills");
    std::os::unix::fs::symlink(&outside, &root).unwrap();

    let (ok, stdout, stderr) = skills_cmd(&root, &["--force"]);
    assert!(!ok, "reseed must refuse a symlinked skills root: stdout={stdout} stderr={stderr}");
    assert!(std::fs::read_dir(&outside).unwrap().next().is_none(), "root link target must stay untouched");

    let (ok, stdout, stderr) = skills_cmd(&root, &["--diff"]);
    assert!(!ok, "diff must refuse a symlinked skills root: stdout={stdout} stderr={stderr}");
    assert!(std::fs::read_dir(&outside).unwrap().next().is_none(), "diff must not touch the root link target");
    assert!(std::fs::symlink_metadata(&root).unwrap().file_type().is_symlink(), "the link stays where it is");
}

#[test]
fn skills_dot_keep_sentinel_is_never_read_through_a_symlink() {
    // A symlinked skill directory cannot borrow a .keep sentinel from outside
    // the tree to suppress reseeding, and diff reports it only as a type change.
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("skills");
    let outside = tmp.path().join("outside");
    std::fs::create_dir_all(&outside).unwrap();
    std::fs::write(outside.join("SKILL.md"), "outside sentinel\n").unwrap();
    std::fs::write(outside.join("SKILL.md.keep"), "").unwrap();
    std::fs::create_dir_all(&root).unwrap();
    std::os::unix::fs::symlink(&outside, root.join("review-by-counterexample")).unwrap();

    let (ok, stdout, stderr) = skills_cmd(&root, &[]);
    assert!(ok, "plain reseed over symlinked skill dir failed: {stderr}");
    assert!(stdout.contains("review-by-counterexample"), "{stdout}");
    assert!(!stdout.contains("have a .keep file"), "must not read .keep through the symlinked parent: {stdout}");
    assert_eq!(std::fs::read_to_string(outside.join("SKILL.md")).unwrap(), "outside sentinel\n");

    let (ok, stdout, stderr) = skills_cmd(&root, &["--diff"]);
    assert!(ok, "diff of symlinked skill dir failed: {stderr}");
    assert!(stdout.contains("parent review-by-counterexample/ is a symlink"), "{stdout}");
    assert!(!stdout.contains("== local-only"), "symlink parent must not also be local-only: {stdout}");

    let (ok, stdout, stderr) = skills_cmd(&root, &["--force"]);
    assert!(ok, "force reseed over symlinked skill dir failed: {stderr}");
    assert!(!stdout.contains("have a .keep file"), "outside sentinel must not keep the link: {stdout}");
    assert_eq!(std::fs::read_to_string(outside.join("SKILL.md")).unwrap(), "outside sentinel\n");
    let file = root.join(SKILL_REL);
    assert!(std::fs::symlink_metadata(&file).unwrap().is_file());
    assert_eq!(std::fs::read_to_string(&file).unwrap(), expected_skill());

    // A sentinel that is itself a symlink inside the real skill directory is
    // an existence marker only and is never followed.
    let sentinel_target = tmp.path().join("sentinel-target");
    std::fs::write(&sentinel_target, "keep marker target\n").unwrap();
    std::fs::write(&file, "edited\n").unwrap();
    std::os::unix::fs::symlink(&sentinel_target, root.join("review-by-counterexample/SKILL.md.keep")).unwrap();
    let (ok, stdout, stderr) = skills_cmd(&root, &["--force"]);
    assert!(ok, "force reseed with sentinel symlink failed: {stderr}");
    assert!(stdout.contains("have a .keep file"), "{stdout}");
    assert_eq!(std::fs::read_to_string(&file).unwrap(), "edited\n", "sentinel keeps the edit");
    assert_eq!(std::fs::read_to_string(&sentinel_target).unwrap(), "keep marker target\n");
}

#[tokio::test]
async fn skills_mount_boot_seeds_and_reads_the_default_catalog() {
    let config_root = tempfile::tempdir().unwrap();
    let data = tempfile::tempdir().unwrap();
    let mounts = kaijutsu_server::config_mounts::ConfigMounts::new(config_root.path());
    support::init_root(data.path(), "tester");
    support::seed_root_authority(&mounts, "tester");
    let shared = kaijutsu_server::rpc::create_shared_kernel(None, &mounts, Some(data.path()), &[], &[])
        .await
        .expect("kernel boots with a fresh config root");
    let vfs = shared.kernel.vfs();
    let listed = vfs.readdir(Path::new("/config/skills")).await
        .expect("/config/skills must be mounted at boot");
    assert!(listed.iter().any(|e| e.name == "review-by-counterexample"), "{listed:?}");
    let via_vfs = vfs.read_all(Path::new(SKILL_CANONICAL)).await
        .expect("the shipped skill reads through the VFS");
    assert_eq!(String::from_utf8(via_vfs).unwrap(), expected_skill());
    let host = mounts
        .host_dir("/config/skills")
        .join(SKILL_REL);
    assert_eq!(std::fs::read_to_string(&host).unwrap(), expected_skill());
}

#[tokio::test]
async fn skills_tree_can_be_declared_at_another_host_directory() {
    let config_root = tempfile::tempdir().unwrap();
    let elsewhere = tempfile::tempdir().unwrap();
    let data = tempfile::tempdir().unwrap();
    let mut mounts = kaijutsu_server::config_mounts::ConfigMounts::new(config_root.path());
    mounts.set("/config/skills", elsewhere.path()).unwrap_or_else(|e| panic!("declare /config/skills: {e}"));
    support::init_root(data.path(), "tester");
    support::seed_root_authority(&mounts, "tester");
    let shared = kaijutsu_server::rpc::create_shared_kernel(None, &mounts, Some(data.path()), &[], &[])
        .await
        .expect("kernel boots with a declared skills tree");
    let via_vfs = shared.kernel.vfs().read_all(Path::new(SKILL_CANONICAL)).await
        .expect("declared skills tree reads through the VFS");
    assert_eq!(String::from_utf8(via_vfs).unwrap(), expected_skill());
    assert!(elsewhere.path().join(SKILL_REL).is_file(), "seed went to the declared directory");
    assert!(!config_root.path().join("skills").exists(), "default location untouched");
}
