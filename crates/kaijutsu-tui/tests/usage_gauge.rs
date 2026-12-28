//! Exercise the conversation's status line through a real listing during a tool loop.

mod support;

use std::sync::Arc;
use std::time::Duration;

use kaijutsu_client::{HostKeyPolicy, KeySource, ServerEvent, SshConfig};
use kaijutsu_kernel::kernel_db::{BackendModelRow, BackendRow, CharacterModelRow};
use kaijutsu_kernel::llm::{MockClient, Provider, stream::StreamEvent};
use kaijutsu_server::SshServerConfig;
use kaijutsu_tui::app::{App, ContextView};
use kaijutsu_tui::{bridge::KernelBridge, refresh, render};
use kaijutsu_types::{AskVerdict, BackendId, PrincipalId, now_millis};
use ratatui::{Terminal, backend::TestBackend};

fn tool_step(step: usize, input: Option<u64>, output: Option<u64>) -> Vec<StreamEvent> {
    vec![
        StreamEvent::ToolUse {
            id: format!("call_{step}"), name: "shell".into(), signature: None,
            input: serde_json::json!({"command": format!("echo step-{step}")}),
        },
        StreamEvent::Done { stop_reason: Some("tool_use".into()), input_tokens: input, output_tokens: output, extra: None },
    ]
}

#[tokio::test]
async fn usage_gauge_refreshes_inside_a_tool_loop() {
    tokio::task::LocalSet::new().run_until(check_usage_gauge()).await;
}

async fn check_usage_gauge() {
    let (server, kernel) = support::EphemeralServer::start_with_kernel_handle();
    let kernel = kernel.await.unwrap();
    let performer = SshServerConfig::EPHEMERAL_PERFORMER;
    {
        let db = kernel.kernel_db.lock();
        let who = db.get_character_by_name(performer).unwrap().unwrap().principal_id;
        let backend = db.upsert_backend(&BackendRow {
            backend_id: BackendId::new(), name: "mock".into(), kind: "mock".into(), base_url: None,
            api_key_env: None, api_key_file: None, key_optional: true, request_timeout_secs: None,
            idle_timeout_secs: None, max_concurrent: None, created_at: 0, created_by: PrincipalId::system(),
        }).unwrap();
        db.set_backend_model(&BackendModelRow {
            backend_id: backend.backend_id, model_id: "fixture".into(), context_window: Some(272_000),
            extra: None, tunables: Default::default(), embedding_profile: None,
        }).unwrap();
        db.set_character_model(&CharacterModelRow {
            principal_id: who, backend_id: backend.backend_id, model: "fixture".into(), max_tokens: Some(4096),
            temperature: None, top_p: None, effort: None, thinking_budget: None, thinking_style: None,
            decide: None, preview_kib: None, verbosity: None, reasoning_summary: None, context_cap: None, replay_phase: None,
        }).unwrap();
    }
    let mock = MockClient::new("").with_scripted_stream(vec![
        tool_step(1, Some(207_000), Some(100)),
        tool_step(2, Some(207_400), Some(200)),
        tool_step(3, Some(208_000), Some(200)),
        tool_step(4, None, None),
        vec![StreamEvent::TextStart, StreamEvent::TextDelta("Finished.".into()), StreamEvent::TextEnd,
            StreamEvent::Done { stop_reason: Some("end_turn".into()), input_tokens: None, output_tokens: None, extra: None }],
    ]);
    kernel.kernel.llm().write().await.register("mock", Arc::new(Provider::Mock(mock)));

    let bridge = KernelBridge::connect(SshConfig {
        host: server.addr.ip().to_string(), port: server.addr.port(), username: "tester".into(),
        key_source: KeySource::InMemory(server.root_key.clone()), host_key_policy: HostKeyPolicy::AcceptAny,
    }, None, Some(performer.into()), Duration::from_secs(10)).await.unwrap();
    let actor = bridge.actor();
    let parent = kaijutsu_client::choose_parent(None, &bridge.list_contexts().await.unwrap()).unwrap().context_id;
    let (info, _) = bridge.create_child(parent, "usage-probe").await.unwrap();
    let ctx = info.id;
    assert_eq!(info.context_used_tokens, None, "a context with no measured call has no figure");
    let (mirror, _feed) = bridge.hydrate_context(ctx).await.unwrap();
    let mut app = App::new("tester");
    app.set_contexts(vec![info]);
    app.views.insert(ctx, ContextView::new(mirror));
    app.switch_to(ctx);
    let mut terminal = Terminal::new(TestBackend::new(110, 36)).unwrap();
    let mut events = actor.subscribe_events();
    let mut ledger = actor.ledger();
    actor.prompt("Run the steps", ctx).await.unwrap();
    let turn = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let event = events.recv().await.unwrap();
            if let ServerEvent::TurnStarted { context_id, turn_id, .. } = event
                && context_id == ctx
            {
                app.turns.observe(&event, &mut app.contexts);
                break turn_id;
            }
        }
    }).await.expect("the turn starts");

    // Each open ask holds the just-finished call before the next one can
    // replace its snapshot. Denying them keeps host execution out of the test.
    let mut answered = Vec::new();
    let mut last_call_at = None;
    for (used, figure) in [
        (207_100, "207.1/272k"), (207_600, "207.6/272k"),
        (208_200, "208.2/272k"), (208_200, "208.2/272k"),
    ] {
        let pending = |ask: &&kaijutsu_types::AskSummary| ask.context_id == Some(ctx) && !answered.contains(&ask.request_id);
        let ask_id = tokio::time::timeout(Duration::from_secs(10), ledger.wait_for(|l| l.open.values().any(|a| pending(&a))))
            .await.expect("the next tool must reach review").unwrap().open.values().find(pending).unwrap().request_id.clone();
        let round = refresh::fetch(bridge.clone(), app.listing_epoch()).await;
        let row = round.contexts.as_ref().expect("listContexts succeeded").iter().find(|c| c.id == ctx).unwrap();
        assert!(row.hud.turn_in_flight, "the snapshot must land before the turn ends");
        assert_eq!((row.context_used_tokens, row.context_window), (Some(used), Some(272_000)), "listContexts snapshot");
        assert!(row.last_call_at.is_some());
        if answered.len() == 3 {
            assert_eq!(row.last_call_at, last_call_at, "no usage leaves the previous measurement intact");
        }
        last_call_at = row.last_call_at;

        refresh::apply(&mut app, round);
        render::draw_screen(&mut terminal, &mut app, now_millis(), false).unwrap();
        let status: String = terminal.backend().buffer().content.chunks(110).last().unwrap().iter().map(|c| c.symbol()).collect();
        assert!(status.contains(figure), "expected {figure} on the conversation status line: {status:?}");

        actor.decide_ask(ask_id.clone(), AskVerdict::Deny, None).await.unwrap().expect("deny the held step");
        answered.push(ask_id);
    }
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            match events.recv().await.unwrap() {
                ServerEvent::TurnCompleted { context_id, turn_id, .. } if context_id == ctx => {
                    assert_eq!(turn_id, turn);
                    break;
                }
                ServerEvent::TurnStarted { context_id, .. } if context_id == ctx => panic!("a second turn started"),
                ServerEvent::TurnFailed { context_id, error, .. } if context_id == ctx => panic!("the tool loop failed: {error}"),
                _ => {}
            }
        }
    }).await.expect("the same turn completes when the last tool is settled");
}
