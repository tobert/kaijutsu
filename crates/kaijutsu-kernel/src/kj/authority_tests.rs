//! Character authority through the kj verbs and the creation paths
//! (`docs/character-authority.md`): the kernel writes a converted character's
//! grants, refuses widening, and keeps revocations across refresh, rebind,
//! fork and rotation.

use std::sync::Arc;

use kaijutsu_types::{ContextId, PrincipalId};

use crate::authority::AuthorityService;
use crate::kernel_db::{ContextRow, KernelDbError};
use crate::kj::context::{insert_new_context_rows, CharacterPlacement};
use crate::kj::test_helpers::*;
use crate::kj::{KjCaller, KjDispatcher, KjResult};
use crate::mcp::{Capability, ContextToolBinding, InstanceId};

pub(crate) fn s(v: &str) -> String {
    v.to_string()
}

/// What the shipped `kohai` create scripts grant, plus `transport` (which no
/// script grants) and `exec` as an optional entry.
pub(crate) const FILE: &str = r#"version = 1

[native]
grants = ["facade:shell", "builtin.file", "builtin.tasks", "builtin.tool_search", "builtin.turn", "fork", "drift", "drive", "editor", "transport"]
optional = ["exec"]

[client]
grants = ["*", "cc"]
"#;

pub(crate) struct Rig {
    pub d: Arc<KjDispatcher>,
    pub root: tempfile::TempDir,
    pub performer: PrincipalId,
}

impl Rig {
    pub async fn new(file: Option<&str>) -> Rig {
        let d = Arc::new(test_dispatcher_rc().await);
        d.set_self_arc();
        d.kernel().broker().set_db(d.kernel_db().clone()).await;
        let root = tempfile::tempdir().unwrap();
        let performer = seed_test_performer(&d.kernel_db().lock());
        d.kernel_db().lock().set_authority(Arc::new(AuthorityService::with_root(root.path())));
        let rig = Rig { d, root, performer };
        if let Some(text) = file {
            rig.write(text);
        }
        rig
    }

    pub fn write(&self, text: &str) {
        let dir = self.root.path().join(TEST_PERFORMER);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("authority.toml"), text).unwrap();
    }

    pub async fn try_create(&self, label: &str) -> KjResult {
        let parent = register_context(&self.d, Some(&format!("{label}-parent")), None, PrincipalId::new());
        let c = caller_with_context(parent);
        give_character(&self.d, &c);
        // Seed `authority.toml` for the synthetic caller character so
        // `kj context create` passes universal authority checks.
        if let Some(name) = self
            .d
            .kernel_db()
            .lock()
            .get_character(c.inv.principal_id)
            .ok()
            .flatten()
            .map(|ch| ch.name)
        {
            let _ = crate::authority_seed::write_authority_file_if_absent(
                self.root.path(),
                &name,
                "version = 1\n[native]\ngrants = [\"*\", \"facade:*\", \"operator\", \"house\", \"admin\", \"fork\", \"drift\", \"drive\", \"transport\"]\n",
            );
        }
        self.d.dispatch(&[s("context"), s("create"), s(TEST_PERFORMER), s("--name"), s(label)], &c).await
    }

    pub async fn create(&self, label: &str) -> ContextId {
        let r = self.try_create(label).await;
        assert!(r.is_ok(), "create failed: {}", r.message());
        self.d.kernel_db().lock().resolve_context(label).unwrap()
    }

    pub async fn run(&self, argv: &[&str], caller: &KjCaller) -> KjResult {
        let argv: Vec<String> = argv.iter().map(|a| s(a)).collect();
        self.d.dispatch(&argv, caller).await
    }

    /// The binding as stored, with no ceiling applied.
    pub fn stored(&self, ctx: ContextId) -> ContextToolBinding {
        let mut b = self.d.kernel_db().lock().get_context_binding(ctx).unwrap().unwrap_or_default();
        b.ceiling = None;
        b
    }

    pub async fn effective(&self, ctx: ContextId) -> ContextToolBinding {
        self.d.kernel().broker().binding(&ctx).await.unwrap_or_default()
    }

    pub async fn refresh_as_root(&self, ctx: ContextId) {
        let r = self.run(&["binding", "refresh", &ctx.to_hex()], &live_root(&self.d, ctx)).await;
        assert!(r.is_ok(), "{}", r.message());
    }

    pub fn blocks(&self, ctx: ContextId) -> usize {
        self.d.block_store().block_snapshots(ctx).unwrap().len()
    }
}

pub(crate) fn privileged(ctx: ContextId) -> KjCaller {
    KjCaller { privileged: true, ..caller_with_context(ctx) }
}

/// A person's hands: the live root character `ann`.
pub(crate) fn live_root(d: &KjDispatcher, ctx: ContextId) -> KjCaller {
    let ann = root_character(d);
    KjCaller::new(crate::invocation::Invocation::new(ann, Some(ctx), kaijutsu_types::SessionId::new()).with_actor(ann, Some(ann)))
}

fn new_row(label: &str) -> ContextRow {
    ContextRow {
        label: Some(label.into()),
        ..context_row(ContextId::new(), PrincipalId::system())
    }
}

// ── create ──────────────────────────────────────────────────────────────

/// Falsified by leaving the grants to the rc scripts: `transport` is in the
/// file and in no script.
#[test]
fn create_gives_a_converted_character_its_files_grants() {
    crate::on_rc_thread(create_gives_a_converted_character_its_files_grants_body);
}

async fn create_gives_a_converted_character_its_files_grants_body() {
    let rig = Rig::new(Some(FILE)).await;
    let ctx = rig.create("c1").await;
    let b = rig.stored(ctx);
    assert!(b.allows(&Capability::Transport), "the kernel wrote the file's grants");
    assert!(b.allows(&Capability::Fork) && b.allows(&Capability::Facade("shell".into())));
    assert!(!b.allows(&Capability::Exec), "an optional entry is not granted");
    assert!(!b.allows(&Capability::House) && !b.allows(&Capability::AllInstances));
    let effective = rig.effective(ctx).await;
    assert!(effective.allows(&Capability::Transport) && effective.allows(&Capability::Drive));
}

/// Falsified by writing the binding after the insert transaction, or in a
/// separate one: it must exist inside the insert and vanish with a rollback.
#[test]
fn the_binding_lands_in_the_transaction_that_inserts_the_context() {
    crate::on_rc_thread(the_binding_lands_in_the_transaction_that_inserts_the_context_body);
}

async fn the_binding_lands_in_the_transaction_that_inserts_the_context_body() {
    let rig = Rig::new(Some(FILE)).await;
    let supervisor = register_rooted_context(&rig.d, Some("senpai"), PrincipalId::new());
    let row = new_row("direct");
    let id = row.context_id;
    let db = rig.d.kernel_db().lock();
    db.settle_authority(rig.performer).unwrap();
    let outcome: Result<(), KernelDbError> = db.in_transaction(|db| {
        insert_new_context_rows(db, &row, CharacterPlacement::Start { performer: rig.performer, supervisor: Some(supervisor) })?;
        let inside = db.get_context_binding(id)?.expect("written with the row");
        assert!(inside.allows(&Capability::Transport) && inside.allows(&Capability::Drive));
        Err(KernelDbError::Validation("rolled back".into()))
    });
    assert!(outcome.is_err());
    assert!(db.get_context(id).unwrap().is_none());
    assert!(db.get_context_binding(id).unwrap().is_none(), "no binding survives a rolled-back create");
}

/// Falsified by a session placement that reads the `[native]` table.
#[test]
fn a_client_session_gets_the_client_table() {
    crate::on_rc_thread(a_client_session_gets_the_client_table_body);
}

async fn a_client_session_gets_the_client_table_body() {
    let rig = Rig::new(Some(FILE)).await;
    let supervisor = register_rooted_context(&rig.d, Some("senpai"), PrincipalId::new());
    let row = new_row("session");
    let id = row.context_id;
    let db = rig.d.kernel_db().lock();
    db.settle_authority(rig.performer).unwrap();
    db.in_transaction(|db| {
        insert_new_context_rows(db, &row, CharacterPlacement::Session { performer: rig.performer, supervisor })
    })
    .unwrap();
    let b = db.get_context_binding(id).unwrap().unwrap();
    assert!(b.allows(&Capability::Cc));
    assert!(b.allows(&Capability::Instance(InstanceId::new("builtin.file"))), "`*` from [client]");
    assert!(!b.allows(&Capability::Transport), "[native] does not apply");
}

/// Falsified by any refusal that lets the create through, or leaves a row.
#[test]
fn create_refuses_what_the_kernel_cannot_place_before_writing() {
    crate::on_rc_thread(create_refuses_what_the_kernel_cannot_place_before_writing_body);
}

async fn create_refuses_what_the_kernel_cannot_place_before_writing_body() {
    let rig = Rig::new(Some("version = 1\n[client]\ngrants = [\"cc\"]\n")).await;
    let r = rig.try_create("nope").await;
    assert!(matches!(r, KjResult::Err(_)), "{r:?}");
    for needle in [TEST_PERFORMER, "native", "authority.toml"] {
        assert!(r.message().contains(needle), "{needle}: {}", r.message());
    }
    assert!(rig.d.kernel_db().lock().find_context_by_label("nope").unwrap().is_none(), "nothing written");

    rig.write("version = 1\n[native\n");
    let r = rig.try_create("broken").await;
    assert!(matches!(r, KjResult::Err(_)), "{r:?}");
    assert!(r.message().contains("unusable") && r.message().contains(TEST_PERFORMER), "{}", r.message());
    assert!(rig.d.kernel_db().lock().find_context_by_label("broken").unwrap().is_none());

    std::fs::remove_file(rig.root.path().join(TEST_PERFORMER).join("authority.toml")).unwrap();
    let r = rig.try_create("gone").await;
    assert!(matches!(r, KjResult::Err(_)), "a latched character with no file is refused: {r:?}");
    assert!(r.message().contains("missing"), "{}", r.message());
    assert!(rig.d.kernel_db().lock().find_context_by_label("gone").unwrap().is_none());
}

/// Falsified by converting a character that has no file.
/// Universal `authority.toml`: a character without a file fails closed on
/// context create instead of falling back to RC scripts.
#[test]
fn an_unconverted_character_creates_as_before() {
    crate::on_rc_thread(an_unconverted_character_creates_as_before_body);
}

async fn an_unconverted_character_creates_as_before_body() {
    let rig = Rig::new(None).await;
    let r = rig.try_create("plain").await;
    assert!(!r.is_ok(), "missing authority.toml must refuse create: {}", r.message());
    assert!(r.message().contains("authority.toml"), "{}", r.message());
}

// ── widening ────────────────────────────────────────────────────────────

/// Falsified by a lifecycle caller that can add anything, or one that
/// breaks an unmodified `set -e` script by refusing a grant it already has.
#[test]
fn the_rc_lifecycle_may_repeat_a_grant_but_not_exceed_the_file() {
    crate::on_rc_thread(the_rc_lifecycle_may_repeat_a_grant_but_not_exceed_the_file_body);
}

async fn the_rc_lifecycle_may_repeat_a_grant_but_not_exceed_the_file_body() {
    let rig = Rig::new(Some(FILE)).await;
    let ctx = rig.create("c1").await;
    let rc = privileged(ctx);

    let again = rig.run(&["binding", "allow", "fork"], &rc).await;
    assert!(again.is_ok(), "a granted entry is a no-op, not a failure: {}", again.message());

    for above in ["house", "admin", "*", "exec", "operator"] {
        let r = rig.run(&["binding", "allow", above], &rc).await;
        assert!(matches!(r, KjResult::Err(_)), "{above} is not in grants: {r:?}");
        assert!(r.message().contains("rc/kohai-tester/authority.toml"), "{above}: {}", r.message());
    }
    let b = rig.effective(ctx).await;
    assert!(!b.allows(&Capability::House) && !b.allows(&Capability::Exec));
    assert!(!rig.stored(ctx).allows(&Capability::House), "nothing above the file was written");
}

/// Falsified by a re-grant that undoes an operator's revocation, or by rc
/// restoring a granted entry after a reset (refresh is the repair).
#[test]
fn a_repeated_grant_does_not_undo_a_revocation() {
    crate::on_rc_thread(a_repeated_grant_does_not_undo_a_revocation_body);
}

async fn a_repeated_grant_does_not_undo_a_revocation_body() {
    let rig = Rig::new(Some(FILE)).await;
    let ctx = rig.create("c1").await;
    let rc = privileged(ctx);
    assert!(rig.run(&["binding", "revoke", "drift"], &rc).await.is_ok());
    let r = rig.run(&["binding", "allow", "drift"], &rc).await;
    assert!(r.is_ok(), "{}", r.message());
    assert!(!rig.stored(ctx).allows(&Capability::Drift), "the revocation stands");

    assert!(rig.run(&["binding", "reset"], &rc).await.is_ok());
    let r = rig.run(&["binding", "allow", "fork"], &rc).await;
    assert!(r.is_ok(), "rc re-allows a file grant after a reset: {}", r.message());
    assert!(rig.stored(ctx).allows(&Capability::Fork));
    assert!(!rig.stored(ctx).allows(&Capability::Drift), "and the revocation still stands");
    rig.refresh_as_root(ctx).await;
    assert!(rig.stored(ctx).allows(&Capability::Fork) && rig.stored(ctx).allows(&Capability::Transport), "refresh repairs the rest");
    assert!(!rig.stored(ctx).allows(&Capability::Drift), "and keeps the revocation");
}

/// Falsified by a binding-admin or ordinary caller widening a converted
/// context, or by a person turning on something above the ceiling.
#[test]
fn only_a_live_root_turns_on_an_optional_entry() {
    crate::on_rc_thread(only_a_live_root_turns_on_an_optional_entry_body);
}

async fn only_a_live_root_turns_on_an_optional_entry_body() {
    let rig = Rig::new(Some(FILE)).await;
    let ctx = rig.create("c1").await;
    let boss = register_context(&rig.d, Some("boss"), None, PrincipalId::new());
    let admin_caller = performer_caller(&rig.d, boss);
    let boss_name = {
        let db = rig.d.kernel_db().lock();
        let pid = db.get_context(boss).unwrap().unwrap().performer.unwrap();
        db.get_character(pid).unwrap().unwrap().name
    };
    let _ = std::fs::create_dir_all(rig.root.path().join(&boss_name));
    std::fs::write(
        rig.root.path().join(&boss_name).join("authority.toml"),
        "version = 1\n[native]\ngrants = [\"admin\", \"house\"]\n",
    ).unwrap();
    let mut admin = ContextToolBinding::new();
    admin.grant(Capability::Admin);
    admin.grant(Capability::House);
    rig.d.kernel().broker().set_binding(boss, admin).await.unwrap();

    for cap in ["exec", "house", "fork"] {
        let r = rig.run(&["binding", "allow", cap, &ctx.to_hex()], &admin_caller).await;
        assert!(matches!(r, KjResult::Err(_)), "a binding-admin context widened {cap}: {r:?}");
        assert!(r.message().contains("authority"), "refused for the right reason: {}", r.message());
    }
    assert!(!rig.effective(ctx).await.allows(&Capability::Exec));

    let root = live_root(&rig.d, ctx);
    let r = rig.run(&["binding", "allow", "exec", &ctx.to_hex()], &root).await;
    assert!(r.is_ok(), "{}", r.message());
    assert!(rig.effective(ctx).await.allows(&Capability::Exec), "the optional entry is on for this context");
    let r = rig.run(&["binding", "allow", "house", &ctx.to_hex()], &root).await;
    assert!(matches!(r, KjResult::Err(_)), "above the ceiling, even for a person: {r:?}");
    assert!(!rig.effective(ctx).await.allows(&Capability::House));
}

/// Falsified by recording nothing, or by recording revocations of an
/// unconverted context.
#[test]
fn a_revoke_on_a_converted_context_is_recorded() {
    crate::on_rc_thread(a_revoke_on_a_converted_context_is_recorded_body);
}

async fn a_revoke_on_a_converted_context_is_recorded_body() {
    let rig = Rig::new(Some(FILE)).await;
    let ctx = rig.create("c1").await;
    let boss = register_context(&rig.d, Some("boss"), None, PrincipalId::new());
    let boss_caller = performer_caller(&rig.d, boss);
    let boss_name = {
        let db = rig.d.kernel_db().lock();
        let pid = db.get_context(boss).unwrap().unwrap().performer.unwrap();
        db.get_character(pid).unwrap().unwrap().name
    };
    let _ = std::fs::create_dir_all(rig.root.path().join(&boss_name));
    std::fs::write(
        rig.root.path().join(&boss_name).join("authority.toml"),
        "version = 1\n[native]\ngrants = [\"admin\", \"house\"]\n",
    ).unwrap();
    let mut admin = ContextToolBinding::new();
    admin.grant(Capability::Admin);
    admin.grant(Capability::House);
    rig.d.kernel().broker().set_binding(boss, admin).await.unwrap();
    let r = rig.run(&["binding", "revoke", "drift", &ctx.to_hex()], &boss_caller).await;
    assert!(r.is_ok(), "narrowing stays open: {}", r.message());
    assert_eq!(rig.d.kernel_db().lock().binding_revocations(ctx).unwrap(), vec![Capability::Drift]);

    let other = Rig::new(Some(FILE)).await;
    let plain = other.create("plain").await;
    assert!(other.run(&["binding", "revoke", "drift"], &privileged(plain)).await.is_ok());
    assert_eq!(other.d.kernel_db().lock().binding_revocations(plain).unwrap(), vec![Capability::Drift]);
}

// ── refresh and rebind ──────────────────────────────────────────────────

/// Falsified by a refresh that runs scripts, keeps entries the file dropped,
/// loses activated optionals, forgets a revocation, or lets a non-person run it.
#[test]
fn refresh_rewrites_the_binding_from_the_file() {
    crate::on_rc_thread(refresh_rewrites_the_binding_from_the_file_body);
}

async fn refresh_rewrites_the_binding_from_the_file_body() {
    let rig = Rig::new(Some(FILE)).await;
    let ctx = rig.create("c1").await;
    let root = live_root(&rig.d, ctx);
    assert!(rig.run(&["binding", "allow", "exec", &ctx.to_hex()], &root).await.is_ok());
    assert!(rig.run(&["binding", "revoke", "drift"], &privileged(ctx)).await.is_ok());
    // The file adds `cc`, drops `editor`.
    rig.write(&FILE.replace("\"editor\", ", "").replace("\"transport\"]", "\"transport\", \"cc\"]"));

    for (who, caller) in [("privileged", privileged(ctx)), ("the context", caller_with_context(ctx))] {
        let r = rig.run(&["binding", "refresh"], &caller).await;
        assert!(matches!(r, KjResult::Err(_)), "{who} may not refresh: {r:?}");
    }
    assert!(!rig.stored(ctx).allows(&Capability::Cc), "a refused refresh changed nothing");

    let blocks = rig.blocks(ctx);
    let r = rig.run(&["binding", "refresh"], &root).await;
    assert!(r.is_ok(), "{}", r.message());
    let b = rig.stored(ctx);
    assert!(b.allows(&Capability::Cc), "a new file entry arrives");
    assert!(!b.allows(&Capability::Editor), "an entry the file dropped is gone from the store too");
    assert!(b.allows(&Capability::Exec), "an activated optional entry survives");
    assert!(!b.allows(&Capability::Drift), "a revocation is re-applied");
    assert!(b.allows(&Capability::Transport) && b.allows(&Capability::Fork));
    assert_eq!(rig.blocks(ctx), blocks, "no rc script ran");

    let named = rig.run(&["binding", "refresh", &ctx.to_hex()], &root).await;
    assert!(named.is_ok(), "{}", named.message());
}

/// Universal `authority.toml`: refresh refuses when a character has no file.
#[test]
fn refresh_refuses_an_unconverted_context() {
    crate::on_rc_thread(refresh_refuses_an_unconverted_context_body);
}

async fn refresh_refuses_an_unconverted_context_body() {
    let rig = Rig::new(Some(FILE)).await;
    let ctx = rig.create("plain").await;
    std::fs::remove_file(rig.root.path().join(TEST_PERFORMER).join("authority.toml")).unwrap();
    let r = rig.run(&["binding", "refresh"], &live_root(&rig.d, ctx)).await;
    assert!(matches!(r, KjResult::Err(_)), "{r:?}");
    assert!(r.message().contains("authority file") || r.message().contains("authority.toml"), "{}", r.message());
}

/// Falsified by a rebind that replays the create lifecycle for a converted
/// character, or one that forgets the revocations.
#[test]
fn rebind_realizes_a_converted_context_from_the_file_without_scripts() {
    crate::on_rc_thread(rebind_realizes_a_converted_context_from_the_file_without_scripts_body);
}

async fn rebind_realizes_a_converted_context_from_the_file_without_scripts_body() {
    let rig = Rig::new(Some(FILE)).await;
    let ctx = rig.create("c1").await;
    assert!(rig.run(&["binding", "revoke", "drift"], &privileged(ctx)).await.is_ok());
    assert!(rig.run(&["binding", "reset"], &privileged(ctx)).await.is_ok());
    assert!(!rig.d.has_usable_loadout(ctx).unwrap());
    let blocks = rig.blocks(ctx);

    let r = rig.run(&["context", "rebind", &ctx.to_hex()], &privileged(ctx)).await;
    assert!(r.is_ok(), "{}", r.message());
    assert!(r.message().contains("authority file") && r.message().contains("no rc"), "{}", r.message());
    let b = rig.stored(ctx);
    assert!(b.allows(&Capability::Transport), "the file's grants, which no script grants");
    assert!(!b.allows(&Capability::Drift), "revocations are re-applied");
    assert_eq!(rig.blocks(ctx), blocks, "no rc script ran");
}

// ── fork ────────────────────────────────────────────────────────────────

/// Falsified by a fork child that holds more than its source or its file, or
/// that forgets the source's revocations; its rc fork scripts are bounded too.
#[test]
fn a_fork_of_a_converted_context_stays_inside_source_and_file() {
    crate::on_rc_thread(a_fork_of_a_converted_context_stays_inside_source_and_file_body);
}

async fn a_fork_of_a_converted_context_stays_inside_source_and_file_body() {
    let rig = Rig::new(Some(FILE)).await;
    let src = rig.create("c1").await;
    rig.d.block_store().create_document(src, crate::DocKind::Conversation, None).ok();
    assert!(rig.run(&["binding", "revoke", "drift"], &privileged(src)).await.is_ok());
    assert!(rig.run(&["binding", "allow", "exec", &src.to_hex()], &live_root(&rig.d, src)).await.is_ok());

    let r = rig.run(&["fork", "--name", "child"], &privileged(src)).await;
    assert!(r.is_ok(), "{}", r.message());
    let child = rig.d.kernel_db().lock().resolve_context("child").unwrap();
    let b = rig.effective(child).await;
    assert!(b.allows(&Capability::Fork) && b.allows(&Capability::Transport));
    assert!(!b.allows(&Capability::Drift), "the source's revocation follows the fork");
    assert_eq!(rig.d.kernel_db().lock().binding_revocations(child).unwrap(), vec![Capability::Drift]);
    let r = rig.run(&["binding", "allow", "house"], &privileged(child)).await;
    assert!(matches!(r, KjResult::Err(_)), "a fork script cannot exceed the file: {r:?}");

    rig.write(&FILE.replace("\"fork\", ", ""));
    assert!(!rig.effective(child).await.allows(&Capability::Fork), "the child's own file bounds it");
}

// ── review findings ─────────────────────────────────────────────────────

/// Falsified by an insert transaction that resolves (and so latches) an
/// authority file nobody settled first: the latch would roll back with a
/// refused create and a deleted file would fall back to rc grants.
#[test]
fn a_transaction_may_not_resolve_an_unsettled_authority_file() {
    crate::on_rc_thread(a_transaction_may_not_resolve_an_unsettled_authority_file_body);
}

async fn a_transaction_may_not_resolve_an_unsettled_authority_file_body() {
    let rig = Rig::new(Some(FILE)).await;
    let supervisor = register_rooted_context(&rig.d, Some("senpai"), PrincipalId::new());
    let row = new_row("unsettled");
    let db = rig.d.kernel_db().lock();
    let outcome = db.in_transaction(|db| {
        insert_new_context_rows(db, &row, CharacterPlacement::Start { performer: rig.performer, supervisor: Some(supervisor) })
    });
    let err = outcome.unwrap_err().to_string();
    assert!(err.contains("settle"), "{err}");
    assert!(db.get_context(row.context_id).unwrap().is_none());
    db.settle_authority(rig.performer).unwrap();
    db.settle_authority(rig.performer).unwrap();
    let latched = db
        .list_character_authority_states()
        .unwrap()
        .into_iter()
        .find(|s| s.principal_id == rig.performer)
        .is_some_and(|s| s.authority_latched);
    assert!(latched, "settled outside a transaction, durably");
    db.in_transaction(|db| {
        insert_new_context_rows(db, &row, CharacterPlacement::Start { performer: rig.performer, supervisor: Some(supervisor) })
    })
    .unwrap();
}

/// Settling observes a latched character's file too, so the prunes run
/// outside the transaction. Falsified by a settle that returns for a latched
/// character: the in-transaction read skips the prune and forgets the cache,
/// and an edit reverted before the next check loses the observed removal.
#[test]
fn settling_a_latched_character_observes_the_file_before_the_transaction() {
    crate::on_rc_thread(settling_a_latched_character_observes_the_file_before_the_transaction_body);
}

async fn settling_a_latched_character_observes_the_file_before_the_transaction_body() {
    let rig = Rig::new(Some(FILE)).await;
    let ctx = rig.create("c1").await;
    assert!(rig.run(&["binding", "allow", "exec", &ctx.to_hex()], &live_root(&rig.d, ctx)).await.is_ok());
    rig.write(&file_with_exec_granted());
    let db = rig.d.kernel_db().lock();
    db.settle_authority(rig.performer).unwrap();
    db.in_transaction(|db| db.placement_authority_for(rig.performer, crate::kernel_db::ContextPlacement::Kernel).map(|_| ()))
        .unwrap();
    rig.write(FILE);
    assert!(db.binding_activations(ctx).unwrap().is_empty(), "the removal settle observed was applied");
}

/// A file that changed after it was settled is refused inside the
/// transaction, where it could not be pruned. Falsified by a transaction that
/// uses whatever it reads.
#[test]
fn a_transaction_refuses_a_file_that_changed_after_it_was_settled() {
    crate::on_rc_thread(a_transaction_refuses_a_file_that_changed_after_it_was_settled_body);
}

async fn a_transaction_refuses_a_file_that_changed_after_it_was_settled_body() {
    let rig = Rig::new(Some(FILE)).await;
    let ctx = rig.create("c1").await;
    assert!(rig.run(&["binding", "allow", "exec", &ctx.to_hex()], &live_root(&rig.d, ctx)).await.is_ok());
    let db = rig.d.kernel_db().lock();
    db.settle_authority(rig.performer).unwrap();
    rig.write(&file_with_exec_granted());
    let err = db
        .in_transaction(|db| db.placement_authority_for(rig.performer, crate::kernel_db::ContextPlacement::Kernel).map(|_| ()))
        .unwrap_err()
        .to_string();
    assert!(err.contains("settle"), "{err}");
    // The next check still sees the change and prunes.
    db.settle_authority(rig.performer).unwrap();
    assert!(db.binding_activations(ctx).unwrap().is_empty());
}

/// Falsified by broker writes that persist stored grants the ceiling does not
/// allow (`bind`, the bindings tool, and context-scoped server attach all go
/// through `set_binding`); narrowing and unchanged entries still pass.
#[test]
fn the_broker_refuses_a_stored_entry_above_the_ceiling() {
    crate::on_rc_thread(the_broker_refuses_a_stored_entry_above_the_ceiling_body);
}

async fn the_broker_refuses_a_stored_entry_above_the_ceiling_body() {
    let rig = Rig::new(Some(FILE)).await;
    let ctx = rig.create("c1").await;
    let broker = rig.d.kernel().broker().clone();

    let r = broker.bind(ctx, InstanceId::new("builtin.block")).await;
    assert!(r.is_err(), "builtin.block is not in the file");
    let scoped = InstanceId::new(format!("context.{}.srv", ctx.to_hex()));
    assert!(broker.bind(ctx, scoped.clone()).await.is_err(), "a context-scoped server is above the ceiling");
    assert!(!rig.stored(ctx).allows(&Capability::Instance(InstanceId::new("builtin.block"))));
    assert!(!rig.stored(ctx).allowed_instances.contains(&scoped));

    let mut above = rig.stored(ctx);
    above.grant(Capability::House);
    assert!(broker.set_binding(ctx, above).await.is_err());
    let mut within = rig.stored(ctx);
    within.grant(Capability::Exec);
    assert!(broker.set_binding(ctx, within.clone()).await.is_err(), "an optional entry needs an activation");
    rig.d.kernel_db().lock().add_binding_activation(ctx, "exec").unwrap();
    broker.set_binding(ctx, within).await.expect("an activated optional entry is under the ceiling");
    let mut narrower = rig.stored(ctx);
    narrower.revoke_cap(&Capability::Exec);
    broker.set_binding(ctx, narrower).await.expect("narrowing passes");
    broker.bind(ctx, InstanceId::new("builtin.file")).await.expect("an unchanged entry passes");
}

/// Falsified by a fork that does not consult the child's table.
#[test]
fn a_fork_is_refused_when_the_child_has_no_table() {
    crate::on_rc_thread(a_fork_is_refused_when_the_child_has_no_table_body);
}

async fn a_fork_is_refused_when_the_child_has_no_table_body() {
    let rig = Rig::new(Some(FILE)).await;
    let src = rig.create("c1").await;
    rig.d.block_store().create_document(src, crate::DocKind::Conversation, None).ok();
    rig.write("version = 1\n[client]\ngrants = [\"cc\"]\n");
    let r = rig.run(&["fork", "--name", "child"], &privileged(src)).await;
    assert!(matches!(r, KjResult::Err(_)), "{r:?}");
    for needle in [TEST_PERFORMER, "native", "authority.toml"] {
        assert!(r.message().contains(needle), "{needle}: {}", r.message());
    }
    assert!(rig.d.kernel_db().lock().find_context_by_label("child").unwrap().is_none());
}

/// Falsified by a fork that carries an activated optional entry: the child
/// starts from the placement's grants, and a person turns on optionals again.
#[test]
fn a_fork_does_not_carry_an_activated_optional_entry() {
    crate::on_rc_thread(a_fork_does_not_carry_an_activated_optional_entry_body);
}

async fn a_fork_does_not_carry_an_activated_optional_entry_body() {
    let rig = Rig::new(Some(FILE)).await;
    let src = rig.create("c1").await;
    rig.d.block_store().create_document(src, crate::DocKind::Conversation, None).ok();
    assert!(rig.run(&["binding", "allow", "exec", &src.to_hex()], &live_root(&rig.d, src)).await.is_ok());
    assert!(rig.effective(src).await.allows(&Capability::Exec));
    let r = rig.run(&["fork", "--name", "child"], &privileged(src)).await;
    assert!(r.is_ok(), "{}", r.message());
    let child = rig.d.kernel_db().lock().resolve_context("child").unwrap();
    assert!(!rig.stored(child).allows(&Capability::Exec), "stored exec must not follow the fork");
    assert!(rig.stored(child).allows(&Capability::Fork));
}

/// Falsified by `show` and `info` reporting stored entries the file cuts as held.
#[test]
fn show_and_info_report_the_effective_view_and_what_the_file_cuts() {
    crate::on_rc_thread(show_and_info_report_the_effective_view_and_what_the_file_cuts_body);
}

async fn show_and_info_report_the_effective_view_and_what_the_file_cuts_body() {
    let rig = Rig::new(Some(FILE)).await;
    let ctx = rig.create("c1").await;
    // A stored entry the ceiling cuts without any file change to prune it:
    // an optional entry that was never switched on.
    {
        let mut db = rig.d.kernel_db().lock();
        let mut legacy = db.get_context_binding(ctx).unwrap().unwrap();
        legacy.ceiling = None;
        legacy.grant(Capability::Exec);
        db.upsert_context_binding(ctx, &legacy).unwrap();
    }
    rig.d.kernel().broker().forget_cached_bindings_for_test().await;
    let shown = rig.run(&["binding", "show", &ctx.to_hex()], &privileged(ctx)).await;
    let KjResult::Ok { data: Some(data), message, .. } = &shown else { panic!("{shown:?}") };
    let authorities: Vec<&str> = data["authorities"].as_array().unwrap().iter().filter_map(|v| v.as_str()).collect();
    assert!(!authorities.contains(&"exec") && authorities.contains(&"fork"), "{authorities:?}");
    let cut: Vec<&str> = data["cut_by_authority_file"].as_array().unwrap().iter().filter_map(|v| v.as_str()).collect();
    assert_eq!(cut, vec!["exec"]);
    assert!(message.contains("cut by authority file") && message.contains("exec"), "{message}");

    let info = rig.run(&["context", "info", &ctx.to_hex()], &privileged(ctx)).await;
    let KjResult::Ok { data: Some(data), .. } = &info else { panic!("{info:?}") };
    let loadout = &data["loadout"];
    assert!(!loadout["authorities"].as_array().unwrap().iter().any(|v| v == "exec"), "{loadout}");
    assert_eq!(loadout["cut_by_authority_file"], serde_json::json!(["exec"]));
}

/// Falsified by recording a revoke that changed nothing: `builtin.file:read`
/// under the `builtin.file` instance grant is still allowed afterwards.
#[test]
fn an_inert_revoke_is_refused_and_not_recorded() {
    crate::on_rc_thread(an_inert_revoke_is_refused_and_not_recorded_body);
}

async fn an_inert_revoke_is_refused_and_not_recorded_body() {
    let rig = Rig::new(Some(FILE)).await;
    let ctx = rig.create("c1").await;
    let r = rig.run(&["binding", "revoke", "builtin.file:read"], &privileged(ctx)).await;
    assert!(matches!(r, KjResult::Err(_)), "{r:?}");
    assert!(r.message().contains("nothing revoked") && r.message().contains("builtin.file"), "{}", r.message());
    assert!(rig.d.kernel_db().lock().binding_revocations(ctx).unwrap().is_empty());
}

/// Falsified by storing a revocation for an entry the context never held:
/// `cc` is not in the native grants and `exec` is optional and not activated.
#[test]
fn revoking_an_entry_the_context_never_held_is_refused_and_not_recorded() {
    crate::on_rc_thread(revoking_an_entry_the_context_never_held_is_refused_and_not_recorded_body);
}

async fn revoking_an_entry_the_context_never_held_is_refused_and_not_recorded_body() {
    let rig = Rig::new(Some(FILE)).await;
    let ctx = rig.create("c1").await;
    let root = live_root(&rig.d, ctx);
    for cap in ["cc", "exec"] {
        let r = rig.run(&["binding", "revoke", cap, &ctx.to_hex()], &root).await;
        assert!(matches!(r, KjResult::Err(_)), "{cap}: {r:?}");
        assert!(r.message().contains("nothing revoked") && r.message().contains("does not hold"), "{cap}: {}", r.message());
    }
    assert!(rig.d.kernel_db().lock().binding_revocations(ctx).unwrap().is_empty());
    // a held entry still revokes, and is stored
    let r = rig.run(&["binding", "revoke", "fork", &ctx.to_hex()], &root).await;
    assert!(r.is_ok(), "{}", r.message());
    assert_eq!(rig.d.kernel_db().lock().binding_revocations(ctx).unwrap(), vec![Capability::Fork]);
}

/// Falsified by a denial that sends a converted context to a binding-admin
/// context, or one that omits the character's file and placement.
#[test]
fn denials_for_a_converted_context_name_the_file_and_placement() {
    crate::on_rc_thread(denials_for_a_converted_context_name_the_file_and_placement_body);
}

async fn denials_for_a_converted_context_name_the_file_and_placement_body() {
    let rig = Rig::new(Some(FILE)).await;
    let ctx = rig.create("c1").await;
    let denied = match rig.d.require_cap(&crate::kj::test_helpers::performer_caller(&rig.d, ctx), Capability::Operator, "test") {
        Err(KjResult::Err(m)) => m,
        other => panic!("{other:?}"),
    };
    for needle in ["rc/kohai-tester/authority.toml", "native"] {
        assert!(denied.contains(needle), "{needle}: {denied}");
    }
    assert!(!denied.contains("binding-admin"), "{denied}");
    let widen = rig.run(&["binding", "allow", "house", &ctx.to_hex()], &privileged(ctx)).await;
    assert!(widen.message().contains("native"), "{}", widen.message());
}

/// Falsified by an MCP unbind that leaves no revocation behind.
#[test]
fn an_mcp_unbind_on_a_converted_context_is_recorded() {
    crate::on_rc_thread(an_mcp_unbind_on_a_converted_context_is_recorded_body);
}

async fn an_mcp_unbind_on_a_converted_context_is_recorded_body() {
    let rig = Rig::new(Some(FILE)).await;
    let ctx = rig.create("c1").await;
    rig.d.kernel().broker().unbind(ctx, &InstanceId::new("builtin.tasks")).await.unwrap();
    assert_eq!(
        rig.d.kernel_db().lock().binding_revocations(ctx).unwrap(),
        vec![Capability::Instance(InstanceId::new("builtin.tasks"))]
    );
    rig.refresh_as_root(ctx).await;
    assert!(!rig.stored(ctx).allows(&Capability::Instance(InstanceId::new("builtin.tasks"))));
}

/// Falsified by a session-end release that records a revocation: the next
/// attach is refused by the very revocation the disconnect left behind.
#[test]
fn a_session_release_of_a_context_server_leaves_no_revocation() {
    crate::on_rc_thread(a_session_release_of_a_context_server_leaves_no_revocation_body);
}

async fn a_session_release_of_a_context_server_leaves_no_revocation_body() {
    let rig = Rig::new(Some(FILE)).await;
    let ctx = rig.create("c1").await;
    let instance = crate::mcp::context_instance_id(ctx, "srv");
    // The file names the server (a context-scoped id carries the context's
    // id, so it can only be listed once the context exists).
    rig.write(&FILE.replace("\"transport\"]\noptional", &format!("\"transport\", \"{instance}\"]\noptional")));
    let broker = rig.d.kernel().broker();
    broker.bind(ctx, instance.clone()).await.unwrap();
    let owner = kaijutsu_types::SessionId::new();
    rig.d.kernel().context_mcp().insert_for_test(ctx, "srv", owner).await;
    rig.d.kernel().context_mcp().release_owner(rig.d.kernel(), owner).await;
    assert!(!rig.effective(ctx).await.allows(&Capability::Instance(instance.clone())), "the release removes the grant");
    assert!(rig.d.kernel_db().lock().binding_revocations(ctx).unwrap().is_empty(), "a release is not a revocation");
    broker.bind(ctx, instance.clone()).await.expect("the next attach succeeds: the file still names the server");
    // A person's or the context's own unbind is a revocation and blocks it.
    broker.unbind(ctx, &instance).await.unwrap();
    assert_eq!(rig.d.kernel_db().lock().binding_revocations(ctx).unwrap(), vec![Capability::Instance(instance.clone())]);
    let e = broker.bind(ctx, instance).await.unwrap_err();
    assert!(e.to_string().contains("revoked"), "{e}");
}

// ── activations ─────────────────────────────────────────────────────────

/// FILE with `exec` a grant instead of optional.
fn file_with_exec_granted() -> String {
    FILE.replace("\"transport\"]\noptional = [\"exec\"]", "\"transport\", \"exec\"]")
}

/// Falsified by a ceiling that counts every optional entry as on: a legacy
/// stored `exec` goes live the moment the character converts.
#[test]
fn a_stored_optional_entry_is_dark_without_an_activation() {
    crate::on_rc_thread(a_stored_optional_entry_is_dark_without_an_activation_body);
}

async fn a_stored_optional_entry_is_dark_without_an_activation_body() {
    let rig = Rig::new(Some(FILE)).await;
    let ctx = rig.create("c1").await;
    let mut db = rig.d.kernel_db().lock();
    let mut legacy = db.get_context_binding(ctx).unwrap().unwrap();
    legacy.ceiling = None;
    legacy.grant(Capability::Exec);
    db.upsert_context_binding(ctx, &legacy).unwrap();
    let held = db.get_context_binding(ctx).unwrap().unwrap();
    assert!(!held.allows(&Capability::Exec), "a stored optional entry with no activation is not allowed");
    assert!(held.allows(&Capability::Fork));
    let table = db.context_authority_table(ctx).unwrap().unwrap();
    assert!(!db.realized_binding(ctx, &table).unwrap().allows(&Capability::Exec), "refresh would not keep it either");
}

/// Falsified by a ceiling that needs an operator call before a demotion
/// from `grants` to `optional` takes effect.
#[test]
fn demoting_a_grant_to_optional_takes_effect_at_the_next_check() {
    crate::on_rc_thread(demoting_a_grant_to_optional_takes_effect_at_the_next_check_body);
}

async fn demoting_a_grant_to_optional_takes_effect_at_the_next_check_body() {
    let rig = Rig::new(Some(&file_with_exec_granted())).await;
    let ctx = rig.create("c1").await;
    assert!(rig.effective(ctx).await.allows(&Capability::Exec), "created while a grant");
    rig.write(FILE);
    assert!(!rig.effective(ctx).await.allows(&Capability::Exec), "demoted to optional: off with no operator call");
    assert!(!rig.stored(ctx).allows(&Capability::Exec), "the observed demotion prunes the unactivated row");
}

/// Falsified by an allow that records no activation, or by a binding-admin
/// caller that can write one.
#[test]
fn only_the_console_records_an_activation() {
    crate::on_rc_thread(only_the_console_records_an_activation_body);
}

async fn only_the_console_records_an_activation_body() {
    let rig = Rig::new(Some(FILE)).await;
    let ctx = rig.create("c1").await;
    let boss = register_context(&rig.d, Some("boss"), None, PrincipalId::new());
    let mut admin = ContextToolBinding::new();
    admin.grant(Capability::Admin);
    rig.d.kernel().broker().set_binding(boss, admin).await.unwrap();
    for caller in [caller_with_context(boss), privileged(ctx)] {
        let r = rig.run(&["binding", "allow", "exec", &ctx.to_hex()], &caller).await;
        assert!(matches!(r, KjResult::Err(_)), "{r:?}");
        assert!(rig.d.kernel_db().lock().binding_activations(ctx).unwrap().is_empty());
    }
    let r = rig.run(&["binding", "allow", "exec", &ctx.to_hex()], &live_root(&rig.d, ctx)).await;
    assert!(r.is_ok(), "{}", r.message());
    assert_eq!(rig.d.kernel_db().lock().binding_activations(ctx).unwrap(), vec![Capability::Exec]);
    assert!(rig.effective(ctx).await.allows(&Capability::Exec));
    let shown = rig.run(&["binding", "show", &ctx.to_hex()], &live_root(&rig.d, ctx)).await;
    assert!(shown.message().contains("activated optional: exec"), "{}", shown.message());
}

/// Falsified by a revoke that leaves the activation row behind.
#[test]
fn revoking_an_activated_entry_turns_it_off_and_removes_the_activation() {
    crate::on_rc_thread(revoking_an_activated_entry_turns_it_off_and_removes_the_activation_body);
}

async fn revoking_an_activated_entry_turns_it_off_and_removes_the_activation_body() {
    let rig = Rig::new(Some(FILE)).await;
    let ctx = rig.create("c1").await;
    let root = live_root(&rig.d, ctx);
    assert!(rig.run(&["binding", "allow", "exec", &ctx.to_hex()], &root).await.is_ok());
    let r = rig.run(&["binding", "revoke", "exec", &ctx.to_hex()], &root).await;
    assert!(r.is_ok(), "{}", r.message());
    assert!(!rig.effective(ctx).await.allows(&Capability::Exec));
    let db = rig.d.kernel_db().lock();
    assert!(db.binding_activations(ctx).unwrap().is_empty());
    assert_eq!(db.binding_revocations(ctx).unwrap(), vec![Capability::Exec]);
}

/// Falsified by a fork that copies activations.
#[test]
fn a_fork_does_not_copy_activations() {
    crate::on_rc_thread(a_fork_does_not_copy_activations_body);
}

async fn a_fork_does_not_copy_activations_body() {
    let rig = Rig::new(Some(FILE)).await;
    let src = rig.create("c1").await;
    rig.d.block_store().create_document(src, crate::DocKind::Conversation, None).ok();
    assert!(rig.run(&["binding", "allow", "exec", &src.to_hex()], &live_root(&rig.d, src)).await.is_ok());
    let r = rig.run(&["fork", "--name", "child"], &privileged(src)).await;
    assert!(r.is_ok(), "{}", r.message());
    let child = rig.d.kernel_db().lock().resolve_context("child").unwrap();
    assert!(!rig.effective(child).await.allows(&Capability::Exec));
    assert!(rig.d.kernel_db().lock().binding_activations(child).unwrap().is_empty());
}

/// Falsified by an allow that pre-deletes the revocation: a refused write
/// must leave revocations and activations as they were.
#[test]
fn a_refused_allow_leaves_the_revocation_and_activations_alone() {
    crate::on_rc_thread(a_refused_allow_leaves_the_revocation_and_activations_alone_body);
}

async fn a_refused_allow_leaves_the_revocation_and_activations_alone_body() {
    let rig = Rig::new(Some(FILE)).await;
    let ctx = rig.create("c1").await;
    let root = live_root(&rig.d, ctx);
    assert!(rig.run(&["binding", "revoke", "fork", &ctx.to_hex()], &root).await.is_ok());
    // exec is optional: it can only be revoked once it has been activated
    assert!(rig.run(&["binding", "allow", "exec", &ctx.to_hex()], &root).await.is_ok());
    assert!(rig.run(&["binding", "revoke", "exec", &ctx.to_hex()], &root).await.is_ok());
    rig.d.kernel_db().lock().fail_context_binding_writes_for_test().unwrap();
    for cap in ["fork", "exec"] {
        let r = rig.run(&["binding", "allow", cap, &ctx.to_hex()], &root).await;
        assert!(matches!(r, KjResult::Err(_)), "{cap}: {r:?}");
        assert!(r.message().contains("simulated write failure"), "{cap}: refused for the wrong reason: {}", r.message());
    }
    let db = rig.d.kernel_db().lock();
    assert_eq!(db.binding_revocations(ctx).unwrap(), vec![Capability::Exec, Capability::Fork], "revocations survive a refused write");
    assert!(db.binding_activations(ctx).unwrap().is_empty());
}

/// Falsified by a live root's allow of a grant the context never held, which
/// would bypass `kj binding refresh`.
#[test]
fn allow_does_not_bring_in_a_grant_the_file_gained_later() {
    crate::on_rc_thread(allow_does_not_bring_in_a_grant_the_file_gained_later_body);
}

async fn allow_does_not_bring_in_a_grant_the_file_gained_later_body() {
    let rig = Rig::new(Some(FILE)).await;
    let ctx = rig.create("c1").await;
    rig.write(&FILE.replace("\"transport\"]", "\"transport\", \"cc\"]"));
    let root = live_root(&rig.d, ctx);
    let r = rig.run(&["binding", "allow", "cc", &ctx.to_hex()], &root).await;
    assert!(matches!(r, KjResult::Err(_)) && r.message().contains("binding refresh"), "{r:?}");
    rig.refresh_as_root(ctx).await;
    assert!(rig.effective(ctx).await.allows(&Capability::Cc));
}

/// FILE before it gained `editor`.
fn file_without_editor() -> String {
    FILE.replace("\"editor\", ", "")
}

/// Falsified by a privileged allow that accepts any `grants` entry: an rc
/// script would bring in what the file gained after the context was created,
/// bypassing `kj binding refresh`.
#[test]
fn rc_allow_does_not_bring_in_a_grant_the_file_gained_later() {
    crate::on_rc_thread(rc_allow_does_not_bring_in_a_grant_the_file_gained_later_body);
}

async fn rc_allow_does_not_bring_in_a_grant_the_file_gained_later_body() {
    let rig = Rig::new(Some(&file_without_editor())).await;
    let ctx = rig.create("c1").await;
    rig.write(FILE);
    let r = rig.run(&["binding", "allow", "editor", &ctx.to_hex()], &privileged(ctx)).await;
    assert!(matches!(r, KjResult::Err(_)), "{r:?}");
    assert!(r.message().contains("binding refresh"), "refused naming refresh: {}", r.message());
    assert!(!rig.stored(ctx).allows(&Capability::Editor), "nothing was written");
    rig.refresh_as_root(ctx).await;
    assert!(rig.effective(ctx).await.allows(&Capability::Editor), "refresh brings it in");
}

/// Falsified by refusing a repeat: shipped create scripts allow what the
/// kernel already wrote.
#[test]
fn rc_allows_of_every_held_grant_still_succeed() {
    crate::on_rc_thread(rc_allows_of_every_held_grant_still_succeed_body);
}

async fn rc_allows_of_every_held_grant_still_succeed_body() {
    let rig = Rig::new(Some(FILE)).await;
    let ctx = rig.create("c1").await;
    for cap in ["facade:shell", "builtin.file", "builtin.tasks", "builtin.tool_search", "builtin.turn", "fork", "drift", "drive", "editor", "transport"] {
        let r = rig.run(&["binding", "allow", cap, &ctx.to_hex()], &privileged(ctx)).await;
        assert!(r.is_ok(), "{cap}: {}", r.message());
    }
}

/// Falsified by a revoke that records before the write: a failed write
/// would leave the grant live with a revocation (and no activation) on file.
#[test]
fn a_revoke_whose_write_fails_leaves_no_trace() {
    crate::on_rc_thread(a_revoke_whose_write_fails_leaves_no_trace_body);
}

async fn a_revoke_whose_write_fails_leaves_no_trace_body() {
    let rig = Rig::new(Some(FILE)).await;
    let ctx = rig.create("c1").await;
    let root = live_root(&rig.d, ctx);
    assert!(rig.run(&["binding", "allow", "exec", &ctx.to_hex()], &root).await.is_ok());
    rig.d.kernel_db().lock().fail_context_binding_writes_for_test().unwrap();
    for cap in ["fork", "exec"] {
        let r = rig.run(&["binding", "revoke", cap, &ctx.to_hex()], &root).await;
        assert!(matches!(r, KjResult::Err(_)), "{cap}: {r:?}");
        assert!(r.message().contains("simulated write failure"), "{cap}: refused for the wrong reason: {}", r.message());
    }
    let db = rig.d.kernel_db().lock();
    assert!(db.binding_revocations(ctx).unwrap().is_empty(), "no revocation was left behind");
    assert_eq!(db.binding_activations(ctx).unwrap(), vec![Capability::Exec], "the activation row is back");
    drop(db);
    assert!(rig.effective(ctx).await.allows(&Capability::Fork) && rig.effective(ctx).await.allows(&Capability::Exec));
}

/// The same for the broker's unbind, which `kj` does not go through.
#[test]
fn an_mcp_unbind_whose_write_fails_leaves_no_trace() {
    crate::on_rc_thread(an_mcp_unbind_whose_write_fails_leaves_no_trace_body);
}

async fn an_mcp_unbind_whose_write_fails_leaves_no_trace_body() {
    let rig = Rig::new(Some(FILE)).await;
    let ctx = rig.create("c1").await;
    rig.d.kernel_db().lock().fail_context_binding_writes_for_test().unwrap();
    let e = rig.d.kernel().broker().unbind(ctx, &InstanceId::new("builtin.tasks")).await.unwrap_err();
    assert!(e.to_string().contains("simulated write failure"), "refused for the wrong reason: {e}");
    assert!(rig.d.kernel_db().lock().binding_revocations(ctx).unwrap().is_empty());
    assert!(rig.effective(ctx).await.allows(&Capability::Instance(InstanceId::new("builtin.tasks"))));
}

/// FILE with `builtin.file` optional instead of a grant.
fn file_with_file_optional() -> String {
    FILE.replace("\"builtin.file\", ", "").replace("optional = [\"exec\"]", "optional = [\"exec\", \"builtin.file\"]")
}

/// Falsified by an exact-label revoke: revoking the instance would leave the
/// activation of a tool it covers behind.
#[test]
fn revoking_an_instance_deletes_the_activations_it_covers() {
    crate::on_rc_thread(revoking_an_instance_deletes_the_activations_it_covers_body);
}

async fn revoking_an_instance_deletes_the_activations_it_covers_body() {
    let rig = Rig::new(Some(&FILE.replace("optional = [\"exec\"]", "optional = [\"exec\", \"builtin.file:read\"]"))).await;
    let ctx = rig.create("c1").await;
    rig.d.kernel_db().lock().add_binding_activation(ctx, "builtin.file:read").unwrap();
    let r = rig.run(&["binding", "revoke", "builtin.file", &ctx.to_hex()], &live_root(&rig.d, ctx)).await;
    assert!(r.is_ok(), "{}", r.message());
    let db = rig.d.kernel_db().lock();
    assert!(db.binding_activations(ctx).unwrap().is_empty(), "the covered activation is gone");
    assert_eq!(db.binding_revocations(ctx).unwrap(), vec![Capability::Instance(InstanceId::new("builtin.file"))]);
}

/// Falsified by a refresh that reuses the create refusal: nothing is being
/// created, and the message must say what is true.
#[test]
fn refresh_on_an_unusable_file_does_not_claim_a_create() {
    crate::on_rc_thread(refresh_on_an_unusable_file_does_not_claim_a_create_body);
}

async fn refresh_on_an_unusable_file_does_not_claim_a_create_body() {
    let rig = Rig::new(Some(FILE)).await;
    let ctx = rig.create("c1").await;
    rig.write("this is not toml [[[");
    let r = rig.run(&["binding", "refresh", &ctx.to_hex()], &live_root(&rig.d, ctx)).await;
    assert!(matches!(r, KjResult::Err(_)), "{r:?}");
    assert!(r.message().contains("authority.toml") && r.message().contains("unusable"), "{}", r.message());
    assert!(!r.message().contains("created"), "{}", r.message());
    assert!(r.message().contains("nothing was changed"), "{}", r.message());
}

/// FILE with the projected shell tool also an optional entry.
fn file_with_shell_tool_optional() -> String {
    FILE.replace("optional = [\"exec\"]", "optional = [\"exec\", \"builtin.shell\"]")
}

/// Falsified by a `covers` that does not know a facade projects its tools:
/// revoking `facade:shell` would leave the `builtin.shell` activation behind.
#[test]
fn revoking_a_facade_deletes_the_activations_of_the_tools_it_projects() {
    crate::on_rc_thread(revoking_a_facade_deletes_the_activations_of_the_tools_it_projects_body);
}

async fn revoking_a_facade_deletes_the_activations_of_the_tools_it_projects_body() {
    let rig = Rig::new(Some(&file_with_shell_tool_optional())).await;
    let ctx = rig.create("c1").await;
    rig.d.kernel_db().lock().add_binding_activation(ctx, "builtin.shell").unwrap();
    let r = rig.run(&["binding", "revoke", "facade:shell", &ctx.to_hex()], &live_root(&rig.d, ctx)).await;
    assert!(r.is_ok(), "{}", r.message());
    let db = rig.d.kernel_db().lock();
    assert!(db.binding_activations(ctx).unwrap().is_empty(), "the projected tool's activation is gone");
    assert_eq!(db.binding_revocations(ctx).unwrap(), vec![Capability::Facade("shell".into())]);
}

/// Falsified by a `blocked_by` that ignores facade projection: a projected
/// tool would be allowed back while its facade stays revoked.
#[test]
fn a_revoked_facade_blocks_allowing_a_tool_it_projects() {
    crate::on_rc_thread(a_revoked_facade_blocks_allowing_a_tool_it_projects_body);
}

async fn a_revoked_facade_blocks_allowing_a_tool_it_projects_body() {
    let rig = Rig::new(Some(FILE)).await;
    let ctx = rig.create("c1").await;
    let root = live_root(&rig.d, ctx);
    assert!(rig.run(&["binding", "revoke", "facade:shell", &ctx.to_hex()], &root).await.is_ok());
    let r = rig.run(&["binding", "allow", "builtin.shell:run", &ctx.to_hex()], &root).await;
    assert!(matches!(r, KjResult::Err(_)), "{r:?}");
    assert!(r.message().contains("revoked") && r.message().contains("'facade:shell'"), "{}", r.message());
    assert!(!rig.effective(ctx).await.allows_tool(&InstanceId::new("builtin.shell"), "run"));
    // Allowing the facade lifts it, and the projected tool is back.
    assert!(rig.run(&["binding", "allow", "facade:shell", &ctx.to_hex()], &root).await.is_ok());
    assert!(rig.effective(ctx).await.allows_tool(&InstanceId::new("builtin.shell"), "run"));
}

/// Falsified by an Instance query that ignores projection: `revoke
/// builtin.shell` would claim the context does not hold it, instead of
/// naming the facade that keeps it allowed.
#[test]
fn revoking_a_projected_instance_names_the_facade_that_holds_it() {
    crate::on_rc_thread(revoking_a_projected_instance_names_the_facade_that_holds_it_body);
}

async fn revoking_a_projected_instance_names_the_facade_that_holds_it_body() {
    let rig = Rig::new(Some(FILE)).await;
    let ctx = rig.create("c1").await;
    assert!(rig.effective(ctx).await.is_allowed(&InstanceId::new("builtin.shell")), "a facade-only context holds the instance");
    let r = rig.run(&["binding", "revoke", "builtin.shell", &ctx.to_hex()], &live_root(&rig.d, ctx)).await;
    assert!(matches!(r, KjResult::Err(_)), "{r:?}");
    assert!(r.message().contains("facade:shell"), "{}", r.message());
    assert!(rig.d.kernel_db().lock().binding_revocations(ctx).unwrap().is_empty(), "an inert revoke is not stored");
}

/// Falsified by an exact-label revocation check: `builtin.file:read` would
/// come back while `builtin.file` stays revoked.
#[test]
fn a_broader_revocation_blocks_a_covered_allow() {
    crate::on_rc_thread(a_broader_revocation_blocks_a_covered_allow_body);
}

async fn a_broader_revocation_blocks_a_covered_allow_body() {
    let rig = Rig::new(Some(FILE)).await;
    let ctx = rig.create("c1").await;
    let root = live_root(&rig.d, ctx);
    assert!(rig.run(&["binding", "revoke", "builtin.file", &ctx.to_hex()], &root).await.is_ok());
    let r = rig.run(&["binding", "allow", "builtin.file:read", &ctx.to_hex()], &root).await;
    assert!(matches!(r, KjResult::Err(_)), "{r:?}");
    assert!(r.message().contains("revoked") && r.message().contains("'builtin.file'"), "{}", r.message());
    let r = rig.run(&["binding", "allow", "builtin.file:read", &ctx.to_hex()], &privileged(ctx)).await;
    assert!(r.is_ok() && r.message().contains("stays revoked"), "{r:?}");
    assert!(!rig.stored(ctx).allows(&Capability::Tool { instance: InstanceId::new("builtin.file"), tool: "read".into() }));
    // Allowing the broader entry lifts it.
    assert!(rig.run(&["binding", "allow", "builtin.file", &ctx.to_hex()], &root).await.is_ok());
    assert!(rig.effective(ctx).await.allows(&Capability::Instance(InstanceId::new("builtin.file"))));
}

/// Falsified by an activation check against the ceiling: `optional =
/// ["builtin.file"]` would let the console switch on one tool of it.
#[test]
fn activation_needs_the_exact_listed_entry() {
    crate::on_rc_thread(activation_needs_the_exact_listed_entry_body);
}

async fn activation_needs_the_exact_listed_entry_body() {
    let rig = Rig::new(Some(&file_with_file_optional())).await;
    let ctx = rig.create("c1").await;
    let root = live_root(&rig.d, ctx);
    let r = rig.run(&["binding", "allow", "builtin.file:read", &ctx.to_hex()], &root).await;
    assert!(matches!(r, KjResult::Err(_)), "{r:?}");
    assert!(r.message().contains("optional") && r.message().contains("'builtin.file'"), "names the listed entry: {}", r.message());
    assert!(rig.d.kernel_db().lock().binding_activations(ctx).unwrap().is_empty());
    let r = rig.run(&["binding", "allow", "builtin.file", &ctx.to_hex()], &root).await;
    assert!(r.is_ok(), "{}", r.message());
    assert!(rig.effective(ctx).await.allows(&Capability::Instance(InstanceId::new("builtin.file"))));
}

/// Falsified by a ceiling that counts any covered activation row.
#[test]
fn the_ceiling_counts_only_an_exactly_listed_activation() {
    crate::on_rc_thread(the_ceiling_counts_only_an_exactly_listed_activation_body);
}

async fn the_ceiling_counts_only_an_exactly_listed_activation_body() {
    let rig = Rig::new(Some(&file_with_file_optional())).await;
    let ctx = rig.create("c1").await;
    {
        let mut db = rig.d.kernel_db().lock();
        db.add_binding_activation(ctx, "builtin.file:read").unwrap();
        let mut held = db.get_context_binding(ctx).unwrap().unwrap();
        held.ceiling = None;
        held.grant(Capability::Tool { instance: InstanceId::new("builtin.file"), tool: "read".into() });
        db.upsert_context_binding(ctx, &held).unwrap();
    }
    let held = rig.d.kernel_db().lock().get_context_binding(ctx).unwrap().unwrap();
    assert!(!held.allows(&Capability::Tool { instance: InstanceId::new("builtin.file"), tool: "read".into() }));
}

/// A check that reads the file, as every enforcement point does.
fn observe(rig: &Rig, ctx: ContextId) -> ContextToolBinding {
    rig.d.kernel_db().lock().get_context_binding(ctx).unwrap().unwrap()
}

/// Falsified by an activation that survives its entry leaving `optional`: it
/// would switch the entry back on when the file lists it again.
#[test]
fn an_activation_does_not_survive_the_entry_leaving_optional() {
    crate::on_rc_thread(an_activation_does_not_survive_the_entry_leaving_optional_body);
}

async fn an_activation_does_not_survive_the_entry_leaving_optional_body() {
    for gone in [file_with_exec_granted(), FILE.replace("optional = [\"exec\"]", "optional = []")] {
        let rig = Rig::new(Some(FILE)).await;
        let ctx = rig.create("c1").await;
        assert!(rig.run(&["binding", "allow", "exec", &ctx.to_hex()], &live_root(&rig.d, ctx)).await.is_ok());
        assert!(observe(&rig, ctx).allows(&Capability::Exec));
        rig.write(&gone);
        observe(&rig, ctx);
        assert!(rig.d.kernel_db().lock().binding_activations(ctx).unwrap().is_empty(), "the observed change deleted the row");
        rig.write(FILE);
        assert!(!observe(&rig, ctx).allows(&Capability::Exec), "re-listed: off until the console activates it again");
        let r = rig.run(&["binding", "allow", "exec", &ctx.to_hex()], &live_root(&rig.d, ctx)).await;
        assert!(r.is_ok(), "{}", r.message());
        assert!(observe(&rig, ctx).allows(&Capability::Exec));
    }
}

/// Falsified by a prune that runs only on a changed cache: the first load
/// after a restart has an empty cache and a file that already lost the entry.
#[test]
fn the_first_load_after_start_prunes_stale_activations() {
    crate::on_rc_thread(the_first_load_after_start_prunes_stale_activations_body);
}

async fn the_first_load_after_start_prunes_stale_activations_body() {
    let rig = Rig::new(Some(&file_with_exec_granted())).await;
    let ctx = rig.create("c1").await;
    rig.d.kernel_db().lock().add_binding_activation(ctx, "exec").unwrap();
    rig.d.kernel_db().lock().set_authority(Arc::new(AuthorityService::with_root(rig.root.path())));
    observe(&rig, ctx);
    assert!(rig.d.kernel_db().lock().binding_activations(ctx).unwrap().is_empty());
    observe(&rig, ctx);
    assert!(rig.d.kernel_db().lock().binding_activations(ctx).unwrap().is_empty(), "idempotent");
}

/// The window the doc names: a change reverted before any check is not seen.
#[test]
fn an_edit_reverted_before_any_check_is_not_seen() {
    crate::on_rc_thread(an_edit_reverted_before_any_check_is_not_seen_body);
}

async fn an_edit_reverted_before_any_check_is_not_seen_body() {
    let rig = Rig::new(Some(FILE)).await;
    let ctx = rig.create("c1").await;
    assert!(rig.run(&["binding", "allow", "exec", &ctx.to_hex()], &live_root(&rig.d, ctx)).await.is_ok());
    observe(&rig, ctx);
    rig.write(&file_with_exec_granted());
    rig.write(FILE);
    assert!(observe(&rig, ctx).allows(&Capability::Exec), "no check saw the file without the entry");
}

/// Falsified by a refusal that echoes the authority file's text to the caller.
#[test]
fn an_unusable_file_refusal_does_not_echo_its_contents() {
    crate::on_rc_thread(an_unusable_file_refusal_does_not_echo_its_contents_body);
}

async fn an_unusable_file_refusal_does_not_echo_its_contents_body() {
    let rig = Rig::new(Some("version = 1\n[native]\ngrants = [\"SENTINEL-c0ffee:\"]\n")).await;
    let r = rig.try_create("leak").await;
    assert!(matches!(r, KjResult::Err(_)), "{r:?}");
    assert!(r.message().contains("unusable") && r.message().contains("authority.toml"), "{}", r.message());
    assert!(!r.message().contains("SENTINEL-c0ffee"), "{}", r.message());
}

/// Falsified by a symlinked character directory that converts or grants.
#[test]
fn a_symlinked_character_directory_grants_nothing() {
    crate::on_rc_thread(a_symlinked_character_directory_grants_nothing_body);
}

async fn a_symlinked_character_directory_grants_nothing_body() {
    let rig = Rig::new(None).await;
    let out = tempfile::tempdir().unwrap();
    std::fs::write(out.path().join("authority.toml"), FILE).unwrap();
    std::os::unix::fs::symlink(out.path(), rig.root.path().join(TEST_PERFORMER)).unwrap();
    let r = rig.try_create("linked").await;
    assert!(matches!(r, KjResult::Err(_)), "a planted file must not create a context: {r:?}");
    assert!(r.message().contains("unusable"), "{}", r.message());
    assert!(rig.d.kernel_db().lock().find_context_by_label("linked").unwrap().is_none());
}

// ── the grant basis and durable removal ─────────────────────────────────

impl Rig {
    pub fn basis(&self, ctx: ContextId) -> Vec<String> {
        let mut labels: Vec<String> =
            self.d.kernel_db().lock().binding_basis(ctx).unwrap().iter().map(crate::kj::binding::cap_label).collect();
        labels.sort();
        labels
    }
}

const COMPANION_FILE: &str = r#"version = 1

[native]
grants = ["facade:shell", "facade:shell_readonly", "drift", "fork"]
"#;

/// The `kj` lines of the shipped companion fork script, as argv.
fn companion_fork_script() -> Vec<Vec<String>> {
    include_str!("../../../../assets/defaults/rc/companion/fork/S25-binding.kai")
        .lines()
        .filter_map(|l| l.trim().strip_prefix("kj binding "))
        .map(|rest| rest.split_whitespace().map(|w| s(w.trim_matches('"'))).chain(std::iter::empty()).collect::<Vec<_>>())
        .map(|mut argv| {
            argv.insert(0, s("binding"));
            argv
        })
        .collect()
}

/// Falsified by an rc allow that needs the context to hold the entry: the
/// script resets first, so every check-in fork of a converted companion fails.
#[test]
fn the_companion_fork_script_works_on_a_converted_context() {
    crate::on_rc_thread(the_companion_fork_script_works_on_a_converted_context_body);
}

async fn the_companion_fork_script_works_on_a_converted_context_body() {
    let rig = Rig::new(Some(COMPANION_FILE)).await;
    let src = rig.create("c1").await;
    rig.d.block_store().create_document(src, crate::DocKind::Conversation, None).ok();
    let script = companion_fork_script();
    assert_eq!(script.len(), 2, "the shipped script is a reset and an allow: {script:?}");
    let r = rig.run(&["fork", "--name", "child"], &privileged(src)).await;
    assert!(r.is_ok(), "{}", r.message());
    let child = rig.d.kernel_db().lock().resolve_context("child").unwrap();
    for ctx in [child, src] {
        for argv in &script {
            let argv: Vec<&str> = argv.iter().map(String::as_str).collect();
            let r = rig.run(&argv, &privileged(ctx)).await;
            assert!(r.is_ok(), "{argv:?}: {}", r.message());
        }
        assert_eq!(rig.stored(ctx).capabilities(), vec![Capability::Facade("shell_readonly".into())], "exactly that entry");
        assert!(!rig.effective(ctx).await.allows(&Capability::Drift));
    }
}

/// Falsified by a basis that is not rewritten at refresh (the entry the file
/// gained never becomes allowable by rc), or by one taken from the file as it
/// is now rather than as it was written into the context.
#[test]
fn a_gained_grant_is_refused_after_a_reset_until_refresh() {
    crate::on_rc_thread(a_gained_grant_is_refused_after_a_reset_until_refresh_body);
}

async fn a_gained_grant_is_refused_after_a_reset_until_refresh_body() {
    let rig = Rig::new(Some(&file_without_editor())).await;
    let ctx = rig.create("c1").await;
    assert!(!rig.basis(ctx).contains(&s("editor")));
    rig.write(FILE);
    let rc = privileged(ctx);
    assert!(rig.run(&["binding", "reset"], &rc).await.is_ok());
    let r = rig.run(&["binding", "allow", "editor"], &rc).await;
    assert!(matches!(r, KjResult::Err(_)) && r.message().contains("binding refresh"), "{r:?}");
    let r = rig.run(&["binding", "allow", "fork"], &rc).await;
    assert!(r.is_ok(), "a basis entry reset-then-allow works: {}", r.message());

    rig.refresh_as_root(ctx).await;
    assert!(rig.basis(ctx).contains(&s("editor")), "refresh rewrites the basis from the file");
    assert!(rig.run(&["binding", "reset"], &rc).await.is_ok());
    let r = rig.run(&["binding", "allow", "editor"], &rc).await;
    assert!(r.is_ok(), "{}", r.message());
    assert!(rig.stored(ctx).allows(&Capability::Editor));
}

/// Falsified by a stored binding the observed removal leaves alone: the
/// cached or stored `drift` is live again the moment the file lists it.
#[test]
fn a_removed_entry_stays_removed_when_the_file_adds_it_back() {
    crate::on_rc_thread(a_removed_entry_stays_removed_when_the_file_adds_it_back_body);
}

async fn a_removed_entry_stays_removed_when_the_file_adds_it_back_body() {
    let rig = Rig::new(Some(FILE)).await;
    let ctx = rig.create("c1").await;
    assert!(rig.effective(ctx).await.allows(&Capability::Drift), "held, and the broker cache is warm");
    assert!(rig.basis(ctx).contains(&s("drift")));

    rig.write(&FILE.replace("\"drift\", ", ""));
    assert!(!rig.effective(ctx).await.allows(&Capability::Drift));
    assert!(!rig.stored(ctx).allows(&Capability::Drift), "the observed removal is durable");
    assert!(!rig.basis(ctx).contains(&s("drift")));
    assert!(rig.stored(ctx).allows(&Capability::Fork), "nothing else was touched");

    rig.write(FILE);
    assert!(!rig.effective(ctx).await.allows(&Capability::Drift), "re-adding does not revive it");
    assert!(!rig.stored(ctx).allows(&Capability::Drift));
    let r = rig.run(&["binding", "allow", "drift"], &privileged(ctx)).await;
    assert!(matches!(r, KjResult::Err(_)) && r.message().contains("binding refresh"), "{r:?}");

    rig.refresh_as_root(ctx).await;
    assert!(rig.effective(ctx).await.allows(&Capability::Drift), "refresh brings it back");
    assert!(rig.basis(ctx).contains(&s("drift")));
}

/// Falsified by a prune that adds, or that treats an `optional` entry as
/// removed: narrowing keeps everything the file still lists.
#[test]
fn the_removal_prune_keeps_what_the_file_still_lists() {
    crate::on_rc_thread(the_removal_prune_keeps_what_the_file_still_lists_body);
}

async fn the_removal_prune_keeps_what_the_file_still_lists_body() {
    let rig = Rig::new(Some(FILE)).await;
    let ctx = rig.create("c1").await;
    assert!(rig.run(&["binding", "allow", "exec", &ctx.to_hex()], &live_root(&rig.d, ctx)).await.is_ok());
    let before = rig.stored(ctx).capabilities();
    rig.write(&format!("{FILE}\n# a comment changes the bytes\n"));
    observe(&rig, ctx);
    let mut after = rig.stored(ctx).capabilities();
    let mut before = before;
    before.sort_by_key(crate::kj::binding::cap_label);
    after.sort_by_key(crate::kj::binding::cap_label);
    assert_eq!(before, after, "an unrelated change removes nothing");

    // An entry demoted from grants to optional, never activated, is gone
    // from the stored binding and the basis once observed, so promoting it
    // back cannot restore it, by check or by rc, before a refresh. The
    // activated optional `exec` stays.
    rig.write(&FILE.replace("\"transport\"]", "]").replace("optional = [\"exec\"]", "optional = [\"exec\", \"transport\"]"));
    observe(&rig, ctx);
    assert!(!rig.effective(ctx).await.allows(&Capability::Transport), "dark until activated");
    assert!(!rig.stored(ctx).allows(&Capability::Transport), "a demoted, unactivated entry is pruned");
    assert!(!rig.basis(ctx).contains(&s("transport")), "the basis keeps grants only");
    assert!(rig.stored(ctx).allows(&Capability::Exec), "an activated optional entry stays");
    rig.write(FILE);
    observe(&rig, ctx);
    assert!(!rig.effective(ctx).await.allows(&Capability::Transport), "promoting back does not revive it");
    let r = rig.run(&["binding", "allow", "transport"], &privileged(ctx)).await;
    assert!(matches!(r, KjResult::Err(_)) && r.message().contains("binding refresh"), "{r:?}");
    rig.refresh_as_root(ctx).await;
    assert!(rig.effective(ctx).await.allows(&Capability::Transport), "refresh brings it back");
}

/// Falsified by a lazy seed that never happens: a context from before the
/// basis table is reset by its own rc script and cannot be repaired.
#[test]
fn a_context_with_no_basis_rows_is_seeded_from_its_stored_entries() {
    crate::on_rc_thread(a_context_with_no_basis_rows_is_seeded_from_its_stored_entries_body);
}

async fn a_context_with_no_basis_rows_is_seeded_from_its_stored_entries_body() {
    let rig = Rig::new(Some(FILE)).await;
    let ctx = rig.create("c1").await;
    rig.d.kernel_db().lock().clear_binding_basis_for_test(ctx).unwrap();
    assert!(rig.basis(ctx).is_empty(), "the simulated old database");
    let rc = privileged(ctx);
    assert!(rig.run(&["binding", "reset"], &rc).await.is_ok());
    let r = rig.run(&["binding", "allow", "fork"], &rc).await;
    assert!(r.is_ok(), "the held entry is the context's basis: {}", r.message());
    assert_eq!(rig.stored(ctx).capabilities(), vec![Capability::Fork]);
    let r = rig.run(&["binding", "allow", "exec"], &rc).await;
    assert!(matches!(r, KjResult::Err(_)), "seeding never goes above grants: {r:?}");
}

// ── unusable file, partial writes ───────────────────────────────────────

/// Narrowing needs no file: `reset` and `revoke` on a converted context pass
/// when the file is missing or broken, and a revoke is still recorded;
/// widening keeps failing closed and names the file. Falsified by a verb
/// that reads the file to narrow.
#[test]
fn narrowing_passes_on_an_unusable_file_and_widening_does_not() {
    crate::on_rc_thread(narrowing_passes_on_an_unusable_file_and_widening_does_not_body);
}

async fn narrowing_passes_on_an_unusable_file_and_widening_does_not_body() {
    for unusable in [None, Some("version = 9\n")] {
        let rig = Rig::new(Some(FILE)).await;
        let ctx = rig.create("c1").await;
        let root = live_root(&rig.d, ctx);
        let path = rig.root.path().join(TEST_PERFORMER).join("authority.toml");
        match unusable {
            None => std::fs::remove_file(&path).unwrap(),
            Some(text) => std::fs::write(&path, text).unwrap(),
        }
        let r = rig.run(&["binding", "revoke", "fork", &ctx.to_hex()], &root).await;
        assert!(r.is_ok(), "{unusable:?}: revoke narrows: {}", r.message());
        assert_eq!(rig.d.kernel_db().lock().binding_revocations(ctx).unwrap(), vec![Capability::Fork], "{unusable:?}");
        assert!(!rig.stored(ctx).allows(&Capability::Fork));
        let r = rig.run(&["binding", "reset"], &privileged(ctx)).await;
        assert!(r.is_ok(), "{unusable:?}: reset narrows: {}", r.message());
        assert!(rig.stored(ctx).capabilities().is_empty());
        for argv in [vec!["binding", "allow", "drift"], vec!["binding", "refresh"]] {
            let r = rig.run(&argv, &root).await;
            assert!(matches!(r, KjResult::Err(_)) && r.message().contains("authority.toml"), "{unusable:?} {argv:?}: {r:?}");
        }
        assert!(rig.stored(ctx).capabilities().is_empty(), "widening wrote nothing");
    }
}

/// Refresh writes the binding and the basis together: a failed basis write
/// leaves the old binding and the old basis. Falsified by a basis written
/// after the binding outside its transaction.
#[test]
fn a_refresh_whose_basis_write_fails_leaves_no_half_state() {
    crate::on_rc_thread(a_refresh_whose_basis_write_fails_leaves_no_half_state_body);
}

async fn a_refresh_whose_basis_write_fails_leaves_no_half_state_body() {
    let rig = Rig::new(Some(&file_without_editor())).await;
    let ctx = rig.create("c1").await;
    let (stored, basis) = (rig.stored(ctx).capabilities(), rig.basis(ctx));
    rig.write(FILE);
    rig.d.kernel_db().lock().fail_binding_basis_writes_for_test().unwrap();
    let r = rig.run(&["binding", "refresh", &ctx.to_hex()], &live_root(&rig.d, ctx)).await;
    assert!(matches!(r, KjResult::Err(_)) && r.message().contains("simulated basis failure"), "{r:?}");
    assert_eq!(rig.stored(ctx).capabilities(), stored, "the binding was not rewritten");
    assert_eq!(rig.basis(ctx), basis, "the basis is as it was");
    assert!(!rig.effective(ctx).await.allows(&Capability::Editor), "the broker cache agrees");
}

/// `write_binding_basis` alone is one unit: a failed insert keeps the old rows.
#[test]
fn a_failed_basis_write_keeps_the_old_basis() {
    crate::on_rc_thread(a_failed_basis_write_keeps_the_old_basis_body);
}

async fn a_failed_basis_write_keeps_the_old_basis_body() {
    let rig = Rig::new(Some(FILE)).await;
    let ctx = rig.create("c1").await;
    let before = rig.basis(ctx);
    assert!(!before.is_empty());
    let db = rig.d.kernel_db().lock();
    db.fail_binding_basis_writes_for_test().unwrap();
    let mut grants = ContextToolBinding::new();
    grants.grant(Capability::Drive);
    assert!(db.write_binding_basis(ctx, &grants).is_err());
    drop(db);
    assert_eq!(rig.basis(ctx), before, "the delete rolled back with the failed insert");
}

// ── context-servers ─────────────────────────────────────────────────────

/// `FILE` plus the `context-servers` entry as a grant (native) and as an
/// optional entry (client).
const FILE_CONTEXT_SERVERS: &str = r#"version = 1

[native]
grants = ["facade:shell", "builtin.file", "fork", "context-servers"]

[client]
grants = ["cc"]
optional = ["context-servers"]
"#;

fn scoped_id(ctx: ContextId, name: &str) -> InstanceId {
    InstanceId::new(format!("context.{}.{name}", ctx.to_hex()))
}

/// Falsified by a file that cannot admit a client-declared server: the bind
/// `declare_here` makes is refused naming the file, and with `context-servers`
/// listed it passes for this context's own instance only.
#[test]
fn context_servers_lets_a_context_hold_its_own_declared_servers() {
    crate::on_rc_thread(context_servers_lets_a_context_hold_its_own_declared_servers_body);
}

async fn context_servers_lets_a_context_hold_its_own_declared_servers_body() {
    // Without the entry: refused, naming the file.
    let without = Rig::new(Some(FILE)).await;
    let c0 = without.create("c0").await;
    let err = without.d.kernel().broker().bind(c0, scoped_id(c0, "srv")).await.unwrap_err().to_string();
    assert!(err.contains("authority"), "{err}");

    let rig = Rig::new(Some(FILE_CONTEXT_SERVERS)).await;
    let ctx = rig.create("c1").await;
    let other = rig.create("c2").await;
    let broker = rig.d.kernel().broker().clone();
    let mine = scoped_id(ctx, "srv");
    broker.bind(ctx, mine.clone()).await.expect("own scoped server is under the ceiling");
    let eff = rig.effective(ctx).await;
    assert!(eff.is_allowed(&mine) && eff.allows_tool(&mine, "t"));
    // Another context's instance: refused to bind, and never allowed.
    let theirs = scoped_id(other, "srv");
    assert!(broker.bind(ctx, theirs.clone()).await.is_err(), "another context's server is above the ceiling");
    assert!(!rig.effective(ctx).await.is_allowed(&theirs));
    // `*` stays out of it, and so does every non-scoped instance.
    assert!(broker.bind(ctx, InstanceId::new("builtin.block")).await.is_err());
    // Even if a row for the other context's instance is forced into the
    // stored binding, the ceiling cuts it.
    {
        let mut db = rig.d.kernel_db().lock();
        let mut forced = db.get_context_binding(ctx).unwrap().unwrap();
        forced.ceiling = None;
        forced.grant(Capability::Instance(theirs.clone()));
        db.upsert_context_binding(ctx, &forced).unwrap();
    }
    broker.forget_cached_bindings_for_test().await;
    let eff = rig.effective(ctx).await;
    assert!(!eff.is_allowed(&theirs) && eff.is_allowed(&mine));
    assert!(eff.cut_by_ceiling().contains(&Capability::Instance(theirs)));
}

/// Falsified by a fork child that keeps, or may use, its parent's
/// context-scoped server.
#[test]
fn a_fork_child_cannot_use_the_parents_scoped_server() {
    crate::on_rc_thread(a_fork_child_cannot_use_the_parents_scoped_server_body);
}

async fn a_fork_child_cannot_use_the_parents_scoped_server_body() {
    let rig = Rig::new(Some(FILE_CONTEXT_SERVERS)).await;
    let src = rig.create("c1").await;
    rig.d.block_store().create_document(src, crate::DocKind::Conversation, None).ok();
    let mine = scoped_id(src, "srv");
    rig.d.kernel().broker().bind(src, mine.clone()).await.unwrap();
    assert!(rig.effective(src).await.is_allowed(&mine));
    let r = rig.run(&["fork", "--name", "child"], &privileged(src)).await;
    assert!(r.is_ok(), "{}", r.message());
    let child = rig.d.kernel_db().lock().resolve_context("child").unwrap();
    assert!(!rig.stored(child).allowed_instances.contains(&mine), "the grant does not follow the fork");
    assert!(!rig.effective(child).await.is_allowed(&mine));
    // Forced in, the child's ceiling still refuses the parent's id.
    assert!(rig.d.kernel().broker().bind(child, mine.clone()).await.is_err());
    assert!(rig.d.kernel().broker().bind(child, scoped_id(child, "srv")).await.is_ok(), "its own are fine");
}

/// Falsified by revocation that does not know what `context-servers` covers:
/// the broad revoke denies every own scoped server across refresh, the
/// instance revoke denies one, and a session release records nothing.
#[test]
fn revoking_context_servers_is_recorded_and_survives_refresh() {
    crate::on_rc_thread(revoking_context_servers_is_recorded_and_survives_refresh_body);
}

async fn revoking_context_servers_is_recorded_and_survives_refresh_body() {
    let rig = Rig::new(Some(FILE_CONTEXT_SERVERS)).await;
    let ctx = rig.create("c1").await;
    let broker = rig.d.kernel().broker().clone();
    let (a, b) = (scoped_id(ctx, "a"), scoped_id(ctx, "b"));
    broker.bind(ctx, a.clone()).await.unwrap();
    broker.bind(ctx, b.clone()).await.unwrap();

    // Instance revoke: just that one.
    let r = rig.run(&["binding", "revoke", a.as_str()], &privileged(ctx)).await;
    assert!(r.is_ok(), "{}", r.message());
    let eff = rig.effective(ctx).await;
    assert!(!eff.is_allowed(&a) && eff.is_allowed(&b));

    // Session release: no revocation recorded, and the next attach succeeds.
    broker.release_grant(ctx, &b).await.unwrap();
    let labels: Vec<String> = rig.d.kernel_db().lock().binding_revocations(ctx).unwrap().iter().map(crate::kj::binding::cap_label).collect();
    assert_eq!(labels, vec![a.as_str().to_string()], "release records no revocation");
    broker.bind(ctx, b.clone()).await.expect("re-attach after release");

    // Broad revoke: every own scoped server, recorded, kept across refresh.
    let r = rig.run(&["binding", "revoke", "context-servers"], &privileged(ctx)).await;
    assert!(r.is_ok(), "{}", r.message());
    assert!(rig.d.kernel_db().lock().binding_revocations(ctx).unwrap().contains(&Capability::ContextServers));
    let eff = rig.effective(ctx).await;
    assert!(!eff.is_allowed(&a) && !eff.is_allowed(&b) && !eff.allows_tool(&b, "t"));
    assert!(!eff.allows(&Capability::ContextServers));
    rig.refresh_as_root(ctx).await;
    let eff = rig.effective(ctx).await;
    assert!(!eff.is_allowed(&b) && !eff.allows(&Capability::ContextServers), "still denied after refresh");
    let err = broker.bind(ctx, scoped_id(ctx, "c")).await.unwrap_err().to_string();
    assert!(err.contains("revoked"), "{err}");
}

/// A scoped server that advertises one tool `t`, for tests that watch the
/// broker's roster notifications.
struct ScopedTool {
    id: InstanceId,
}

#[async_trait::async_trait]
impl crate::mcp::McpServerLike for ScopedTool {
    fn instance_id(&self) -> &InstanceId {
        &self.id
    }
    async fn list_tools(&self, _ctx: &crate::mcp::CallContext) -> crate::mcp::McpResult<Vec<crate::mcp::KernelTool>> {
        Ok(vec![crate::mcp::KernelTool {
            instance: self.id.clone(),
            name: "t".into(),
            description: None,
            input_schema: serde_json::json!({ "type": "object" }),
        }])
    }
    async fn call_tool(
        &self,
        _params: crate::mcp::KernelCallParams,
        _ctx: &crate::mcp::CallContext,
        _cancel: tokio_util::sync::CancellationToken,
    ) -> crate::mcp::McpResult<crate::mcp::KernelToolResult> {
        Err(crate::mcp::McpError::Unsupported)
    }
    fn notifications(&self) -> tokio::sync::broadcast::Receiver<crate::mcp::ServerNotification> {
        let (_tx, rx) = tokio::sync::broadcast::channel(1);
        rx
    }
}

/// Falsified by an allow gate that checks the file's table without the
/// target context: `context-servers` would never admit the context's own
/// scoped instance, so a revoked one could never be lifted.
#[test]
fn a_person_lifts_a_scoped_revocation_and_the_server_binds_again() {
    crate::on_rc_thread(a_person_lifts_a_scoped_revocation_and_the_server_binds_again_body);
}

async fn a_person_lifts_a_scoped_revocation_and_the_server_binds_again_body() {
    let rig = Rig::new(Some(FILE_CONTEXT_SERVERS)).await;
    let ctx = rig.create("c1").await;
    let other = rig.create("c2").await;
    let broker = rig.d.kernel().broker().clone();
    let (a, b) = (scoped_id(ctx, "a"), scoped_id(ctx, "b"));
    broker.bind(ctx, a.clone()).await.unwrap();
    broker.bind(ctx, b.clone()).await.unwrap();
    let root = live_root(&rig.d, ctx);

    let r = rig.run(&["binding", "revoke", a.as_str()], &privileged(ctx)).await;
    assert!(r.is_ok(), "{}", r.message());
    assert!(!rig.effective(ctx).await.is_allowed(&a));
    // A person's allow lifts it, and the server binds again.
    let r = rig.run(&["binding", "allow", a.as_str(), &ctx.to_hex()], &root).await;
    assert!(r.is_ok(), "{}", r.message());
    assert!(rig.d.kernel_db().lock().binding_revocations(ctx).unwrap().is_empty(), "the revocation is lifted");
    assert!(rig.effective(ctx).await.is_allowed(&a), "allowed again");
    broker.bind(ctx, a.clone()).await.expect("binds again");

    // Another context's scoped instance stays above the file.
    let theirs = scoped_id(other, "srv");
    let r = rig.run(&["binding", "allow", theirs.as_str(), &ctx.to_hex()], &root).await;
    assert!(matches!(r, KjResult::Err(_)), "{r:?}");
    assert!(r.message().contains("above"), "{}", r.message());

    // A standing `context-servers` revocation blocks an allow of one instance
    // and names the entry to allow first.
    assert!(rig.run(&["binding", "revoke", a.as_str()], &privileged(ctx)).await.is_ok());
    assert!(rig.run(&["binding", "revoke", "context-servers"], &privileged(ctx)).await.is_ok());
    let r = rig.run(&["binding", "allow", a.as_str(), &ctx.to_hex()], &root).await;
    assert!(matches!(r, KjResult::Err(_)), "{r:?}");
    assert!(r.message().contains("allow 'context-servers' first"), "{}", r.message());
    assert!(rig.run(&["binding", "allow", "context-servers", &ctx.to_hex()], &root).await.is_ok());
    assert!(rig.run(&["binding", "allow", a.as_str(), &ctx.to_hex()], &root).await.is_ok());
    assert!(rig.effective(ctx).await.is_allowed(&a));
}

/// Falsified by an `optional` context-servers that admits an allow before
/// the entry is activated, or one that refuses after.
#[test]
fn an_optional_context_servers_must_be_activated_before_a_scoped_allow() {
    crate::on_rc_thread(an_optional_context_servers_must_be_activated_before_a_scoped_allow_body);
}

async fn an_optional_context_servers_must_be_activated_before_a_scoped_allow_body() {
    let rig = Rig::new(Some(FILE_CONTEXT_SERVERS)).await;
    let supervisor = register_rooted_context(&rig.d, Some("senpai"), PrincipalId::new());
    let row = new_row("session");
    let ctx = row.context_id;
    {
        let db = rig.d.kernel_db().lock();
        db.settle_authority(rig.performer).unwrap();
        db.in_transaction(|db| {
            insert_new_context_rows(db, &row, CharacterPlacement::Session { performer: rig.performer, supervisor })
        })
        .unwrap();
    }
    let root = live_root(&rig.d, ctx);
    let mine = scoped_id(ctx, "srv");
    let r = rig.run(&["binding", "allow", mine.as_str(), &ctx.to_hex()], &root).await;
    assert!(matches!(r, KjResult::Err(_)), "{r:?}");
    assert!(r.message().contains("'context-servers'"), "names the entry to allow: {}", r.message());
    assert!(rig.run(&["binding", "allow", "context-servers", &ctx.to_hex()], &root).await.is_ok());
    let broker = rig.d.kernel().broker().clone();
    broker.bind(ctx, mine.clone()).await.unwrap();
    assert!(rig.run(&["binding", "revoke", mine.as_str()], &privileged(ctx)).await.is_ok());
    let r = rig.run(&["binding", "allow", mine.as_str(), &ctx.to_hex()], &root).await;
    assert!(r.is_ok(), "activated, so the person's allow lifts it: {}", r.message());
    assert!(rig.effective(ctx).await.is_allowed(&mine));
}

/// Falsified by a revocation of `context-servers` that diffs against the
/// binding read before the revocation was recorded: the tools go dark with
/// no ToolRemoved.
#[test]
fn revoking_context_servers_announces_the_tools_it_removes() {
    crate::on_rc_thread(revoking_context_servers_announces_the_tools_it_removes_body);
}

async fn revoking_context_servers_announces_the_tools_it_removes_body() {
    let rig = Rig::new(Some(FILE_CONTEXT_SERVERS)).await;
    let ctx = rig.create("c1").await;
    let broker = rig.d.kernel().broker().clone();
    broker.set_documents(rig.d.block_store().clone()).await;
    let mine = scoped_id(ctx, "srv");
    broker
        .register_silently(Arc::new(ScopedTool { id: mine.clone() }), crate::mcp::InstancePolicy::default())
        .await
        .unwrap();
    rig.d
        .block_store()
        .insert_block_as(
            ctx, None, None, kaijutsu_types::Role::Model, kaijutsu_types::BlockKind::Text,
            "earlier reply", kaijutsu_types::Status::Done, kaijutsu_types::ContentType::Plain, None,
        )
        .unwrap();
    broker.bind(ctx, mine.clone()).await.unwrap();
    assert!(rig.effective(ctx).await.allows_tool(&mine, "t"));
    let notifications = || -> Vec<kaijutsu_types::NotificationKind> {
        let filter = kaijutsu_types::BlockFilter { kinds: vec![kaijutsu_types::BlockKind::Notification], ..Default::default() };
        rig.d
            .block_store()
            .query_blocks(ctx, &filter)
            .unwrap_or_default()
            .into_iter()
            .filter_map(|b| b.notification.map(|n| n.kind))
            .collect()
    };
    assert!(notifications().contains(&kaijutsu_types::NotificationKind::ToolAdded), "the bind was announced: {:?}", notifications());
    let r = rig.run(&["binding", "revoke", "context-servers"], &privileged(ctx)).await;
    assert!(r.is_ok(), "{}", r.message());
    assert!(!rig.effective(ctx).await.allows_tool(&mine, "t"));
    assert!(
        notifications().contains(&kaijutsu_types::NotificationKind::ToolRemoved),
        "revoking context-servers removed the tool, so the model hears of it: {:?}",
        notifications()
    );
}

/// Falsified by a bind that only checks entries absent from the stored set:
/// a revoked instance whose row is still stored reports success while every
/// tool is denied.
#[test]
fn bind_refuses_a_stored_instance_a_standing_revocation_covers() {
    crate::on_rc_thread(bind_refuses_a_stored_instance_a_standing_revocation_covers_body);
}

async fn bind_refuses_a_stored_instance_a_standing_revocation_covers_body() {
    let rig = Rig::new(Some(FILE_CONTEXT_SERVERS)).await;
    let ctx = rig.create("c1").await;
    let broker = rig.d.kernel().broker().clone();
    let mine = scoped_id(ctx, "srv");
    broker.bind(ctx, mine.clone()).await.unwrap();
    assert!(rig.run(&["binding", "revoke", "context-servers"], &privileged(ctx)).await.is_ok());
    assert!(rig.stored(ctx).allowed_instances.contains(&mine), "the broad revocation keeps the stored row");
    let err = broker.bind(ctx, mine.clone()).await.expect_err("the row is stored, but revoked").to_string();
    assert!(err.contains("revoked") && err.contains("`kj binding allow`"), "{err}");
}

/// Falsified by an activation prune that uses the unscoped `covers`: an
/// activation of a concrete own scoped id survives a `context-servers`
/// revocation.
#[test]
fn revoking_context_servers_deletes_an_activation_of_an_own_scoped_id() {
    crate::on_rc_thread(revoking_context_servers_deletes_an_activation_of_an_own_scoped_id_body);
}

async fn revoking_context_servers_deletes_an_activation_of_an_own_scoped_id_body() {
    let rig = Rig::new(Some(FILE_CONTEXT_SERVERS)).await;
    let ctx = rig.create("c1").await;
    let mine = scoped_id(ctx, "srv");
    let db = rig.d.kernel_db().lock();
    db.add_binding_activation(ctx, mine.as_str()).unwrap();
    assert!(db.binding_activations(ctx).unwrap().contains(&Capability::Instance(mine.clone())));
    db.add_binding_revocation(ctx, "context-servers").unwrap();
    assert!(
        !db.binding_activations(ctx).unwrap().contains(&Capability::Instance(mine)),
        "context-servers covers the context's own scoped id"
    );
}

/// Falsified by an `optional` entry that counts before it is activated.
#[test]
fn optional_context_servers_counts_only_after_activation() {
    crate::on_rc_thread(optional_context_servers_counts_only_after_activation_body);
}

async fn optional_context_servers_counts_only_after_activation_body() {
    let rig = Rig::new(Some(FILE_CONTEXT_SERVERS)).await;
    // The [client] table lists it as optional; make a client-placed context.
    let supervisor = register_rooted_context(&rig.d, Some("senpai"), PrincipalId::new());
    let row = new_row("session");
    let ctx = row.context_id;
    {
        let db = rig.d.kernel_db().lock();
        db.settle_authority(rig.performer).unwrap();
        db.in_transaction(|db| {
            insert_new_context_rows(db, &row, CharacterPlacement::Session { performer: rig.performer, supervisor })
        })
        .unwrap();
    }
    let broker = rig.d.kernel().broker().clone();
    let mine = scoped_id(ctx, "srv");
    assert!(broker.bind(ctx, mine.clone()).await.is_err(), "optional and not activated");
    let r = rig.run(&["binding", "allow", "context-servers", &ctx.to_hex()], &live_root(&rig.d, ctx)).await;
    assert!(r.is_ok(), "{}", r.message());
    broker.bind(ctx, mine.clone()).await.expect("activated");
    assert!(rig.effective(ctx).await.is_allowed(&mine));
}

// ── delivery honors the effective binding ───────────────────────────────

/// A server with one text resource at `file:///a`, whose notifications a test
/// sends by hand and whose upstream subscribe and resource read can be held
/// open, so a revocation lands mid-subscribe.
struct Feed {
    id: InstanceId,
    tx: tokio::sync::broadcast::Sender<crate::mcp::ServerNotification>,
    read_fails: std::sync::atomic::AtomicBool,
    subscribe_gate: std::sync::Mutex<Option<Gate>>,
    read_gate: std::sync::Mutex<Option<Gate>>,
}

/// `entered` is signalled when the server reaches the held call; the call
/// resumes when `release` is.
#[derive(Clone)]
struct Gate {
    entered: Arc<tokio::sync::Notify>,
    release: Arc<tokio::sync::Notify>,
}

impl Gate {
    fn new() -> Gate {
        Gate { entered: Arc::new(tokio::sync::Notify::new()), release: Arc::new(tokio::sync::Notify::new()) }
    }

    async fn pass(&self) {
        self.entered.notify_one();
        self.release.notified().await;
    }
}

impl Feed {
    fn new(id: InstanceId) -> Arc<Feed> {
        Arc::new(Feed {
            id,
            tx: tokio::sync::broadcast::channel(16).0,
            read_fails: std::sync::atomic::AtomicBool::new(false),
            subscribe_gate: std::sync::Mutex::new(None),
            read_gate: std::sync::Mutex::new(None),
        })
    }

    fn log(&self, message: &str) {
        let _ = self.tx.send(crate::mcp::ServerNotification::Log {
            level: crate::mcp::LogLevel::Info,
            message: message.into(),
            tool: None,
        });
    }

    fn updated(&self) {
        let _ = self.tx.send(crate::mcp::ServerNotification::ResourceUpdated { uri: FEED_URI.into() });
    }
}

const FEED_URI: &str = "file:///a";

#[async_trait::async_trait]
impl crate::mcp::McpServerLike for Feed {
    fn instance_id(&self) -> &InstanceId {
        &self.id
    }
    async fn list_tools(&self, _ctx: &crate::mcp::CallContext) -> crate::mcp::McpResult<Vec<crate::mcp::KernelTool>> {
        Ok(Vec::new())
    }
    async fn call_tool(
        &self,
        _params: crate::mcp::KernelCallParams,
        _ctx: &crate::mcp::CallContext,
        _cancel: tokio_util::sync::CancellationToken,
    ) -> crate::mcp::McpResult<crate::mcp::KernelToolResult> {
        Err(crate::mcp::McpError::Unsupported)
    }
    fn notifications(&self) -> tokio::sync::broadcast::Receiver<crate::mcp::ServerNotification> {
        self.tx.subscribe()
    }
    async fn read_resource(
        &self,
        uri: &str,
        _ctx: &crate::mcp::CallContext,
    ) -> crate::mcp::McpResult<crate::mcp::KernelReadResource> {
        let gate = self.read_gate.lock().unwrap().take();
        if let Some(gate) = gate {
            gate.pass().await;
        }
        if self.read_fails.load(std::sync::atomic::Ordering::SeqCst) {
            return Err(crate::mcp::McpError::Protocol("feed read refused".into()));
        }
        Ok(crate::mcp::KernelReadResource {
            contents: vec![crate::mcp::KernelResourceContents::Text {
                uri: uri.into(),
                mime_type: Some("text/plain".into()),
                text: "body".into(),
            }],
        })
    }
    async fn list_resources(&self, _ctx: &crate::mcp::CallContext) -> crate::mcp::McpResult<crate::mcp::KernelResourceList> {
        Ok(crate::mcp::KernelResourceList { resources: Vec::new() })
    }
    async fn subscribe(&self, _uri: &str, _ctx: &crate::mcp::CallContext) -> crate::mcp::McpResult<()> {
        let gate = self.subscribe_gate.lock().unwrap().take();
        if let Some(gate) = gate {
            gate.pass().await;
        }
        Ok(())
    }
    async fn unsubscribe(&self, _uri: &str, _ctx: &crate::mcp::CallContext) -> crate::mcp::McpResult<()> {
        Ok(())
    }
}

/// What a context has been sent: Log notification blocks, resource update
/// blocks (children of the seeded root), and failed-re-read warnings.
#[derive(Debug, PartialEq, Eq, Clone, Copy, Default)]
struct Received {
    logs: usize,
    updates: usize,
    reread_failures: usize,
    seeds: usize,
}

fn received(rig: &Rig, ctx: ContextId) -> Received {
    let mut got = Received::default();
    for b in rig.d.block_store().block_snapshots(ctx).unwrap() {
        if let Some(n) = &b.notification {
            if n.detail.as_deref().is_some_and(|d| d.starts_with("re-read of")) {
                got.reread_failures += 1;
            } else if n.kind == kaijutsu_types::NotificationKind::Log {
                got.logs += 1;
            }
        }
        if b.resource.is_some() {
            if b.parent_id.is_some() { got.updates += 1 } else { got.seeds += 1 }
        }
    }
    got
}

/// Wait (bounded) until `ctx` has received `want` of something.
async fn wait_for(rig: &Rig, ctx: ContextId, what: &str, want: impl Fn(Received) -> bool) {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(8);
    while !want(received(rig, ctx)) {
        assert!(std::time::Instant::now() < deadline, "timed out waiting for {what}: {:?}", received(rig, ctx));
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }
}

/// Run delivery out past the coalescing window and wait for every accepted
/// notification, so a wrongly delivered one has landed when this returns.
async fn settle(rig: &Rig) {
    tokio::time::pause();
    rig.d.kernel().broker().settle_notifications().await;
    tokio::time::resume();
}

/// A context holding its own scoped `Feed`, subscribed and seeded.
struct Held {
    ctx: ContextId,
    id: InstanceId,
    feed: Arc<Feed>,
}

async fn hold_scoped_feed(rig: &Rig, label: &str) -> Held {
    let ctx = rig.create(label).await;
    let id = scoped_id(ctx, "feed");
    let feed = Feed::new(id.clone());
    hold(rig, ctx, feed.clone()).await;
    Held { ctx, id, feed }
}

/// Register `feed`, bind `ctx` to it, and subscribe `ctx` to its resource.
async fn hold(rig: &Rig, ctx: ContextId, feed: Arc<Feed>) {
    let broker = rig.d.kernel().broker().clone();
    broker.set_documents(rig.d.block_store().clone()).await;
    broker.register_silently(feed.clone(), crate::mcp::InstancePolicy::default()).await.unwrap();
    broker.bind(ctx, feed.id.clone()).await.unwrap();
    subscribe(rig, ctx, &feed.id).await.unwrap();
}

async fn subscribe(rig: &Rig, ctx: ContextId, id: &InstanceId) -> crate::mcp::McpResult<()> {
    let mut call = crate::mcp::CallContext::test();
    call.inv.context_id = Some(ctx);
    let broker = rig.d.kernel().broker().clone();
    tokio::time::timeout(std::time::Duration::from_secs(8), async move { broker.subscribe(id, FEED_URI, &call).await })
        .await
        .expect("subscribe finishes")
}

/// Falsified by delivery that reads the stored rows: `context-servers` stays
/// in the rows of a context that holds its own scoped server, so notifications
/// and resource updates (and the warning for a failed re-read) kept flowing
/// into it after the revocation, while a sibling's server must be unaffected.
#[test]
fn a_scoped_revocation_stops_notifications_and_resource_updates_for_that_context_only() {
    crate::on_rc_thread(a_scoped_revocation_stops_notifications_and_resource_updates_for_that_context_only_body);
}

async fn a_scoped_revocation_stops_notifications_and_resource_updates_for_that_context_only_body() {
    let rig = Rig::new(Some(FILE_CONTEXT_SERVERS)).await;
    let mine = hold_scoped_feed(&rig, "c1").await;
    let theirs = hold_scoped_feed(&rig, "c2").await;
    assert_eq!(received(&rig, mine.ctx).seeds, 1, "the subscribe seeded a root block");

    // Before the revocation both are served.
    for h in [&mine, &theirs] {
        h.feed.log("before");
        h.feed.updated();
    }
    for h in [&mine, &theirs] {
        wait_for(&rig, h.ctx, "the first notification and update", |r| r.logs == 1 && r.updates == 1).await;
    }

    let r = rig.run(&["binding", "revoke", "context-servers"], &privileged(mine.ctx)).await;
    assert!(r.is_ok(), "{}", r.message());
    assert!(!rig.effective(mine.ctx).await.is_allowed(&mine.id), "revoked");
    assert!(rig.stored(mine.ctx).allowed_instances.contains(&mine.id), "the stored row remains");
    let frozen = received(&rig, mine.ctx);

    // A notification, a successful update, then a failed re-read.
    for h in [&mine, &theirs] {
        h.feed.log("after");
        h.feed.updated();
    }
    wait_for(&rig, theirs.ctx, "the sibling's notification and update", |r| r.logs == 2 && r.updates == 2).await;
    for h in [&mine, &theirs] {
        h.feed.read_fails.store(true, std::sync::atomic::Ordering::SeqCst);
        h.feed.updated();
    }
    wait_for(&rig, theirs.ctx, "the sibling's re-read warning", |r| r.reread_failures == 1).await;
    settle(&rig).await;
    assert_eq!(received(&rig, mine.ctx), frozen, "nothing reached the revoked context");
    assert_eq!(received(&rig, theirs.ctx).logs, 2, "the sibling kept its notifications");
}

/// An update that lands while the previous one is still being read is not
/// covered by that read, so it needs one of its own.
#[test]
fn an_update_during_a_re_read_is_read_too() {
    crate::on_rc_thread(an_update_during_a_re_read_is_read_too_body);
}

async fn an_update_during_a_re_read_is_read_too_body() {
    let rig = Rig::new(Some(FILE_CONTEXT_SERVERS)).await;
    let held = hold_scoped_feed(&rig, "c1").await;
    let gate = Gate::new();
    *held.feed.read_gate.lock().unwrap() = Some(gate.clone());
    held.feed.updated();
    gate.entered.notified().await;
    held.feed.updated();
    // The log line follows the update through the same pump, so the update has
    // been observed once the line is written.
    held.feed.log("after the update");
    wait_for(&rig, held.ctx, "the pump to pass the second update", |r| r.logs == 1).await;
    gate.release.notify_one();
    wait_for(&rig, held.ctx, "a re-read for each update", |r| r.updates == 2).await;
}

/// Falsified by an existing subscription that outlives the effective
/// permission: a facade revocation keeps the stored `builtin.shell` row (the
/// facade projects it), so the stream kept delivering.
#[test]
fn a_facade_revocation_stops_an_existing_subscription() {
    crate::on_rc_thread(a_facade_revocation_stops_an_existing_subscription_body);
}

async fn a_facade_revocation_stops_an_existing_subscription_body() {
    let rig = Rig::new(Some(FILE_CONTEXT_SERVERS)).await;
    let ctx = rig.create("c1").await;
    let feed = Feed::new(InstanceId::new("builtin.shell"));
    let broker = rig.d.kernel().broker().clone();
    broker.set_documents(rig.d.block_store().clone()).await;
    broker.register_silently(feed.clone(), crate::mcp::InstancePolicy::default()).await.unwrap();
    assert!(rig.effective(ctx).await.is_allowed(&feed.id), "the shell facade projects the instance");
    subscribe(&rig, ctx, &feed.id).await.unwrap();

    feed.log("before");
    feed.updated();
    wait_for(&rig, ctx, "delivery while allowed", |r| r.logs == 1 && r.updates == 1).await;

    let r = rig.run(&["binding", "revoke", "facade:shell"], &privileged(ctx)).await;
    assert!(r.is_ok(), "{}", r.message());
    assert!(!rig.effective(ctx).await.is_allowed(&feed.id), "revoked");
    let frozen = received(&rig, ctx);
    feed.log("after");
    feed.updated();
    settle(&rig).await;
    assert_eq!(received(&rig, ctx), frozen, "an already-active stream stops with the permission");
}

/// Guards the seed: a `context-servers` revocation that lands while the upstream
/// subscribe is held keeps the stored row, so a check on the stored rows let the
/// subscribe succeed and write a seed block. `read_resource`'s entry check
/// refuses it before the seed; the check under the `subscriptions` lock is
/// covered by `a_revocation_while_the_subscribe_waits_for_its_row_refuses_it`.
#[test]
fn a_revocation_during_the_upstream_subscribe_refuses_it() {
    crate::on_rc_thread(a_revocation_during_the_upstream_subscribe_refuses_it_body);
}

async fn a_revocation_during_the_upstream_subscribe_refuses_it_body() {
    let rig = Rig::new(Some(FILE_CONTEXT_SERVERS)).await;
    let ctx = rig.create("c1").await;
    let id = scoped_id(ctx, "feed");
    let feed = Feed::new(id.clone());
    let broker = rig.d.kernel().broker().clone();
    broker.set_documents(rig.d.block_store().clone()).await;
    broker.register_silently(feed.clone(), crate::mcp::InstancePolicy::default()).await.unwrap();
    broker.bind(ctx, id.clone()).await.unwrap();

    let gate = Gate::new();
    *feed.subscribe_gate.lock().unwrap() = Some(gate.clone());
    let pending = {
        let broker = broker.clone();
        let id = id.clone();
        let mut call = crate::mcp::CallContext::test();
        call.inv.context_id = Some(ctx);
        tokio::spawn(async move { broker.subscribe(&id, FEED_URI, &call).await })
    };
    tokio::time::timeout(std::time::Duration::from_secs(8), gate.entered.notified()).await.expect("subscribe reached the server");
    let r = rig.run(&["binding", "revoke", "context-servers"], &privileged(ctx)).await;
    assert!(r.is_ok(), "{}", r.message());
    gate.release.notify_one();
    let result = tokio::time::timeout(std::time::Duration::from_secs(8), pending).await.expect("finishes").unwrap();
    assert!(result.is_err(), "a revocation during the subscribe refuses it, got {result:?}");
    assert_eq!(received(&rig, ctx).seeds, 0, "and no seed block was written");
    feed.updated();
    settle(&rig).await;
    assert_eq!(received(&rig, ctx), Received::default(), "no row was kept");
}

/// Guards the seed read: a revocation that lands while the upstream seed read is
/// held keeps the stored row, so the subscribe succeeded and wrote the seed.
/// `read_resource`'s recheck after the upstream read refuses it and writes
/// nothing (the row check is covered by the parked-subscribe test).
#[test]
fn a_revocation_during_the_seed_read_refuses_the_subscribe() {
    crate::on_rc_thread(a_revocation_during_the_seed_read_refuses_the_subscribe_body);
}

async fn a_revocation_during_the_seed_read_refuses_the_subscribe_body() {
    let rig = Rig::new(Some(FILE_CONTEXT_SERVERS)).await;
    let ctx = rig.create("c1").await;
    let id = scoped_id(ctx, "feed");
    let feed = Feed::new(id.clone());
    let broker = rig.d.kernel().broker().clone();
    broker.set_documents(rig.d.block_store().clone()).await;
    broker.register_silently(feed.clone(), crate::mcp::InstancePolicy::default()).await.unwrap();
    broker.bind(ctx, id.clone()).await.unwrap();

    let gate = Gate::new();
    *feed.read_gate.lock().unwrap() = Some(gate.clone());
    let pending = {
        let broker = broker.clone();
        let id = id.clone();
        let mut call = crate::mcp::CallContext::test();
        call.inv.context_id = Some(ctx);
        tokio::spawn(async move { broker.subscribe(&id, FEED_URI, &call).await })
    };
    tokio::time::timeout(std::time::Duration::from_secs(8), gate.entered.notified()).await.expect("the seed read started");
    let r = rig.run(&["binding", "revoke", "context-servers"], &privileged(ctx)).await;
    assert!(r.is_ok(), "{}", r.message());
    gate.release.notify_one();
    let result = tokio::time::timeout(std::time::Duration::from_secs(8), pending).await.expect("finishes").unwrap();
    assert!(result.is_err(), "a revocation during the seed refuses the subscribe, got {result:?}");
    assert_eq!(received(&rig, ctx).seeds, 0, "the seed was not written after the revocation");
    let before = received(&rig, ctx);
    feed.updated();
    settle(&rig).await;
    assert_eq!(received(&rig, ctx), before, "no row was kept, so no update follows");
}

/// Falsified by a lift that leaves delivery cut: a person's allow restores the
/// permission, and the existing subscription and the notifications resume
/// without subscribing again.
#[test]
fn a_persons_allow_resumes_delivery() {
    crate::on_rc_thread(a_persons_allow_resumes_delivery_body);
}

async fn a_persons_allow_resumes_delivery_body() {
    let rig = Rig::new(Some(FILE_CONTEXT_SERVERS)).await;
    let mine = hold_scoped_feed(&rig, "c1").await;
    let root = live_root(&rig.d, mine.ctx);

    assert!(rig.run(&["binding", "revoke", "context-servers"], &privileged(mine.ctx)).await.is_ok());
    mine.feed.log("while revoked");
    mine.feed.updated();
    settle(&rig).await;
    assert_eq!(received(&rig, mine.ctx).logs + received(&rig, mine.ctx).updates, 0, "cut while revoked");

    let r = rig.run(&["binding", "allow", "context-servers", &mine.ctx.to_hex()], &root).await;
    assert!(r.is_ok(), "{}", r.message());
    assert!(rig.effective(mine.ctx).await.is_allowed(&mine.id), "allowed again");
    mine.feed.log("after the lift");
    mine.feed.updated();
    wait_for(&rig, mine.ctx, "delivery after the lift", |r| r.logs == 1 && r.updates == 1).await;
}

// ── resource requests honor the effective binding ───────────────────────

const FILE_RESOURCES: &str = r#"version = 1

[native]
grants = ["facade:shell", "builtin.file", "builtin.resources", "fork", "context-servers"]
"#;

/// The `builtin.resources` server, registered on the rig's broker (the test
/// kernel does not register it).
async fn register_resources_builtin(rig: &Rig) {
    let broker = rig.d.kernel().broker().clone();
    let server = Arc::new(crate::mcp::servers::BuiltinResourcesServer::new(Arc::downgrade(&broker)));
    broker.register_silently(server, crate::mcp::InstancePolicy::default()).await.unwrap();
}

/// `builtin.resources` `tool` for `instance` as `ctx`, through the broker's
/// call path (so the binding gates the tool itself first).
async fn resources_tool(rig: &Rig, ctx: ContextId, tool: &str, instance: &InstanceId) -> crate::mcp::McpResult<crate::mcp::KernelToolResult> {
    let mut call = crate::mcp::CallContext::test();
    call.inv.context_id = Some(ctx);
    let broker = rig.d.kernel().broker().clone();
    let params = crate::mcp::KernelCallParams {
        instance: InstanceId::new("builtin.resources"),
        tool: tool.into(),
        arguments: if tool == "list" {
            serde_json::json!({ "instance": instance.as_str() })
        } else {
            serde_json::json!({ "instance": instance.as_str(), "uri": FEED_URI })
        },
    };
    tokio::time::timeout(
        std::time::Duration::from_secs(8),
        async move { broker.call_tool(params, &call, tokio_util::sync::CancellationToken::new()).await },
    )
    .await
    .expect("the tool call finishes")
}

/// Falsified by `read_resource` / `subscribe` that never consult the calling
/// context's binding: a context denied a server could read it, and subscribe
/// to get its first update, through `builtin.resources`.
#[test]
fn builtin_resources_refuses_an_instance_the_binding_does_not_allow() {
    crate::on_rc_thread(builtin_resources_refuses_an_instance_the_binding_does_not_allow_body);
}

async fn builtin_resources_refuses_an_instance_the_binding_does_not_allow_body() {
    let rig = Rig::new(Some(FILE_RESOURCES)).await;
    let ctx = rig.create("c1").await;
    let sibling = rig.create("c2").await;
    let broker = rig.d.kernel().broker().clone();
    broker.set_documents(rig.d.block_store().clone()).await;
    register_resources_builtin(&rig).await;
    let elsewhere = InstanceId::new("ext.elsewhere");
    let feed = Feed::new(elsewhere.clone());
    broker.register_silently(feed.clone(), crate::mcp::InstancePolicy::default()).await.unwrap();
    assert!(!rig.effective(ctx).await.is_allowed(&elsewhere), "the file does not name it");

    for tool in ["read", "subscribe", "list"] {
        let err = resources_tool(&rig, ctx, tool, &elsewhere).await.expect_err(tool);
        assert!(err.to_string().contains("ext.elsewhere"), "{tool}: names the instance: {err}");
        assert!(err.to_string().contains("rc/") && err.to_string().contains("authority.toml") && err.to_string().contains("placement"), "{tool}: names the character, file and placement: {err}");
    }
    assert_eq!(received(&rig, ctx), Received::default(), "no seed block");
    feed.updated();
    settle(&rig).await;
    assert_eq!(received(&rig, ctx), Received::default(), "and no subscription");

    // A sibling allowed the instance still can.
    let theirs = scoped_id(sibling, "feed");
    let theirs_feed = Feed::new(theirs.clone());
    broker.register_silently(theirs_feed.clone(), crate::mcp::InstancePolicy::default()).await.unwrap();
    broker.bind(sibling, theirs.clone()).await.unwrap();
    resources_tool(&rig, sibling, "read", &theirs).await.expect("a context holding it reads");
    resources_tool(&rig, sibling, "subscribe", &theirs).await.expect("and subscribes");
    assert_eq!(received(&rig, sibling).seeds, 1);
    // Another context's scoped server stays out of reach.
    assert!(resources_tool(&rig, ctx, "read", &theirs).await.is_err());
}

/// Falsified by a subscribe that treats a denying binding as unbound: after
/// `context-servers` is revoked the stored row remains, and the context could
/// still subscribe to its own scoped server and get the seed block.
#[test]
fn a_revoked_scoped_server_cannot_be_read_or_subscribed() {
    crate::on_rc_thread(a_revoked_scoped_server_cannot_be_read_or_subscribed_body);
}

async fn a_revoked_scoped_server_cannot_be_read_or_subscribed_body() {
    let rig = Rig::new(Some(FILE_RESOURCES)).await;
    let ctx = rig.create("c1").await;
    let broker = rig.d.kernel().broker().clone();
    broker.set_documents(rig.d.block_store().clone()).await;
    register_resources_builtin(&rig).await;
    let mine = scoped_id(ctx, "feed");
    let feed = Feed::new(mine.clone());
    broker.register_silently(feed.clone(), crate::mcp::InstancePolicy::default()).await.unwrap();
    broker.bind(ctx, mine.clone()).await.unwrap();
    assert!(rig.run(&["binding", "revoke", "context-servers"], &privileged(ctx)).await.is_ok());
    assert!(rig.stored(ctx).allowed_instances.contains(&mine), "the row remains");

    for tool in ["read", "subscribe"] {
        let err = resources_tool(&rig, ctx, tool, &mine).await.expect_err(tool);
        assert!(err.to_string().contains("context-servers") && err.to_string().contains("authority.toml"), "{tool}: names the revocation and the file: {err}");
    }
    assert_eq!(received(&rig, ctx), Received::default(), "no seed block");
    feed.updated();
    settle(&rig).await;
    assert_eq!(received(&rig, ctx), Received::default(), "no subscription row");
}

/// A context with no binding is not gated: the broker entry points keep
/// working for it as they did.
/// Universal `authority.toml`: an unbound context with no authority ceiling
/// is refused resource access (the open-resource fallback is removed).
#[test]
fn an_unbound_context_keeps_its_resource_access() {
    crate::on_rc_thread(an_unbound_context_keeps_its_resource_access_body);
}

async fn an_unbound_context_keeps_its_resource_access_body() {
    let rig = Rig::new(Some(FILE_RESOURCES)).await;
    let broker = rig.d.kernel().broker().clone();
    broker.set_documents(rig.d.block_store().clone()).await;
    let ctx = ContextId::new();
    rig.d.block_store().create_document(ctx, crate::DocKind::Conversation, None).unwrap();
    let id = InstanceId::new("ext.plain");
    let feed = Feed::new(id.clone());
    broker.register_silently(feed.clone(), crate::mcp::InstancePolicy::default()).await.unwrap();
    assert!(broker.binding(&ctx).await.is_none(), "no binding");
    assert!(subscribe(&rig, ctx, &id).await.is_err(), "unbound context without ceiling cannot subscribe");
    let mut call = crate::mcp::CallContext::test();
    call.inv.context_id = Some(ctx);
    assert!(broker.read_resource(&id, FEED_URI, &call).await.is_err(), "read refused");
    assert!(broker.list_resources(&id, &call).await.is_err(), "list refused");
}

/// Falsified by a basis check that does not know a context's own scoped
/// instance is never a grant the file names: with `context-servers` in the
/// file, a person's allow of the context's own scoped id has no revocation to
/// lift and no basis entry to find, and must still be admitted by the ceiling.
#[test]
fn a_person_allows_an_own_scoped_server_that_was_never_revoked() {
    crate::on_rc_thread(a_person_allows_an_own_scoped_server_that_was_never_revoked_body);
}

async fn a_person_allows_an_own_scoped_server_that_was_never_revoked_body() {
    let rig = Rig::new(Some(FILE_CONTEXT_SERVERS)).await;
    let ctx = rig.create("c1").await;
    let mine = scoped_id(ctx, "srv");
    assert!(rig.d.kernel_db().lock().binding_revocations(ctx).unwrap().is_empty(), "never revoked");
    assert!(!rig.stored(ctx).allowed_instances.contains(&mine), "not held yet");
    let r = rig.run(&["binding", "allow", mine.as_str(), &ctx.to_hex()], &live_root(&rig.d, ctx)).await;
    assert!(r.is_ok(), "the ceiling admits it, the basis does not apply: {}", r.message());
    assert!(rig.stored(ctx).allowed_instances.contains(&mine));
}

/// A rig with `Feed` at `id`, registered and with documents wired.
async fn plain_feed(rig: &Rig, id: &str) -> (InstanceId, Arc<Feed>) {
    let broker = rig.d.kernel().broker().clone();
    broker.set_documents(rig.d.block_store().clone()).await;
    let id = InstanceId::new(id);
    let feed = Feed::new(id.clone());
    broker.register_silently(feed.clone(), crate::mcp::InstancePolicy::default()).await.unwrap();
    (id, feed)
}

/// Universal `authority.toml`: removing a character's authority file fails
/// closed on resource access instead of falling back to open access.
#[test]
fn an_unconverted_context_keeps_access_to_an_instance_it_does_not_list() {
    crate::on_rc_thread(an_unconverted_context_keeps_access_to_an_instance_it_does_not_list_body);
}

async fn an_unconverted_context_keeps_access_to_an_instance_it_does_not_list_body() {
    let rig = Rig::new(Some(FILE_RESOURCES)).await;
    let ctx = rig.create("plain").await;
    let (id, _feed) = plain_feed(&rig, "ext.plain").await;
    std::fs::remove_file(rig.root.path().join(TEST_PERFORMER).join("authority.toml")).unwrap();
    assert!(!rig.effective(ctx).await.is_allowed(&id));
    assert!(subscribe(&rig, ctx, &id).await.is_err(), "missing authority.toml denies subscribe");
    let mut call = crate::mcp::CallContext::test();
    call.inv.context_id = Some(ctx);
    let broker = rig.d.kernel().broker().clone();
    assert!(broker.read_resource(&id, FEED_URI, &call).await.is_err(), "read refused");
    assert!(broker.list_resources(&id, &call).await.is_err(), "list refused");
}

/// A converted context whose ceiling permits an instance its stored grants
/// lack (a session release, no revocation) subscribes and keeps receiving.
#[test]
fn a_converted_context_keeps_access_the_ceiling_permits_but_its_rows_lack() {
    crate::on_rc_thread(a_converted_context_keeps_access_the_ceiling_permits_but_its_rows_lack_body);
}

async fn a_converted_context_keeps_access_the_ceiling_permits_but_its_rows_lack_body() {
    let rig = Rig::new(Some(FILE_RESOURCES)).await;
    let ctx = rig.create("c1").await;
    let (id, feed) = plain_feed(&rig, "builtin.file").await;
    let broker = rig.d.kernel().broker().clone();
    broker.release_grant(ctx, &id).await.unwrap();
    assert!(!rig.effective(ctx).await.is_allowed(&id), "the rows no longer list it");
    assert!(rig.d.kernel_db().lock().binding_revocations(ctx).unwrap().is_empty(), "and nothing was revoked");
    subscribe(&rig, ctx, &id).await.expect("the ceiling permits it");
    feed.updated();
    wait_for(&rig, ctx, "the update", |r| r.updates == 1).await;
}

/// A converted context with no binding row is not unbound: its ceiling still
/// applies.
#[test]
fn a_converted_context_with_an_empty_binding_is_still_bounded_by_its_ceiling() {
    crate::on_rc_thread(a_converted_context_with_an_empty_binding_is_still_bounded_by_its_ceiling_body);
}

async fn a_converted_context_with_an_empty_binding_is_still_bounded_by_its_ceiling_body() {
    let rig = Rig::new(Some(FILE_RESOURCES)).await;
    let ctx = rig.create("c1").await;
    let (id, _feed) = plain_feed(&rig, "ext.elsewhere").await;
    assert!(rig.run(&["binding", "reset"], &privileged(ctx)).await.is_ok());
    assert!(rig.d.kernel().broker().binding(&ctx).await.is_none_or(|b| b.candidate_instances().is_empty()), "nothing stored");
    let err = subscribe(&rig, ctx, &id).await.expect_err("the ceiling does not permit it");
    assert!(err.to_string().contains("authority file"), "{err}");
    assert_eq!(received(&rig, ctx), Received::default());
}

/// A revocation that lands during the upstream read of a plain `read_resource`
/// writes nothing and returns nothing.
#[test]
fn a_revocation_during_a_plain_read_writes_no_block() {
    crate::on_rc_thread(a_revocation_during_a_plain_read_writes_no_block_body);
}

async fn a_revocation_during_a_plain_read_writes_no_block_body() {
    let rig = Rig::new(Some(FILE_CONTEXT_SERVERS)).await;
    let ctx = rig.create("c1").await;
    let id = scoped_id(ctx, "feed");
    let feed = Feed::new(id.clone());
    let broker = rig.d.kernel().broker().clone();
    broker.set_documents(rig.d.block_store().clone()).await;
    broker.register_silently(feed.clone(), crate::mcp::InstancePolicy::default()).await.unwrap();
    broker.bind(ctx, id.clone()).await.unwrap();
    let before = rig.blocks(ctx);
    let gate = Gate::new();
    *feed.read_gate.lock().unwrap() = Some(gate.clone());
    let pending = {
        let broker = broker.clone();
        let id = id.clone();
        let mut call = crate::mcp::CallContext::test();
        call.inv.context_id = Some(ctx);
        tokio::spawn(async move { broker.read_resource(&id, FEED_URI, &call).await })
    };
    tokio::time::timeout(std::time::Duration::from_secs(8), gate.entered.notified()).await.expect("the read started");
    assert!(rig.run(&["binding", "revoke", "context-servers"], &privileged(ctx)).await.is_ok());
    gate.release.notify_one();
    let result = tokio::time::timeout(std::time::Duration::from_secs(8), pending).await.expect("finishes").unwrap();
    assert!(result.is_err(), "the read is refused, got {result:?}");
    assert_eq!(rig.blocks(ctx), before, "no block was written");
}

/// A revocation that lands during a flush's upstream read, on an existing
/// subscription, delivers nothing on the success path or the error path.
#[test]
fn a_revocation_during_a_flush_read_delivers_nothing() {
    crate::on_rc_thread(a_revocation_during_a_flush_read_delivers_nothing_body);
}

async fn a_revocation_during_a_flush_read_delivers_nothing_body() {
    for fails in [false, true] {
        let rig = Rig::new(Some(FILE_CONTEXT_SERVERS)).await;
        let held = hold_scoped_feed(&rig, "c1").await;
        let before = rig.blocks(held.ctx);
        held.feed.read_fails.store(fails, std::sync::atomic::Ordering::SeqCst);
        let gate = Gate::new();
        *held.feed.read_gate.lock().unwrap() = Some(gate.clone());
        held.feed.updated();
        tokio::time::timeout(std::time::Duration::from_secs(8), gate.entered.notified()).await.expect("the flush read started");
        assert!(rig.run(&["binding", "revoke", "context-servers"], &privileged(held.ctx)).await.is_ok());
        gate.release.notify_one();
        settle(&rig).await;
        assert_eq!(rig.blocks(held.ctx), before, "fails={fails}: no block was written");
    }
}

/// Cleanup is not gated: a revoked context can unsubscribe, and the row is
/// gone (a later lift does not resume delivery).
#[test]
fn a_revoked_context_can_unsubscribe() {
    crate::on_rc_thread(a_revoked_context_can_unsubscribe_body);
}

async fn a_revoked_context_can_unsubscribe_body() {
    let rig = Rig::new(Some(FILE_CONTEXT_SERVERS)).await;
    let held = hold_scoped_feed(&rig, "c1").await;
    assert!(rig.run(&["binding", "revoke", "context-servers"], &privileged(held.ctx)).await.is_ok());
    let mut call = crate::mcp::CallContext::test();
    call.inv.context_id = Some(held.ctx);
    let broker = rig.d.kernel().broker().clone();
    broker.unsubscribe(&held.id, FEED_URI, &call).await.expect("a revoked context may unsubscribe");
    let r = rig.run(&["binding", "allow", "context-servers", &held.ctx.to_hex()], &live_root(&rig.d, held.ctx)).await;
    assert!(r.is_ok(), "{}", r.message());
    let before = received(&rig, held.ctx);
    held.feed.updated();
    settle(&rig).await;
    assert_eq!(received(&rig, held.ctx), before, "the row is gone, so nothing resumes");
}

/// Starts a subscribe and waits until its seed is written. The caller holds the
/// subscription table, so the subscribe then waits for its row.
async fn subscribe_until_the_row(
    rig: &Rig,
    ctx: ContextId,
    id: &InstanceId,
    feed: &Arc<Feed>,
) -> tokio::task::JoinHandle<crate::mcp::McpResult<()>> {
    let broker = rig.d.kernel().broker().clone();
    let gate = Gate::new();
    *feed.read_gate.lock().unwrap() = Some(gate.clone());
    let pending = {
        let id = id.clone();
        let mut call = crate::mcp::CallContext::test();
        call.inv.context_id = Some(ctx);
        tokio::spawn(async move { broker.subscribe(&id, FEED_URI, &call).await })
    };
    tokio::time::timeout(std::time::Duration::from_secs(8), gate.entered.notified()).await.expect("the seed read started");
    gate.release.notify_one();
    wait_for(rig, ctx, "the seed", |r| r.seeds == 1).await;
    pending
}

/// Guards the check under the `subscriptions` lock: a revocation that lands after
/// the seed and before the row refuses the subscribe, naming why. Falsified by a
/// row check that drops the authority denial.
#[test]
fn a_revocation_while_the_subscribe_waits_for_its_row_refuses_it() {
    crate::on_rc_thread(a_revocation_while_the_subscribe_waits_for_its_row_refuses_it_body);
}

async fn a_revocation_while_the_subscribe_waits_for_its_row_refuses_it_body() {
    let rig = Rig::new(Some(FILE_CONTEXT_SERVERS)).await;
    let ctx = rig.create("c1").await;
    let id = scoped_id(ctx, "feed");
    let feed = Feed::new(id.clone());
    let broker = rig.d.kernel().broker().clone();
    broker.set_documents(rig.d.block_store().clone()).await;
    broker.register_silently(feed.clone(), crate::mcp::InstancePolicy::default()).await.unwrap();
    broker.bind(ctx, id.clone()).await.unwrap();
    let guard = tokio::time::timeout(std::time::Duration::from_secs(8), broker.lock_subscriptions_for_test()).await.expect("free");
    let pending = subscribe_until_the_row(&rig, ctx, &id, &feed).await;
    assert!(rig.run(&["binding", "revoke", "context-servers"], &privileged(ctx)).await.is_ok());
    drop(guard);
    let result = tokio::time::timeout(std::time::Duration::from_secs(8), pending).await.expect("finishes").unwrap();
    let err = result.expect_err("refused at the row");
    let msg = err.to_string();
    assert!(msg.contains("context-servers") && msg.contains("authority"), "names the revocation and the file: {msg}");
    feed.updated();
    let before = received(&rig, ctx);
    settle(&rig).await;
    assert_eq!(received(&rig, ctx), before, "no row was kept");
}

/// A failed read of the binding at the row refuses the subscribe. Falsified by
/// a row check that treats a read failure as open.
#[test]
fn a_binding_that_cannot_be_read_at_the_row_refuses_the_subscribe() {
    crate::on_rc_thread(a_binding_that_cannot_be_read_at_the_row_refuses_the_subscribe_body);
}

async fn a_binding_that_cannot_be_read_at_the_row_refuses_the_subscribe_body() {
    let rig = Rig::new(Some(FILE_CONTEXT_SERVERS)).await;
    let ctx = rig.create("c1").await;
    let id = scoped_id(ctx, "feed");
    let feed = Feed::new(id.clone());
    let broker = rig.d.kernel().broker().clone();
    broker.set_documents(rig.d.block_store().clone()).await;
    broker.register_silently(feed.clone(), crate::mcp::InstancePolicy::default()).await.unwrap();
    broker.bind(ctx, id.clone()).await.unwrap();
    let guard = tokio::time::timeout(std::time::Duration::from_secs(8), broker.lock_subscriptions_for_test()).await.expect("free");
    let pending = subscribe_until_the_row(&rig, ctx, &id, &feed).await;
    rig.d.kernel_db().lock().corrupt_binding_revocation_for_test(ctx).unwrap();
    drop(guard);
    let result = tokio::time::timeout(std::time::Duration::from_secs(8), pending).await.expect("finishes").unwrap();
    let err = result.expect_err("refused: the binding cannot be read");
    assert!(err.to_string().contains("could not be read"), "{err}");
}

/// A binding that cannot be read refuses every resource path and delivers
/// nothing to an existing subscriber. Falsified by an unreadable binding that
/// counts as open (entry checks, or the flush's check).
#[test]
fn an_unreadable_binding_refuses_resource_access_and_delivery() {
    crate::on_rc_thread(an_unreadable_binding_refuses_resource_access_and_delivery_body);
}

async fn an_unreadable_binding_refuses_resource_access_and_delivery_body() {
    let rig = Rig::new(Some(FILE_CONTEXT_SERVERS)).await;
    let held = hold_scoped_feed(&rig, "c1").await;
    let before = rig.blocks(held.ctx);
    rig.d.kernel_db().lock().corrupt_binding_revocation_for_test(held.ctx).unwrap();
    let broker = rig.d.kernel().broker().clone();
    let mut call = crate::mcp::CallContext::test();
    call.inv.context_id = Some(held.ctx);
    assert!(broker.read_resource(&held.id, FEED_URI, &call).await.is_err(), "read refuses");
    assert!(broker.list_resources(&held.id, &call).await.is_err(), "list refuses");
    assert!(subscribe(&rig, held.ctx, &held.id).await.is_err(), "subscribe refuses");
    held.feed.updated();
    settle(&rig).await;
    assert_eq!(rig.blocks(held.ctx), before, "and nothing reached the existing subscriber");
}

/// A hook that holds an OnNotification evaluation on a gate.
struct HoldHook(Gate);

#[async_trait::async_trait]
impl crate::mcp::Hook for HoldHook {
    async fn invoke(
        &self,
        _params: &crate::mcp::KernelCallParams,
        _ctx: &crate::mcp::CallContext,
        _cancel: &tokio_util::sync::CancellationToken,
    ) -> crate::mcp::McpResult<()> {
        self.0.pass().await;
        Ok(())
    }
}

/// Guards the recheck after the OnNotification hooks: a revocation that lands
/// while a hook is running delivers nothing. Falsified by writing the block
/// the hooks admitted without reading the binding again.
#[test]
fn a_revocation_during_an_on_notification_hook_delivers_nothing() {
    crate::on_rc_thread(a_revocation_during_an_on_notification_hook_delivers_nothing_body);
}

async fn a_revocation_during_an_on_notification_hook_delivers_nothing_body() {
    let rig = Rig::new(Some(FILE_CONTEXT_SERVERS)).await;
    let broker = rig.d.kernel().broker().clone();
    broker.set_kernel(rig.d.kernel()).await;
    broker.set_kj_dispatcher(&rig.d).await;
    let held = hold_scoped_feed(&rig, "c1").await;
    let gate = Gate::new();
    broker.hooks().write().await.on_notification.entries.push(crate::mcp::HookEntry {
        id: crate::mcp::HookId("hold".into()),
        match_instance: None,
        match_tool: Some(crate::mcp::GlobPattern("__notification.resource_updated".into())),
        match_context: None,
        match_principal: None,
        action: crate::mcp::HookAction::Invoke(crate::mcp::HookBody::Builtin {
            name: "test.hold".into(),
            hook: Arc::new(HoldHook(gate.clone())),
        }),
        priority: 0,
        kaish_script_id: None,
    });
    let before = rig.blocks(held.ctx);
    held.feed.updated();
    tokio::time::timeout(std::time::Duration::from_secs(8), gate.entered.notified()).await.expect("the hook is running");
    assert!(rig.run(&["binding", "revoke", "context-servers"], &privileged(held.ctx)).await.is_ok());
    gate.release.notify_one();
    settle(&rig).await;
    assert_eq!(rig.blocks(held.ctx), before, "the update the hook admitted was not written");
}

// ── music authorities ───────────────────────────────────────────────────

/// A converted character may hold `listen` as a grant and `render` as an
/// optional entry; the file's ceiling bounds both, and only a live root turns
/// the optional entry on. Falsified by a music token that the authority file
/// refuses, by `optional` granting eagerly, or by a ceiling that lets a person
/// add anything above it.
const FILE_MUSIC: &str = r#"version = 1

[native]
grants = ["facade:shell", "builtin.file", "builtin.tasks", "builtin.tool_search", "builtin.turn", "fork", "drift", "drive", "editor", "listen"]
optional = ["render"]

[client]
grants = ["cc"]
"#;

#[test]
fn music_authorities_follow_the_authority_file_and_ceiling() {
    crate::on_rc_thread(music_authorities_follow_the_authority_file_and_ceiling_body);
}

async fn music_authorities_follow_the_authority_file_and_ceiling_body() {
    let rig = Rig::new(Some(FILE_MUSIC)).await;
    let ctx = rig.create("music").await;
    let held = rig.stored(ctx);
    assert!(held.allows(&Capability::Listen), "the file's grant reaches the context");
    assert!(!held.allows(&Capability::Render), "optional is not granted until switched on");
    assert!(!rig.effective(ctx).await.allows(&Capability::Render), "and not allowed either");

    // The rc lifecycle may repeat a grant, but cannot switch on an optional
    // entry or reach past the ceiling.
    let rc = privileged(ctx);
    assert!(rig.run(&["binding", "allow", "listen", &ctx.to_hex()], &rc).await.is_ok());
    let r = rig.run(&["binding", "allow", "render", &ctx.to_hex()], &rc).await;
    assert!(matches!(r, KjResult::Err(_)), "rc switched on an optional entry: {r:?}");
    assert!(r.message().contains("rc/kohai-tester/authority.toml"), "{}", r.message());
    for above in ["house", "system"] {
        let r = rig.run(&["binding", "allow", above, &ctx.to_hex()], &rc).await;
        assert!(matches!(r, KjResult::Err(_)), "{above} is above the ceiling: {r:?}");
        assert!(r.message().contains("authority.toml"), "{above}: {}", r.message());
    }

    let root = live_root(&rig.d, ctx);
    let r = rig.run(&["binding", "allow", "render", &ctx.to_hex()], &root).await;
    assert!(r.is_ok(), "a live root turns on optional render: {}", r.message());
    assert!(rig.effective(ctx).await.allows(&Capability::Render), "render is on for this context");
    assert_eq!(rig.d.kernel_db().lock().binding_activations(ctx).unwrap(), vec![Capability::Render]);
    let r = rig.run(&["binding", "allow", "house", &ctx.to_hex()], &root).await;
    assert!(matches!(r, KjResult::Err(_)), "above the ceiling, even for a person: {r:?}");
    assert!(!rig.effective(ctx).await.allows(&Capability::House));

    assert!(rig.run(&["binding", "revoke", "render"], &privileged(ctx)).await.is_ok());
    assert!(!rig.effective(ctx).await.allows(&Capability::Render), "revoking render turns it off");
    assert!(rig.effective(ctx).await.allows(&Capability::Listen), "and leaves listen alone");
    assert!(rig.d.kernel_db().lock().binding_activations(ctx).unwrap().is_empty(), "the activation is gone");
}

/// No shipped/default loadout grants the music authorities: an unconverted
/// context and a converted context whose file omits them hold neither.
/// Falsified by a default grant slipping into the rc scripts or the client
/// `*` table.
#[test]
fn music_authorities_are_not_granted_by_default() {
    crate::on_rc_thread(music_authorities_are_not_granted_by_default_body);
}

async fn music_authorities_are_not_granted_by_default_body() {
    for (name, body) in crate::authority_seed::authority_templates() {
        let parsed = crate::authority::parse(body).unwrap_or_else(|e| panic!("{name}: {}", e.detail));
        if let Some(native) = parsed.native {
            assert!(!native.grants.allows(&Capability::Listen) && !native.grants.allows(&Capability::Render), "{name} native grants music by default");
        }
        if let Some(client) = parsed.client {
            assert!(!client.grants.allows(&Capability::Listen) && !client.grants.allows(&Capability::Render), "{name} client grants music by default");
        }
    }

    let converted = Rig::new(Some(FILE)).await;
    let ctx = converted.create("converted").await;
    let b = converted.effective(ctx).await;
    assert!(!b.allows(&Capability::Listen) && !b.allows(&Capability::Render), "the file omits them: {:?}", b.capabilities());
}

/// The first word of every unindented line inside the fences of the
/// `## Commands` section.
fn help_verbs(help: &str) -> Vec<String> {
    let mut in_commands = false;
    let mut in_fence = false;
    let mut out = Vec::new();
    for line in help.lines() {
        if line.starts_with("## ") {
            in_commands = line.trim_end() == "## Commands";
        } else if in_commands && line.starts_with("```") {
            in_fence = !in_fence;
        } else if in_commands && in_fence && !line.starts_with([' ', '\t']) && !line.is_empty() {
            out.push(line.split_whitespace().next().unwrap().to_string());
        }
    }
    out
}

/// The music authorities a converted context holds determine what `kj help`
/// discovers: `listen` exposes `kj audio` and `kj midi`; `render` exposes
/// `kj audio` only; neither exposes `play`, `transport`, or `binding`.
/// Falsified by help filtered from the wrong binding or from no binding at
/// all.
#[test]
fn music_authorities_from_the_file_are_discovered_in_kj_help() {
    crate::on_rc_thread(music_authorities_from_the_file_are_discovered_in_kj_help_body);
}

async fn music_authorities_from_the_file_are_discovered_in_kj_help_body() {
    let rig = Rig::new(Some(FILE_MUSIC)).await;
    let listener = rig.create("listener").await;
    let renderer = rig.create("renderer").await;
    let root = live_root(&rig.d, renderer);
    assert!(rig.run(&["binding", "allow", "render", &renderer.to_hex()], &root).await.is_ok());
    assert!(rig.run(&["binding", "revoke", "listen"], &privileged(renderer)).await.is_ok());

    for (label, ctx, midi) in [("listener", listener, true), ("renderer", renderer, false)] {
        let caller = performer_caller(&rig.d, ctx);
        let help = rig.d.dispatch(&[s("help")], &caller).await;
        let listed = help_verbs(help.message());
        assert!(!listed.is_empty(), "{label}: no verbs parsed from help:\n{}", help.message());
        for (verb, visible) in [("audio", true), ("midi", midi), ("play", false), ("transport", true), ("binding", false)] {
            assert_eq!(listed.iter().any(|v| v == verb), visible, "{label}: {verb} in {listed:?}");
        }
    }
}

/// Register only `builtin.shell` on the rig's broker, the way the live
/// kernel wires shell tools but without replacing the rig's authority root.
async fn register_test_shell(rig: &Rig) {
    let broker = rig.d.kernel().broker().clone();
    broker.set_documents(rig.d.block_store().clone()).await;
    broker.set_kernel(rig.d.kernel()).await;
    broker.set_kj_dispatcher(&rig.d).await;
    broker
        .register_silently(
            Arc::new(crate::mcp::servers::ShellServer::new(Arc::downgrade(&broker))),
            crate::mcp::InstancePolicy::for_shell(rig.d.kernel()),
        )
        .await
        .expect("register builtin.shell");
}

/// Run a `kj` command through the real `builtin.shell` broker path on the
/// mocked rig. Returns `(is_error, combined stdout+stderr)` from the shell
/// envelope.
async fn run_shell_kj(rig: &Rig, ctx: ContextId, actor: PrincipalId, command: &str) -> (bool, String) {
    let broker = rig.d.kernel().broker().clone();
    let call = crate::mcp::CallContext::new(
        actor,
        ctx,
        kaijutsu_types::SessionId::new(),
        rig.d.kernel_id(),
    )
    .with_actor(actor, Some(actor));
    let params = crate::mcp::KernelCallParams {
        instance: InstanceId::new("builtin.shell"),
        tool: "shell".into(),
        arguments: serde_json::json!({ "command": command, "run_in_background": false }),
    };
    let result = tokio::time::timeout(
        std::time::Duration::from_secs(8),
        broker.call_tool(params, &call, tokio_util::sync::CancellationToken::new()),
    )
    .await
    .expect("the shell call finishes")
    .expect("the broker admits the shell call");
    let body = result.structured.as_ref().expect("a shell call returns an envelope");
    let stdout = body["stdout"].as_str().unwrap_or_default();
    let stderr = body["stderr"].as_str().unwrap_or_default();
    (result.is_error, format!("{stdout}{stderr}"))
}

/// The music authorities gate `kj` commands run through the actual
/// `broker.call_tool` `builtin.shell` path on a mocked isolated rig, with
/// host execution off: `listen` lists `audio`+`midi`, `render` lists `audio`
/// only, a context with no music grant lists neither, and a revoked context
/// lists neither. Sibling house verbs (`play`, `transport`, `binding`) stay
/// refused in every row. Falsified by shell help filtered from the wrong
/// binding, a sibling leaking in, a grant that does not open its verb, or a
/// revocation the shell path does not observe.
#[test]
fn music_broker_shell_matrix_allow_deny() {
    crate::on_rc_thread(music_broker_shell_matrix_allow_deny_body);
}

async fn music_broker_shell_matrix_allow_deny_body() {
    let rig = Rig::new(Some(FILE_MUSIC)).await;
    register_test_shell(&rig).await;

    let listener = rig.create("broker-listener").await;
    let renderer = rig.create("broker-renderer").await;
    let root = live_root(&rig.d, renderer);
    assert!(rig.run(&["binding", "allow", "render", &renderer.to_hex()], &root).await.is_ok());
    assert!(rig.run(&["binding", "revoke", "listen"], &privileged(renderer)).await.is_ok());

    let revoked = rig.create("broker-revoked").await;
    let revoked_root = live_root(&rig.d, revoked);
    assert!(rig.run(&["binding", "allow", "render", &revoked.to_hex()], &revoked_root).await.is_ok());
    assert!(rig.run(&["binding", "revoke", "listen"], &privileged(revoked)).await.is_ok());
    assert!(rig.run(&["binding", "revoke", "render"], &privileged(revoked)).await.is_ok());
    assert_eq!(
        rig.d.kernel_db().lock().binding_revocations(revoked).unwrap(),
        vec![Capability::Listen, Capability::Render],
        "both music caps were revoked"
    );

    // A context with only the shell facade: no music authority at all.
    let plain_principal = PrincipalId::new();
    {
        let db = rig.d.kernel_db().lock();
        db.insert_character(&crate::kernel_db::CharacterRow {
            rc_dir: Some("kohai".into()),
            ..character_row(plain_principal, "music-plain")
        })
        .unwrap();
    }
    std::fs::create_dir_all(rig.root.path().join("music-plain")).unwrap();
    std::fs::write(
        rig.root.path().join("music-plain").join("authority.toml"),
        "version = 1\n[native]\ngrants = [\"facade:shell\"]\n",
    ).unwrap();
    let plain = register_context(&rig.d, Some("broker-none"), None, plain_principal);
    rig.d.kernel_db().lock().update_performer(plain, Some(plain_principal)).unwrap();
    rig.d.kernel_db().lock().set_context_supervisor(plain, Some(listener)).unwrap();
    let mut plain_binding = ContextToolBinding::new();
    plain_binding.grant(Capability::Facade("shell".into()));
    rig.d.kernel().broker().set_binding(plain, plain_binding).await.unwrap();

    for ctx in [listener, renderer, revoked, plain] {
        let _ = rig.d.block_store().create_document(ctx, crate::DocKind::Conversation, None);
    }

    let presence_before = rig.d.kernel().midi_presence().snapshot();
    let blocks_before: Vec<usize> = [listener, renderer, revoked, plain]
        .into_iter()
        .map(|ctx| rig.blocks(ctx))
        .collect();
    let cas_before = count_cas_objects(&rig);
    let mut cues = rig.d.kernel().block_flows().subscribe("block.render_cue");

    for (label, ctx, actor, audio, midi) in [
        ("listen", listener, rig.performer, true, true),
        ("render", renderer, rig.performer, true, false),
        ("no grant", plain, plain_principal, false, false),
        ("revoked", revoked, rig.performer, false, false),
    ] {
        let (is_error, out) = run_shell_kj(&rig, ctx, actor, "kj --help").await;
        assert!(!is_error, "{label}: `kj --help` through shell failed: {out}");
        let listed = help_verbs(&out);
        assert!(!listed.is_empty(), "{label}: no verbs parsed from shell help:\n{out}");
        assert_eq!(listed.iter().any(|v| v == "audio"), audio, "{label}: audio in {listed:?}");
        assert_eq!(listed.iter().any(|v| v == "midi"), midi, "{label}: midi in {listed:?}");
        for sibling in ["play", "binding"] {
            assert!(
                !listed.iter().any(|v| v == sibling),
                "{label}: sibling {sibling} leaked into shell help: {listed:?}"
            );
        }
        assert!(listed.iter().any(|v| v == "transport"), "{label}: read-only transport list/work is open in {listed:?}");
        for (verb, allowed) in [
            ("audio", audio),
            ("midi", midi),
            ("play", false),
            ("transport", true),
            ("binding", false),
        ] {
            let (is_error, out) = run_shell_kj(&rig, ctx, actor, &format!("kj {verb} --help")).await;
            if allowed {
                assert!(
                    !is_error && out.contains("Usage:"),
                    "{label}: `kj {verb} --help` should be admitted: error={is_error} {out}"
                );
            } else {
                assert!(is_error, "{label}: `kj {verb} --help` should be refused: {out}");
                assert!(
                    out.contains("not part of this context's work"),
                    "{label}: `kj {verb} --help` refused for the wrong reason: {out}"
                );
            }
        }
    }

    // Leaf (non-help) dispatch through the same shell path. The isolated test
    // kernel's gate allows uncovered statements so the capabilities decide;
    // host execution remains off and no file/device is touched.
    {
        use crate::vfs::VfsOps;
        rig.d.kernel().vfs().write_all(
            std::path::Path::new("/config/kernel/gate.toml"),
            b"[global]\nuncovered = \"allow\"\n",
        )
        .await
        .expect("write isolated test gate");
    }

    // listen: `kj midi list` is the passive inventory and succeeds.
    let (is_error, out) = run_shell_kj(&rig, listener, rig.performer, "kj midi list").await;
    assert!(!is_error, "listen: `kj midi list` should succeed: {out}");
    assert!(out.contains("(no devices reported)"), "listen: midi list ran the inventory: {out}");

    // render: an invalid hash reaches the render validator, not a capability refusal.
    let (is_error, out) = run_shell_kj(&rig, renderer, rig.performer, "kj audio render not-a-hash").await;
    assert!(is_error, "render: invalid hash is refused: {out}");
    assert!(out.contains("invalid hash"), "render: invalid hash reaches the validator: {out}");
    assert!(!out.contains("lacks the 'house or render' capability"), "render: capability admitted: {out}");

    // listener render is a missing-grant refusal before validation.
    let (is_error, out) = run_shell_kj(&rig, listener, rig.performer, "kj audio render not-a-hash").await;
    assert!(is_error, "listener render should be refused: {out}");
    assert!(out.contains("lacks the 'house or render' capability"), "listener render names the missing grant: {out}");
    assert!(!out.contains("invalid hash"), "listener render denied before the validator: {out}");

    // Sibling house-only verbs are refused before touching a file or device.
    let (is_error, out) = run_shell_kj(&rig, listener, rig.performer, "kj audio beats /nonexistent/track.wav").await;
    assert!(is_error, "listener audio beats should be refused: {out}");
    assert!(out.contains("lacks the 'house' capability"), "audio beats names the missing house grant: {out}");
    assert!(!out.contains("no such file"), "audio beats denied before reading its path: {out}");
    let (is_error, out) = run_shell_kj(&rig, listener, rig.performer, "kj midi panic mock").await;
    assert!(is_error, "listener midi panic should be refused: {out}");
    assert!(out.contains("lacks the 'house' capability"), "midi panic names the missing house grant: {out}");

    // renderer: midi is an ungranted sibling; beats is house-only.
    let (is_error, out) = run_shell_kj(&rig, renderer, rig.performer, "kj midi list").await;
    assert!(is_error, "renderer midi list should be refused: {out}");
    assert!(out.contains("not part of this context's work"), "renderer midi list is a sibling refusal: {out}");
    let (is_error, out) = run_shell_kj(&rig, renderer, rig.performer, "kj audio beats /nonexistent/track.wav").await;
    assert!(is_error, "renderer audio beats should be refused: {out}");
    assert!(out.contains("lacks the 'house' capability"), "renderer beats names the missing house grant: {out}");
    assert!(!out.contains("no such file"), "renderer beats denied before reading its path: {out}");

    // No grant and revoked: every music leaf is refused at the top-level filter.
    for (label, ctx, actor) in [("no grant", plain, plain_principal), ("revoked", revoked, rig.performer)] {
        for command in [
            "kj midi list",
            "kj audio render not-a-hash",
            "kj audio beats /nonexistent/track.wav",
            "kj midi panic mock",
        ] {
            let (is_error, out) = run_shell_kj(&rig, ctx, actor, command).await;
            assert!(is_error, "{label}: `{command}` should be refused: {out}");
            assert!(
                out.contains("not part of this context's work"),
                "{label}: `{command}` refused for the wrong reason: {out}"
            );
        }
    }

    // No side effects: no cue, no presence change, no blocks, no CAS blobs.
    assert!(cues.try_recv().is_none(), "music shell commands published a RenderCue");
    assert_eq!(rig.d.kernel().midi_presence().snapshot(), presence_before, "midi presence changed");
    for (ctx, before) in [listener, renderer, revoked, plain].into_iter().zip(blocks_before) {
        assert_eq!(rig.blocks(ctx), before, "music shell commands wrote a block to {ctx:?}");
    }
    assert_eq!(count_cas_objects(&rig), cas_before, "music shell commands wrote a CAS object");
}

/// Files under a rig's CAS objects directory, for side-effect checks.
fn count_cas_objects(rig: &Rig) -> usize {
    fn count(path: &std::path::Path) -> usize {
        let Ok(entries) = std::fs::read_dir(path) else { return 0 };
        entries
            .flatten()
            .map(|entry| {
                let path = entry.path();
                if path.is_dir() { count(&path) } else { 1 }
            })
            .sum()
    }
    count(&rig.d.kernel().cas().config().objects_dir())
}

/// Each of these verbs writes shared state and refuses a context that lacks its
/// capability, leaving that state as it was.
#[tokio::test]
async fn mutating_verbs_refuse_a_context_without_their_capability() {
    use crate::kj::test_helpers::{performer_caller, register_context, test_dispatcher};

    let d = std::sync::Arc::new(test_dispatcher().await);
    d.kernel()
        .register_builtin_mcp_servers(d.block_store().clone(), d.kernel().file_cache().clone(), None, d.kernel_db().clone())
        .await
        .unwrap();
    let ctx = register_context(&d, Some("narrow"), None, PrincipalId::new());
    // Confirmed, so a latch cannot answer before the capability check.
    let narrow = KjCaller { confirmed: true, ..performer_caller(&d, ctx) };
    let narrow_name = {
        let db = d.kernel_db().lock();
        let pid = db.get_context(ctx).unwrap().unwrap().performer.unwrap();
        db.get_character(pid).unwrap().unwrap().name
    };
    let rc_root = d.kernel().vfs().resolve_real_path_sync(std::path::Path::new(kaijutsu_types::paths::RC_ROOT)).unwrap();
    std::fs::create_dir_all(rc_root.join(&narrow_name)).unwrap();
    std::fs::write(
        rc_root.join(&narrow_name).join("authority.toml"),
        "version = 1\n[native]\ngrants = [\"builtin.file\", \"house\"]\n",
    ).unwrap();
    d.drift_router().write().set_state(ctx, kaijutsu_types::ContextState::Staging).unwrap();
    // `house` lists the administration verbs; it grants none of their writes.
    let mut binding = ContextToolBinding::with_instances(vec![crate::mcp::InstanceId::new("builtin.file")]);
    binding.grant(Capability::House);
    d.kernel()
        .broker()
        .set_binding(ctx, binding)
        .await
        .unwrap();
    let person = privileged(ctx);
    let argv = |line: &str| line.split(' ').map(str::to_string).collect::<Vec<_>>();
    for setup in ["preset save kept", "workspace create kept --path /work/kept"] {
        let r = d.dispatch(&argv(setup), &person).await;
        assert!(r.is_ok(), "{setup}: {}", r.message());
    }

    let reads = ["preset list", "workspace list", "workspace show kept", "embedding show", "policy show builtin.block"];
    let mut before = Vec::new();
    for read in reads {
        let r = d.dispatch(&argv(read), &person).await;
        assert!(r.is_ok(), "{read}: {}", r.message());
        before.push(r.message().to_string());
    }

    for (line, capability) in [
        ("policy set builtin.block --timeout-ms 7", "policy_set"),
        ("preset save added", "operator"),
        ("preset remove kept", "operator"),
        ("preset reseed", "operator"),
        ("workspace create added", "operator"),
        ("workspace add kept /work/added", "operator"),
        ("workspace bind kept", "operator"),
        ("workspace remove kept", "operator"),
        ("embedding set backend/model --dimensions 8", "config-write"),
        ("embedding off", "config-write"),
        ("stage commit", "drift"),
    ] {
        let r = d.dispatch(&argv(line), &narrow).await;
        assert!(
            matches!(&r, KjResult::Err(m) if m.contains("denied") && m.contains(capability)),
            "{line}: {r:?}"
        );
    }

    for (read, before) in reads.iter().zip(&before) {
        let r = d.dispatch(&argv(read), &person).await;
        assert_eq!(r.message(), before, "{read}");
    }
    assert_eq!(d.drift_router().read().context_state(ctx), Some(kaijutsu_types::ContextState::Staging));
    let row = d.kernel_db().lock().get_context(ctx).unwrap().unwrap();
    assert!(row.workspace_id.is_none_or(|id| {
        d.kernel_db().lock().get_workspace(id).unwrap().unwrap().label != "kept"
    }));
}

/// `unbind` records the revocation before the write. When the write fails and
/// the record cannot be taken back, the error says the revocation stands.
#[test]
fn a_failed_unbind_that_leaves_its_revocation_says_so() {
    crate::on_rc_thread(a_failed_unbind_that_leaves_its_revocation_says_so_body);
}

async fn a_failed_unbind_that_leaves_its_revocation_says_so_body() {
    let rig = Rig::new(Some(FILE)).await;
    let ctx = rig.create("c1").await;
    {
        let db = rig.d.kernel_db().lock();
        db.fail_context_binding_writes_for_test().unwrap();
        db.conn_for_ledger()
            .execute_batch("CREATE TRIGGER keep_revocation BEFORE DELETE ON context_binding_revocations \
                BEGIN SELECT RAISE(ABORT, 'simulated undo failure'); END")
            .unwrap();
    }
    let error = rig.d.kernel().broker().unbind(ctx, &InstanceId::new("builtin.file")).await.unwrap_err();
    assert!(error.to_string().contains("revocation is still recorded"), "{error}");
}

#[test]
fn show_reports_unreadable_activations() {
    crate::on_rc_thread(show_reports_unreadable_activations_body);
}

async fn show_reports_unreadable_activations_body() {
    let rig = Rig::new(Some(FILE)).await;
    let ctx = rig.create("c1").await;
    rig.d.kernel_db().lock().conn_for_ledger()
        .execute_batch("ALTER TABLE context_binding_activations RENAME TO gone")
        .unwrap();
    let r = rig.run(&["binding", "show"], &privileged(ctx)).await;
    assert!(matches!(&r, KjResult::Err(m) if m.contains("activat")), "{r:?}");
}

/// Papercut (a): `require_cap` on an empty binding names `authority.toml`,
/// character, and placement instead of blaming RC create scripts.
#[test]
fn empty_binding_require_cap_names_authority_file_character_and_placement() {
    crate::on_rc_thread(empty_binding_require_cap_names_authority_file_character_and_placement_body);
}

async fn empty_binding_require_cap_names_authority_file_character_and_placement_body() {
    let rig = Rig::new(Some(FILE)).await;
    let ctx = rig.create("c1").await;
    let r = rig.run(&["binding", "reset"], &privileged(ctx)).await;
    assert!(r.is_ok(), "{}", r.message());
    let performer_caller = KjCaller::new(crate::invocation::Invocation::new(
        rig.performer,
        Some(ctx),
        kaijutsu_types::SessionId::new(),
    ));
    let err = rig.d.require_cap(&performer_caller, Capability::Fork, "fork").unwrap_err();
    let msg = err.message();
    assert!(msg.contains("authority.toml"), "expected authority.toml in error: {msg}");
    assert!(msg.contains(TEST_PERFORMER), "expected character name in error: {msg}");
    assert!(msg.contains("native"), "expected placement in error: {msg}");
    assert!(!msg.contains("rc create lifecycle"), "must not blame rc create lifecycle: {msg}");
}

/// Cross-context `context.<hex>.*` MCP resource reads are refused even when a
/// context has no stored binding and no authority ceiling.
#[test]
fn cross_context_scoped_mcp_resource_read_is_refused() {
    crate::on_rc_thread(cross_context_scoped_mcp_resource_read_is_refused_body);
}

async fn cross_context_scoped_mcp_resource_read_is_refused_body() {
    let rig = Rig::new(Some(FILE)).await;
    let owner_ctx = rig.create("owner").await;
    let other_ctx = rig.create("other").await;
    let scoped = crate::mcp::context_servers::context_instance_id(owner_ctx, "secret");
    let broker = rig.d.kernel().broker();
    broker
        .register_silently(Feed::new(scoped.clone()), crate::mcp::InstancePolicy::default())
        .await
        .unwrap();
    // Clear `other_ctx` binding so it is empty/unbound.
    let _ = broker.clear_binding(&other_ctx).await;
    let call = crate::mcp::CallContext::new(PrincipalId::new(), other_ctx, kaijutsu_types::SessionId::new(), kaijutsu_types::KernelId::new());
    let err = broker.read_resource(&scoped, FEED_URI, &call).await.unwrap_err();
    assert!(err.to_string().contains("not available") || err.to_string().contains("not permitted") || err.to_string().contains("denied"), "{err}");
}
