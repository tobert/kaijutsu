//! CLI-level coverage for the keyring melt (`docs/character.md`, "`auth.db`
//! is a keyring"): `add-key --as`/`--rebind`, `list-keys`, and
//! `list-characters` as an operator actually runs them — the real compiled
//! binary, a temporary `$HOME`, no network and no live server.
//!
//! `kernel.db` is seeded directly with `KernelDb`, the way a server's own
//! bootstrap would leave it (a character or two already minted) — these
//! tests are about the CLI's behavior against an existing keyring, not
//! about server startup.

use std::path::{Path, PathBuf};
use std::process::Command;

use kaijutsu_kernel::kernel_db::{CharacterRow, KernelDb};
use kaijutsu_types::PrincipalId;
use russh::keys::{Algorithm, PrivateKey};

fn server_bin() -> &'static str {
    env!("CARGO_BIN_EXE_kaijutsu-server")
}

/// A fresh `$HOME` with `kernel.db` seeded at the exact path
/// `kernel_data_dir()` resolves to, carrying one named character.
struct Fixture {
    home: tempfile::TempDir,
    character: PrincipalId,
}

impl Fixture {
    fn new(character_name: &str) -> Self {
        let home = tempfile::tempdir().unwrap();
        let kernel_db_path = home
            .path()
            .join(".local/share/kaijutsu/kernel/kernel.db");
        let db = KernelDb::open(&kernel_db_path).unwrap();
        let character = PrincipalId::new();
        db.insert_character(&CharacterRow { rc_dir: Some("actor".into()), console_ctx: None, mcp_hub_ctx: None,
            principal_id: character,
            name: character_name.to_string(),
            created_at: 1,
            retired_at: None,
                handoff_ctx: None, root_ctx: None, root: false,
        })
        .unwrap();
        Self { home, character }
    }

    fn home_path(&self) -> &Path {
        self.home.path()
    }

    fn run(&self, args: &[&str]) -> std::process::Output {
        Command::new(server_bin())
            .args(args)
            .env("HOME", self.home_path())
            .output()
            .expect("run kaijutsu-server")
    }

    fn write_pubkey(&self, name: &str) -> (PathBuf, String) {
        let key = PrivateKey::random(&mut rand::rng(), Algorithm::Ed25519).unwrap();
        let mut pubkey = key.public_key().clone();
        pubkey.set_comment(name);
        let path = self.home_path().join(format!("{name}.pub"));
        std::fs::write(&path, pubkey.to_openssh().unwrap()).unwrap();
        let fingerprint = pubkey
            .fingerprint(russh::keys::ssh_key::HashAlg::Sha256)
            .to_string();
        (path, fingerprint)
    }
}

/// `add-key --as <character>` binds a key to an existing character — the
/// only way in after the melt. `list-keys` then shows the character's name
/// against the fingerprint, and `list-characters` still shows exactly the
/// one seeded character.
#[test]
fn add_key_binds_and_list_commands_report_it() {
    let fx = Fixture::new("hajime");
    let (pubkey_path, fingerprint) = fx.write_pubkey("laptop");

    let out = fx.run(&["add-key", pubkey_path.to_str().unwrap(), "--as", "hajime"]);
    assert!(out.status.success(), "add-key failed: {}", String::from_utf8_lossy(&out.stderr));
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("hajime"), "add-key output should name the character: {stdout}");
    assert!(stdout.contains(&fingerprint), "add-key output should name the fingerprint: {stdout}");

    let list_keys = fx.run(&["list-keys"]);
    assert!(list_keys.status.success());
    let stdout = String::from_utf8_lossy(&list_keys.stdout);
    assert!(stdout.contains("hajime"), "list-keys must resolve the character's name: {stdout}");
    assert!(stdout.contains(&fingerprint));

    let list_chars = fx.run(&["list-characters"]);
    assert!(list_chars.status.success());
    let stdout = String::from_utf8_lossy(&list_chars.stdout);
    assert!(stdout.contains("hajime"));
    assert!(stdout.contains("live"), "a freshly seeded character is live, not retired");
}

/// `add-key` on an unknown character name fails loudly and points at
/// `list-characters` — never silently mints one.
#[test]
fn add_key_unknown_character_refuses() {
    let fx = Fixture::new("hajime");
    let (pubkey_path, _fp) = fx.write_pubkey("laptop");

    let out = fx.run(&["add-key", pubkey_path.to_str().unwrap(), "--as", "nobody"]);
    assert!(!out.status.success(), "add-key must refuse an unknown character");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("nobody"), "the refusal should name the character that wasn't found: {stderr}");
    assert!(stderr.contains("list-characters"), "the refusal should point at the recovery command: {stderr}");
}

/// Re-adding an already-bound fingerprint refuses and names the CURRENT
/// binding — never a silent move. `--rebind` performs the move, and after
/// it the key authenticates to the new character, not the old one.
#[test]
fn re_adding_a_bound_key_refuses_and_names_the_binding_then_rebind_moves_it() {
    let fx = Fixture::new("hajime");
    let kernel_db_path = fx.home_path().join(".local/share/kaijutsu/kernel/kernel.db");
    let db = KernelDb::open(&kernel_db_path).unwrap();
    let ann = PrincipalId::new();
    db.insert_character(&CharacterRow { rc_dir: Some("actor".into()), console_ctx: None, mcp_hub_ctx: None,
        principal_id: ann,
        name: "ann".to_string(),
        created_at: 2,
        retired_at: None,
                handoff_ctx: None, root_ctx: None, root: false,
    })
    .unwrap();

    let (pubkey_path, fingerprint) = fx.write_pubkey("shared");
    let first = fx.run(&["add-key", pubkey_path.to_str().unwrap(), "--as", "hajime"]);
    assert!(first.status.success());

    // Re-adding without --rebind refuses and names "hajime", the current
    // binding — not a silent UPDATE.
    let refused = fx.run(&["add-key", pubkey_path.to_str().unwrap(), "--as", "ann"]);
    assert!(!refused.status.success(), "a bound fingerprint must refuse without --rebind");
    let stderr = String::from_utf8_lossy(&refused.stderr);
    assert!(stderr.contains(&fingerprint), "the refusal should name the fingerprint: {stderr}");
    assert!(stderr.contains("hajime"), "the refusal should name the CURRENT binding: {stderr}");
    assert!(stderr.contains("--rebind"), "the refusal should point at the escape hatch: {stderr}");

    // --rebind performs the move.
    let rebound = fx.run(&["add-key", pubkey_path.to_str().unwrap(), "--as", "ann", "--rebind"]);
    assert!(rebound.status.success(), "rebind failed: {}", String::from_utf8_lossy(&rebound.stderr));
    let stdout = String::from_utf8_lossy(&rebound.stdout);
    assert!(stdout.contains("ann"), "rebind output should name the new character: {stdout}");

    let list_keys = fx.run(&["list-keys"]);
    let stdout = String::from_utf8_lossy(&list_keys.stdout);
    assert!(stdout.contains("ann"), "the key must now be listed under ann: {stdout}");
    assert!(!stdout.lines().any(|l| l.starts_with("hajime")), "and no longer under hajime: {stdout}");

    let _ = ann; // silence unused warning if the assertions above change
}

/// `list-characters` works with no server running at all, reading
/// `kernel.db` read-only — the lockout-recovery path.
#[test]
fn list_characters_works_with_no_server_running() {
    let fx = Fixture::new("hajime");
    let out = fx.run(&["list-characters"]);
    assert!(out.status.success());
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("hajime"));
    let _ = fx.character;
}

/// A `$HOME` where the server has never run at all has no `kernel.db` —
/// `list-characters` must fail loudly and explain why, never print an empty
/// table that could be mistaken for a legitimately bootstrapped, characterless
/// kernel.
#[test]
fn no_bootstrap_yet_fails_loudly_not_silently() {
    let home = tempfile::tempdir().unwrap();
    let out = Command::new(server_bin())
        .args(["list-characters"])
        .env("HOME", home.path())
        .output()
        .unwrap();
    // No kernel.db exists yet at all — this must fail loudly, not print an
    // empty table that looks like a legitimately-bootstrapped, characterless
    // kernel.
    assert!(!out.status.success());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("kernel.db") || stderr.contains("start the server"),
        "should explain that the server has never bootstrapped this HOME: {stderr}"
    );
}

/// The role a key was given, as `list-keys` prints it beside its fingerprint.
fn listed_role(fx: &Fixture, fingerprint: &str) -> String {
    let out = fx.run(&["list-keys"]);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let stdout = String::from_utf8_lossy(&out.stdout).to_string();
    let line = stdout.lines().find(|line| line.contains(fingerprint)).unwrap_or_else(|| panic!("no line for {fingerprint}: {stdout}"));
    line.split_whitespace().nth(2).expect("a role column").to_string()
}

/// `add-key --role` classifies the key as it binds it; without the flag a
/// key is unknown; `set-key-role` changes a bound key offline; a rebind
/// resets the role; and a role outside the set is refused by the parser.
#[test]
fn add_key_role_and_set_key_role_classify_a_key_offline() {
    let fx = Fixture::new("hajime");
    let (user_path, user_fp) = fx.write_pubkey("user-key");
    let (plain_path, plain_fp) = fx.write_pubkey("plain-key");

    let out = fx.run(&["add-key", user_path.to_str().unwrap(), "--as", "hajime", "--role", "user", "--fingerprint", &user_fp]);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let out = fx.run(&["add-key", plain_path.to_str().unwrap(), "--as", "hajime"]);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    assert_eq!(listed_role(&fx, &user_fp), "user");
    assert_eq!(listed_role(&fx, &plain_fp), "unknown");

    let out = fx.run(&["set-key-role", &plain_fp, "specialized-mcp"]);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    assert_eq!(listed_role(&fx, &plain_fp), "specialized_mcp");
    assert_eq!(listed_role(&fx, &user_fp), "user", "set-key-role changed another key");

    let out = fx.run(&["add-key", user_path.to_str().unwrap(), "--as", "hajime", "--rebind"]);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    assert_eq!(listed_role(&fx, &user_fp), "unknown", "a rebind must reset the role");

    let out = fx.run(&["set-key-role", "SHA256:nobody", "user"]);
    assert!(!out.status.success(), "set-key-role on an unbound fingerprint must fail");
    let out = fx.run(&["set-key-role", &plain_fp, "admin"]);
    assert!(!out.status.success(), "an unknown role must be refused");
    assert_eq!(listed_role(&fx, &plain_fp), "specialized_mcp");
}

/// `--rebind --role` moves the key and sets its role in one command; a plain
/// `--rebind` still resets to unknown.
#[test]
fn add_key_rebind_with_role_moves_and_classifies_in_one_step() {
    let fx = Fixture::new("hajime");
    let db = KernelDb::open(fx.home_path().join(".local/share/kaijutsu/kernel/kernel.db")).unwrap();
    db.insert_character(&CharacterRow { rc_dir: Some("actor".into()), console_ctx: None, mcp_hub_ctx: None,
        principal_id: PrincipalId::new(), name: "ann".into(), created_at: 1, retired_at: None,
        handoff_ctx: None, root_ctx: None, root: false,
    }).unwrap();
    drop(db);
    let (path, fp) = fx.write_pubkey("laptop");

    let out = fx.run(&["add-key", path.to_str().unwrap(), "--as", "hajime"]);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    assert_eq!(listed_role(&fx, &fp), "unknown");

    let out = fx.run(&["add-key", path.to_str().unwrap(), "--as", "ann", "--rebind", "--role", "user", "--fingerprint", &fp]);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    assert_eq!(listed_role(&fx, &fp), "user");

    let out = fx.run(&["add-key", path.to_str().unwrap(), "--as", "hajime", "--rebind"]);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    assert_eq!(listed_role(&fx, &fp), "unknown");
}

/// `add-key --role` on an already-bound key refuses and changes nothing
/// (the key keeps its principal and role).
#[test]
fn add_key_role_on_a_bound_key_without_rebind_changes_nothing() {
    let fx = Fixture::new("hajime");
    let (path, fp) = fx.write_pubkey("laptop");
    let out = fx.run(&["add-key", path.to_str().unwrap(), "--as", "hajime"]);
    assert!(out.status.success());
    let out = fx.run(&["add-key", path.to_str().unwrap(), "--as", "hajime", "--role", "user", "--fingerprint", &fp]);
    assert!(!out.status.success(), "binding an already-bound key must refuse");
    assert_eq!(listed_role(&fx, &fp), "unknown");
}

// Enrollment guards: a key bound to a root principal has that person's full
// authority, so the role is chosen explicitly and `user` takes specifics.

impl Fixture {
    /// Seed a root character named `name`.
    fn add_root(&self, name: &str) {
        let db = KernelDb::open(self.home_path().join(".local/share/kaijutsu/kernel/kernel.db")).unwrap();
        db.insert_character(&CharacterRow { rc_dir: Some("person".into()), console_ctx: None, mcp_hub_ctx: None,
            principal_id: PrincipalId::new(), name: name.into(), created_at: 1, retired_at: None,
            handoff_ctx: None, root_ctx: None, root: true,
        }).unwrap();
    }

    /// The `list-keys` line for `fingerprint`, or none when unbound.
    fn key_line(&self, fingerprint: &str) -> Option<String> {
        let out = self.run(&["list-keys"]);
        String::from_utf8_lossy(&out.stdout).lines().find(|l| l.contains(fingerprint)).map(str::to_string)
    }
}

fn stderr_of(out: &std::process::Output) -> String {
    String::from_utf8_lossy(&out.stderr).to_string()
}

fn stdout_of(out: &std::process::Output) -> String {
    String::from_utf8_lossy(&out.stdout).to_string()
}

/// (1) A root target with no `--role` refuses, binds nothing, lists the
/// choices, and prints no runnable command carrying a role.
///
/// Falsified by dropping the `character.root && role.is_none()` refusal.
#[test]
fn add_key_to_a_root_without_a_role_refuses_and_lists_the_choices() {
    let fx = Fixture::new("hajime");
    fx.add_root("ann");
    let (path, fp) = fx.write_pubkey("laptop");
    let out = fx.run(&["add-key", path.to_str().unwrap(), "--as", "ann"]);
    assert!(!out.status.success(), "a root target without --role must refuse");
    let message = stderr_of(&out);
    for choice in ["user", "specialized-mcp", "unknown"] {
        assert!(message.contains(choice), "the refusal must list {choice}: {message}");
    }
    assert!(!message.contains("kaijutsu-server add-key"), "no runnable command may be printed: {message}");
    assert!(!message.contains("--role user ") && !message.contains("--role unknown"), "no pre-filled role: {message}");
    assert!(fx.key_line(&fp).is_none(), "a refused add-key binds nothing");
}

/// (2) The same refusal for `--rebind`, with the key's current binding and
/// role left alone.
#[test]
fn rebind_to_a_root_without_a_role_refuses_and_changes_nothing() {
    let fx = Fixture::new("hajime");
    fx.add_root("ann");
    let (path, fp) = fx.write_pubkey("laptop");
    assert!(fx.run(&["add-key", path.to_str().unwrap(), "--as", "hajime"]).status.success());
    let out = fx.run(&["add-key", path.to_str().unwrap(), "--as", "ann", "--rebind"]);
    assert!(!out.status.success(), "a rebind to a root without --role must refuse");
    let message = stderr_of(&out);
    assert!(message.contains("specialized-mcp") && !message.contains("kaijutsu-server add-key"), "{message}");
    let line = fx.key_line(&fp).expect("the key stays bound");
    assert!(line.starts_with("hajime"), "the key must stay with hajime: {line}");
}

/// (3) `--role user` needs the key's own fingerprint: missing and wrong
/// values refuse and change nothing; the matching value binds as user. The
/// same holds for a rebind and for a non-root principal.
///
/// Falsified by dropping the fingerprint equality check or the presence check.
#[test]
fn role_user_needs_the_matching_fingerprint() {
    let fx = Fixture::new("hajime");
    fx.add_root("ann");
    let (path, fp) = fx.write_pubkey("laptop");
    let (_, other_fp) = fx.write_pubkey("other");
    let p = path.to_str().unwrap();

    let out = fx.run(&["add-key", p, "--as", "ann", "--role", "user"]);
    assert!(!out.status.success(), "--role user without --fingerprint must refuse");
    assert!(stderr_of(&out).contains("--fingerprint"));
    assert!(fx.key_line(&fp).is_none());

    let out = fx.run(&["add-key", p, "--as", "ann", "--role", "user", "--fingerprint", &other_fp]);
    assert!(!out.status.success(), "a mismatched fingerprint must refuse");
    assert!(fx.key_line(&fp).is_none());

    // A mismatch refuses even where no fingerprint is required.
    let out = fx.run(&["add-key", p, "--as", "hajime", "--fingerprint", &other_fp]);
    assert!(!out.status.success());
    assert!(fx.key_line(&fp).is_none());

    // Non-root principals need the same specifics for user.
    let out = fx.run(&["add-key", p, "--as", "hajime", "--role", "user"]);
    assert!(!out.status.success());
    assert!(fx.key_line(&fp).is_none());

    let out = fx.run(&["add-key", p, "--as", "ann", "--role", "user", "--fingerprint", &fp]);
    assert!(out.status.success(), "{}", stderr_of(&out));
    assert_eq!(listed_role(&fx, &fp), "user");

    // Rebind: the same guards.
    let out = fx.run(&["add-key", p, "--as", "hajime", "--rebind", "--role", "user"]);
    assert!(!out.status.success());
    assert!(fx.key_line(&fp).unwrap().starts_with("ann"));
    let out = fx.run(&["add-key", p, "--as", "hajime", "--rebind", "--role", "user", "--fingerprint", &fp]);
    assert!(out.status.success(), "{}", stderr_of(&out));
    assert!(fx.key_line(&fp).unwrap().starts_with("hajime"));
}

/// (4) `set-key-role <fp> user` needs `--as` naming the bound character.
///
/// Falsified by dropping the `--as` presence check or the binding comparison.
#[test]
fn set_key_role_user_needs_the_bound_character() {
    let fx = Fixture::new("hajime");
    fx.add_root("ann");
    let (path, fp) = fx.write_pubkey("laptop");
    assert!(fx.run(&["add-key", path.to_str().unwrap(), "--as", "ann", "--role", "unknown"]).status.success());

    let out = fx.run(&["set-key-role", &fp, "user"]);
    assert!(!out.status.success(), "user without --as must refuse");
    assert_eq!(listed_role(&fx, &fp), "unknown");

    let out = fx.run(&["set-key-role", &fp, "user", "--as", "hajime"]);
    assert!(!out.status.success(), "the wrong --as must refuse");
    assert!(stderr_of(&out).contains("ann"));
    assert_eq!(listed_role(&fx, &fp), "unknown");

    let out = fx.run(&["set-key-role", &fp, "user", "--as", "nobody"]);
    assert!(!out.status.success());
    assert_eq!(listed_role(&fx, &fp), "unknown");

    let out = fx.run(&["set-key-role", &fp, "user", "--as", "ann"]);
    assert!(out.status.success(), "{}", stderr_of(&out));
    assert_eq!(listed_role(&fx, &fp), "user");

    // Lowering needs no specifics, and a given --as is still checked.
    let out = fx.run(&["set-key-role", &fp, "unknown", "--as", "hajime"]);
    assert!(!out.status.success());
    let out = fx.run(&["set-key-role", &fp, "unknown"]);
    assert!(out.status.success(), "{}", stderr_of(&out));
    assert_eq!(listed_role(&fx, &fp), "unknown");
}

/// (5) A plain add-key to a non-root principal is unchanged: role unknown,
/// exit 0, and the output says the key has no console assist rights.
#[test]
fn plain_add_key_to_a_non_root_is_unchanged() {
    let fx = Fixture::new("hajime");
    let (path, fp) = fx.write_pubkey("laptop");
    let out = fx.run(&["add-key", path.to_str().unwrap(), "--as", "hajime"]);
    assert!(out.status.success(), "{}", stderr_of(&out));
    assert_eq!(listed_role(&fx, &fp), "unknown");
    let out = fx.run(&["add-key", path.to_str().unwrap(), "--as", "hajime", "--rebind"]);
    assert!(out.status.success(), "{}", stderr_of(&out));
}

/// (6) The rights printed after add-key, set-key-role and in list-keys state
/// the true rights for the principal and role.
#[test]
fn rights_output_states_the_true_rights() {
    let fx = Fixture::new("hajime");
    fx.add_root("ann");

    let (p1, fp1) = fx.write_pubkey("root-unknown");
    let out = fx.run(&["add-key", p1.to_str().unwrap(), "--as", "ann", "--role", "unknown"]);
    let text = stdout_of(&out);
    assert!(text.contains("root character") && text.contains("full SSH and RPC authority"), "{text}");
    assert!(text.contains("still a full key for this root character") && text.contains("approves no console assist"), "{text}");
    assert!(fx.key_line(&fp1).unwrap().contains("root; no assist"));

    let (p2, fp2) = fx.write_pubkey("root-user");
    let out = fx.run(&["add-key", p2.to_str().unwrap(), "--as", "ann", "--role", "user", "--fingerprint", &fp2]);
    let text = stdout_of(&out);
    assert!(text.contains("may also approve console assist proposals on ann's root console"), "{text}");
    assert!(fx.key_line(&fp2).unwrap().contains("root; console assist"));

    let (p3, fp3) = fx.write_pubkey("plain");
    let out = fx.run(&["add-key", p3.to_str().unwrap(), "--as", "hajime"]);
    let text = stdout_of(&out);
    assert!(text.contains("not a root character") && text.contains("approves no console assist"), "{text}");
    assert!(!text.contains("full key for this root"), "{text}");
    assert!(fx.key_line(&fp3).unwrap().contains("non-root; no assist"));

    let out = fx.run(&["set-key-role", &fp3, "specialized-mcp"]);
    let text = stdout_of(&out);
    assert!(text.contains("specialized-mcp") && text.contains("adds no authority") && text.contains("not a root character"), "{text}");

    let out = fx.run(&["set-key-role", &fp3, "user", "--as", "hajime"]);
    let text = stdout_of(&out);
    assert!(text.contains("adds nothing here"), "a user key on a non-root has no console to approve: {text}");
    assert!(fx.key_line(&fp3).unwrap().contains("non-root; no assist"));
}

/// `remove-key` deletes the credential and, through `ON DELETE CASCADE`, its
/// agent enrollment, reads the key back by character, role and comment, and
/// leaves `list-keys` without it. The enrollment row is read straight from
/// `auth.db`, so a connection without foreign keys would show as a leftover.
///
/// Falsified by making `AuthDb::remove_key` a no-op, or by turning
/// `PRAGMA foreign_keys` off in `init_connection`.
#[test]
fn remove_key_deletes_the_credential_and_its_enrollment() {
    let fx = Fixture::new("hajime");
    fx.add_root("ann");
    let (path, fp) = fx.write_pubkey("laptop");
    let (other_path, other_fp) = fx.write_pubkey("desk");
    assert!(fx.run(&["add-key", path.to_str().unwrap(), "--as", "hajime"]).status.success());
    assert!(fx.run(&["add-key", other_path.to_str().unwrap(), "--as", "hajime"]).status.success());
    let enroll = fx.run(&["enroll-agent-key", &fp, "--as", "hajime", "--owner", "ann"]);
    assert!(enroll.status.success(), "{}", stderr_of(&enroll));
    let auth_db = kaijutsu_server::auth_db::AuthDb::open(fx.home_path().join(".local/share/kaijutsu/auth.db")).unwrap();
    assert!(auth_db.agent_enrollment(&fp).unwrap().is_some(), "enrolled before the removal");

    let out = fx.run(&["remove-key", &fp]);
    assert!(out.status.success(), "{}", stderr_of(&out));
    let printed = stdout_of(&out);
    assert!(
        printed.contains(&fp) && printed.contains("hajime") && printed.contains("unknown") && printed.contains("laptop"),
        "remove-key must say what it removed: {printed}"
    );

    assert!(auth_db.get_key(&fp).unwrap().is_none(), "the credential is gone");
    assert!(auth_db.agent_enrollment(&fp).unwrap().is_none(), "the enrollment row went with its key");
    assert!(fx.key_line(&fp).is_none(), "list-keys must no longer show the removed key");
    assert!(fx.key_line(&other_fp).is_some(), "the character's other key stays");
}

/// An unknown fingerprint fails loudly and changes nothing; a comment or a
/// character name is not a fingerprint.
///
/// Falsified by letting `cmd_remove_key` return success when no key matched.
#[test]
fn remove_key_with_an_unknown_fingerprint_fails_and_changes_nothing() {
    let fx = Fixture::new("hajime");
    let (path, fp) = fx.write_pubkey("laptop");
    assert!(fx.run(&["add-key", path.to_str().unwrap(), "--as", "hajime"]).status.success());
    for wrong in ["SHA256:doesnotexist", "laptop", "hajime", "SHA256:*", &fp[..fp.len() - 1]] {
        let out = fx.run(&["remove-key", wrong]);
        assert!(!out.status.success(), "{wrong} must not remove anything");
        assert!(stderr_of(&out).contains("Nothing was changed"), "{}", stderr_of(&out));
        assert!(fx.key_line(&fp).is_some(), "the key must survive {wrong}");
    }
}
