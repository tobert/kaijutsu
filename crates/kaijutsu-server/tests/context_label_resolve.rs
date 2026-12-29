//! `resolveContextLabel` (DB-driven label lookup) and the `joinContext`
//! registry-heal it exists to support — server-side halves of the
//! label upsert/attach decision its callers (tui, acp, cli, audio runtime) make.
//!
//! `join_context_heals_registry_for_an_archived_context_after_restart` below
//! also narrows an earlier claim that an MCP-created context goes invisible
//! to `kj context list` after a kernel restart: boot-time recovery
//! (`create_shared_kernel`'s "Recover contexts" step, `rpc.rs`) already
//! re-registers every NON-ARCHIVED context into the DriftRouter on every
//! boot via `KernelDb::list_active_contexts` (`WHERE archived_at IS NULL`) —
//! confirmed by `list_contexts_recovers_live_context_after_restart` here. So
//! a live or concluded context surviving a restart is NOT actually
//! registry-invisible today; that claim does not reproduce against current
//! code. The one context state boot recovery genuinely skips is
//! `archived_at IS NOT NULL` — an archived context's DriftRouter entry
//! really does not survive a restart, and that's the real, narrow gap
//! `joinContext`'s heal (added alongside this fix) closes.

use crate::common;
use common::*;

/// `resolveContextLabel` must find a context by label straight from
/// `KernelDb`, independent of whatever `listContexts`' registry currently
/// holds — this is the lookup an upsert/attach decision is built on.
#[test]
fn resolve_context_label_is_db_driven_not_registry_driven() {
    run_local(|| async {
        let addr = start_server().await;
        let client = connect_client(addr).await;
        let (kernel, _kernel_id) = client.bind_kernel().await.unwrap();

        // No context holds this label yet.
        let miss = kernel.resolve_context_label("resolve-label-miss").await.unwrap();
        assert!(miss.is_none(), "an unused label must resolve to None");

        let context_id = create_context(&kernel, "resolve-label-hit").await.unwrap();
        let hit = kernel
            .resolve_context_label("resolve-label-hit")
            .await
            .unwrap()
            .expect("just-created label must resolve");
        assert_eq!(hit.id, context_id);
        assert_eq!(hit.label, "resolve-label-hit");
        assert!(hit.concluded_at.is_none(), "fresh context is not concluded");
        assert!(!hit.archived, "fresh context is not archived");
    });
}

/// The concluded/archived half of the upsert decision: `resolveContextLabel`
/// must report `concluded_at`/`archived` honestly so the MCP layer knows not
/// to resurrect the context and must mint a suffixed label instead.
#[test]
fn resolve_context_label_reports_concluded_state() {
    run_local(|| async {
        let addr = start_server().await;
        let client = connect_client(addr).await;
        let (kernel, _kernel_id) = client.bind_kernel().await.unwrap();

        let context_id = create_context(&kernel, "resolve-label-concluded").await.unwrap();
        context_verb(&kernel, "conclude", context_id, &[]).await;

        let row = kernel
            .resolve_context_label("resolve-label-concluded")
            .await
            .unwrap()
            .expect("concluded context's label row must still resolve — it is not resurrected \
                     silently, but the caller needs to SEE it to decide not to reuse it");
        assert_eq!(row.id, context_id);
        assert!(
            row.concluded_at.is_some(),
            "resolve_context_label must surface concluded_at so a caller \
             knows not to attach"
        );
    });
}

/// Stop `first` and start a second `SshServer` on a fresh ephemeral port
/// over the same on-disk `state_dir`: a kernel restart. `create_shared_kernel`
/// builds every in-memory structure (the DriftRouter chief among them) from
/// scratch on every call, while KernelDb/BlockStore reopen the same durable
/// files. The first server must be gone first: one kernel per data directory
/// (`docs/operating.md`).
async fn simulate_kernel_restart(first: StateDirServer, state_dir: std::path::PathBuf) -> std::net::SocketAddr {
    first.stop().await;
    start_server_with_state_dir(state_dir).await
}

/// Establishes the baseline this whole file leans on: an ordinary (never
/// archived) context survives a simulated restart WITHOUT needing
/// `joinContext`'s heal at all, because boot recovery already re-registered
/// it. Written first so a future change to the recovery step that breaks
/// this gets caught right here, not misattributed to the heal logic below.
#[test]
fn list_contexts_recovers_live_context_after_restart() {
    run_local(|| async {
        let tmp = tempfile::tempdir().unwrap();
        let state_dir = tmp.path().to_path_buf();

        let server = start_state_dir_server(state_dir.clone()).await;
        let (context_id, label) = {
            let addr = server.addr;
            let client = connect_client(addr).await;
            let (kernel, _kernel_id) = client.bind_kernel().await.unwrap();
            let label = "restart-recovery-test".to_string();
            let context_id = create_context(&kernel, &label).await.unwrap();
            (context_id, label)
        };

        let addr2 = simulate_kernel_restart(server, state_dir).await;
        let client2 = connect_client(addr2).await;
        let (kernel2, _kernel_id2) = client2.bind_kernel().await.unwrap();

        let after_restart = kernel2.list_contexts().await.unwrap();
        let found = after_restart.iter().find(|c| c.id == context_id).expect(
            "a non-archived context must already be visible in listContexts right after a \
             restart, via create_shared_kernel's boot-time KernelDb recovery — no joinContext \
             call needed",
        );
        assert_eq!(found.label, label);
    });
}

/// The kernel boots with no document in memory. The first call into an old
/// context may be `kjc --context`, which reads nothing beforehand.
#[test]
fn a_kj_verb_runs_in_a_context_nothing_has_loaded_since_the_restart() {
    run_local(|| async {
        let tmp = tempfile::tempdir().unwrap();
        let state_dir = tmp.path().to_path_buf();
        let server = start_state_dir_server(state_dir.clone()).await;
        let context_id = {
            let client = connect_client(server.addr).await;
            let (kernel, _) = client.bind_kernel().await.unwrap();
            create_context(&kernel, "cold-kj").await.unwrap()
        };

        let addr = simulate_kernel_restart(server, state_dir).await;
        let client = connect_client(addr).await;
        let (kernel, _) = client.bind_kernel().await.unwrap();
        for quiet in [false, true] {
            let argv = ["context".to_string(), "info".to_string()];
            let result = if quiet { kernel.execute_kj_quiet(context_id, &argv).await } else { kernel.execute_kj(context_id, &argv).await };
            result.expect("the verb runs in a cold context");
        }
    });
}

/// The real registry gap: `KernelDb::list_active_contexts` (the query boot
/// recovery walks) filters `WHERE archived_at IS NULL`, so an archived
/// context's DriftRouter entry does NOT survive a restart — unlike the live/
/// concluded case above. `joinContext` must heal it from the durable
/// KernelDb row instead of hard-failing with "use createContext first", and
/// the heal must make it visible to `listContexts` again too (the `kj
/// context list` data source). The heal is addressed by context id, not by
/// label: an archived context releases its label for reuse, so
/// `resolveContextLabel` no longer finds it.
#[test]
fn join_context_heals_registry_for_an_archived_context_after_restart() {
    run_local(|| async {
        let tmp = tempfile::tempdir().unwrap();
        let state_dir = tmp.path().to_path_buf();

        let server = start_state_dir_server(state_dir.clone()).await;
        let (context_id, label) = {
            let addr = server.addr;
            let client = connect_client(addr).await;
            let (kernel, _kernel_id) = client.bind_kernel().await.unwrap();
            let label = "restart-heal-archived-test".to_string();
            let context_id = create_context(&kernel, &label).await.unwrap();
            kernel
                .join_context(context_id, "pre-restart-instance")
                .await
                .unwrap();
            context_verb(&kernel, "archive", context_id, &["--confirm"]).await;
            (context_id, label)
        };

        let addr2 = simulate_kernel_restart(server, state_dir).await;
        let client2 = connect_client(addr2).await;
        let (kernel2, _kernel_id2) = client2.bind_kernel().await.unwrap();

        // Label resolution finds the LIVE holder only: an archived context
        // keeps its name on the row but stops holding it, so the label is
        // free to give again (`find_context_by_label`, `WHERE archived_at IS
        // NULL`). The heal below therefore cannot start from the label — it
        // starts from the durable context id, which is what `joinContext`
        // takes.
        assert!(
            kernel2.resolve_context_label(&label).await.unwrap().is_none(),
            "an archived context must not hold its label against reuse"
        );

        // Unlike the non-archived case, the fresh DriftRouter genuinely has
        // never heard of this one: boot recovery's `list_active_contexts`
        // excludes archived rows.
        let before_join = kernel2.list_contexts().await.unwrap();
        assert!(
            !before_join.iter().any(|c| c.id == context_id),
            "an archived context must be missing from the registry-driven listContexts \
             right after a restart — if this fails, boot recovery started covering \
             archived contexts too and this test (and joinContext's heal) can be dropped"
        );

        // Attach: joinContext must heal the registry rather than failing with
        // "use createContext first".
        let joined = kernel2
            .join_context(context_id, "post-restart-instance")
            .await
            .unwrap_or_else(|e| {
                panic!(
                    "join_context must heal the registry from the durable KernelDb row \
                     instead of hard-failing on an archived context after a restart, got: {e}"
                )
            });
        assert_eq!(joined, context_id);

        // And now `kj context list`'s own data source shows it again.
        let after_join = kernel2.list_contexts().await.unwrap();
        let found = after_join
            .iter()
            .find(|c| c.id == context_id)
            .expect(
                "join_context's registry heal must make the context visible to \
                 listContexts again",
            );
        assert_eq!(found.label, label);
    });
}

/// The heal above must respect the row's state. An archived context's label
/// is free for reuse, so by the time a client re-joins an archived context
/// after a restart, a live context may hold the same label. Registering the
/// archived row as live collided on that label and failed the join
/// permanently for every client that had cached the archived id.
#[test]
fn join_context_heals_an_archived_context_whose_label_a_live_context_holds() {
    run_local(|| async {
        let tmp = tempfile::tempdir().unwrap();
        let state_dir = tmp.path().to_path_buf();
        let label = "restart-heal-reused-label-test".to_string();

        let server = start_state_dir_server(state_dir.clone()).await;
        let (archived_id, live_id) = {
            let addr = server.addr;
            let client = connect_client(addr).await;
            let (kernel, _kernel_id) = client.bind_kernel().await.unwrap();
            let archived_id = create_context(&kernel, &label).await.unwrap();
            context_verb(&kernel, "archive", archived_id, &["--confirm"]).await;
            // The label is free again; a second context takes it while the
            // first is still archived.
            let live_id = create_context(&kernel, &label).await.unwrap();
            assert_ne!(archived_id, live_id);
            (archived_id, live_id)
        };

        let addr2 = simulate_kernel_restart(server, state_dir).await;
        let client2 = connect_client(addr2).await;
        let (kernel2, _kernel_id2) = client2.bind_kernel().await.unwrap();

        // Boot recovery registered the live holder; the label resolves to it.
        let hit = kernel2
            .resolve_context_label(&label)
            .await
            .unwrap()
            .expect("the live holder must resolve after the restart");
        assert_eq!(hit.id, live_id);

        // Re-joining the archived id must heal it beside the live holder,
        // not fail on the label the live holder legitimately owns.
        let joined = kernel2
            .join_context(archived_id, "post-restart-instance")
            .await
            .unwrap_or_else(|e| {
                panic!(
                    "join_context must heal an archived row without contending for a \
                     label a live context holds, got: {e}"
                )
            });
        assert_eq!(joined, archived_id);

        // The live holder keeps the label; the archived one is listed as archived.
        let hit = kernel2.resolve_context_label(&label).await.unwrap().unwrap();
        assert_eq!(hit.id, live_id, "the heal must not steal the label from the live holder");
        let listed = kernel2.list_contexts().await.unwrap();
        assert!(
            listed.iter().any(|c| c.id == archived_id),
            "the healed archived context must be visible to listContexts"
        );
        assert!(listed.iter().any(|c| c.id == live_id), "the live holder must stay listed");
    });
}

/// `ContextHandleInfo.cwd` must round-trip through
/// BOTH surfaces:
/// `resolveContextLabel` (DB-driven, `write_context_row_to_handle_info`) and
/// `listContexts` (registry-driven, the per-row loop in `list_contexts`).
/// This is the regression guard for the ACP `session/list` fix
/// (`crates/kaijutsu-acp`): `listContexts` used to carry no cwd at all,
/// forcing a per-context `getContextCwd` RPC loop — one round trip per
/// context.
#[test]
fn context_cwd_round_trips_through_resolve_context_label_and_list_contexts() {
    run_local(|| async {
        let addr = start_server().await;
        let client = connect_client(addr).await;
        let (kernel, _kernel_id) = client.bind_kernel().await.unwrap();

        let context_id = create_context(&kernel, "cwd-wire-test").await.unwrap();

        // Unset: honest absence on both surfaces.
        let before = kernel
            .resolve_context_label("cwd-wire-test")
            .await
            .unwrap()
            .expect("just-created label must resolve");
        assert_eq!(
            before.cwd, None,
            "a context nobody has run a shell command against yet must resolve with cwd = None"
        );
        let before_list = kernel.list_contexts().await.unwrap();
        let before_found = before_list
            .iter()
            .find(|c| c.id == context_id)
            .expect("just-created context must appear in listContexts");
        assert_eq!(before_found.cwd, None);

        // setContextCwd validates against the real filesystem, so this
        // needs a directory that genuinely exists.
        let tmp = tempfile::tempdir().unwrap();
        let real_dir = tmp.path().canonicalize().unwrap();
        kernel
            .set_context_cwd(context_id, real_dir.to_str().unwrap())
            .await
            .unwrap();

        let after = kernel
            .resolve_context_label("cwd-wire-test")
            .await
            .unwrap()
            .expect("label still resolves after the cwd is set");
        assert_eq!(
            after.cwd,
            Some(real_dir.clone()),
            "setContextCwd must be visible on the very next DB-driven read"
        );

        let after_list = kernel.list_contexts().await.unwrap();
        let after_found = after_list
            .iter()
            .find(|c| c.id == context_id)
            .expect("context must still appear in listContexts");
        assert_eq!(
            after_found.cwd,
            Some(real_dir),
            "listContexts must carry the same cwd resolveContextLabel does — \
             a caller must never have to loop getContextCwd per context to \
             learn what listContexts itself could have told it"
        );
    });
}
