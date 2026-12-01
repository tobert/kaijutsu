//! `Ctrl+Z`: kernel-hosted persistent kaish REPL in the shell dock.
//!
//! Pressing `Ctrl+Z` from any context attaches to (or creates) that context's
//! persistent kernel REPL (`actor.repl_attach`) and opens the bottom shell dock
//! (`ActiveSurface::Shell` + `FocusArea::Compose`). Pressing `Ctrl+Z` again or
//! running `fg` / `fg app` / `fg %0` returns to the conversation while keeping
//! the REPL (and any background jobs) alive on the kernel.

use bevy::prelude::*;
use kaijutsu_client::{ReplEntry, ReplJobInfo, ReplJobKind, ReplSnapshot};
use kaijutsu_types::ContextId;

use crate::cell::DocumentCache;
use crate::connection::{RpcActor, RpcResultChannel, RpcResultMessage};
use crate::input::focus::{ActiveSurface, FocusArea};
use crate::input::{Action, ActionFired};
use crate::view::components::GlobalErrorQueue;

/// Client-side state for the kernel-hosted kaish REPL shown in the shell dock.
#[derive(Resource, Default, Debug, Clone)]
pub struct ReplDockState {
    pub in_flight: bool,
    pub repl_id: Option<u64>,
    pub context_id: Option<ContextId>,
    pub cwd: String,
    pub last_exit_code: i32,
    pub entries: Vec<ReplEntry>,
    pub jobs: Vec<ReplJobInfo>,
    pub running: Option<String>,
    pub client_label: String,
}

impl ReplDockState {
    /// Active REPL ID only when attached to `active_context`.
    pub fn active_repl_id(&self, active_context: Option<ContextId>) -> Option<u64> {
        if active_context.is_some() && self.context_id == active_context {
            self.repl_id
        } else {
            None
        }
    }

    pub fn apply_snapshot(&mut self, snap: ReplSnapshot, client_label: String) {
        self.repl_id = Some(snap.repl_id);
        self.context_id = Some(snap.context_id);
        self.cwd = snap.cwd;
        self.last_exit_code = snap.last_exit_code;
        self.entries = snap.entries;
        self.jobs = snap.jobs;
        self.running = None;
        self.client_label = client_label;
    }

    pub fn apply_exec(&mut self, reply: kaijutsu_client::ReplExecReply) {
        self.running = None;
        self.cwd = reply.cwd;
        self.jobs = reply.jobs;
        self.last_exit_code = reply.entry.exit_code;
        if !reply.resume_client {
            if !self.entries.iter().any(|e| e.id == reply.entry.id) {
                self.entries.push(reply.entry);
                if self.entries.len() > 200 {
                    let excess = self.entries.len() - 200;
                    self.entries.drain(..excess);
                }
            }
        }
    }

    pub fn running_bg_jobs(&self) -> usize {
        self.jobs
            .iter()
            .filter(|j| j.kind == ReplJobKind::Kaish && j.status == "Running")
            .count()
    }
}

/// Consume `Action::ToggleShellContext`:
/// - If the shell REPL dock is already focused, return to the conversation.
/// - Otherwise attach to the active context's persistent kernel kaish REPL.
#[allow(clippy::too_many_arguments)]
pub fn handle_toggle_shell_context(
    mut actions: MessageReader<ActionFired>,
    doc_cache: Res<DocumentCache>,
    actor: Option<Res<RpcActor>>,
    results: Res<RpcResultChannel>,
    mut repl: ResMut<ReplDockState>,
    mut focus: ResMut<FocusArea>,
    mut surface: ResMut<ActiveSurface>,
    mut errors: ResMut<GlobalErrorQueue>,
    time: Res<Time>,
) {
    for ActionFired { action, .. } in actions.read() {
        if !matches!(action, Action::ToggleShellContext) {
            continue;
        }
        if matches!(*focus, FocusArea::Compose) && surface.is_shell() {
            *surface = ActiveSurface::Chat;
            *focus = FocusArea::Conversation;
            continue;
        }
        if repl.in_flight {
            errors.push("ctrl+z", "attaching kaish REPL already in flight", time.elapsed_secs_f64());
            continue;
        }
        let Some(current) = doc_cache.active_id() else {
            errors.push("ctrl+z", "no context attached", time.elapsed_secs_f64());
            continue;
        };
        let Some(actor) = actor.as_ref() else {
            errors.push("ctrl+z", "not connected to a kernel", time.elapsed_secs_f64());
            continue;
        };
        repl.in_flight = true;
        let handle = actor.handle.clone();
        let tx = results.sender();
        let label = format!("kaijutsu-app ({})", current.short());
        let label_for_msg = label.clone();
        bevy::tasks::IoTaskPool::get()
            .spawn(async move {
                let result = handle
                    .repl_attach(current, label)
                    .await
                    .map_err(|e| format!("cannot attach kaish REPL: {e}"));
                let _ = tx.send(RpcResultMessage::ReplAttached {
                    client_label: label_for_msg,
                    result,
                });
            })
            .detach();
    }
}

/// Drain [`RpcResultMessage::ReplAttached`] and [`RpcResultMessage::ReplExecuted`].
pub fn handle_repl_results(
    mut results: MessageReader<RpcResultMessage>,
    doc_cache: Res<DocumentCache>,
    mut repl: ResMut<ReplDockState>,
    mut focus: ResMut<FocusArea>,
    mut surface: ResMut<ActiveSurface>,
    mut errors: ResMut<GlobalErrorQueue>,
    time: Res<Time>,
) {
    for msg in results.read() {
        match msg {
            RpcResultMessage::ReplAttached { client_label, result } => {
                repl.in_flight = false;
                match result {
                    Ok(snap) => {
                        // Guard against a context switch while the attach was in flight.
                        if doc_cache.active_id() == Some(snap.context_id) {
                            repl.apply_snapshot(snap.clone(), client_label.clone());
                            *surface = ActiveSurface::Shell;
                            *focus = FocusArea::Compose;
                        }
                    }
                    Err(why) => errors.push("ctrl+z", why.clone(), time.elapsed_secs_f64()),
                }
            }
            RpcResultMessage::ReplExecuted { repl_id, result } => {
                if repl.repl_id != Some(*repl_id) {
                    continue;
                }
                match result {
                    Ok(reply) => {
                        let resume = reply.resume_client;
                        repl.apply_exec(reply.clone());
                        if resume {
                            *surface = ActiveSurface::Chat;
                            *focus = FocusArea::Conversation;
                        }
                    }
                    Err(why) => {
                        repl.running = None;
                        errors.push("kaish", why.clone(), time.elapsed_secs_f64());
                    }
                }
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod system_tests {
    use super::*;
    use kaijutsu_client::{ReplExecReply, ReplSnapshot};

    fn app() -> App {
        let mut app = App::new();
        app.add_plugins(MinimalPlugins)
            .add_message::<ActionFired>()
            .add_message::<RpcResultMessage>()
            .init_resource::<GlobalErrorQueue>()
            .init_resource::<DocumentCache>()
            .init_resource::<ReplDockState>()
            .init_resource::<FocusArea>()
            .init_resource::<ActiveSurface>()
            .insert_resource(RpcResultChannel::new())
            .add_systems(Update, (handle_toggle_shell_context, handle_repl_results).chain());
        app
    }

    fn errors(app: &App) -> Vec<String> {
        app.world().resource::<GlobalErrorQueue>().entries.iter().map(|e| e.message.clone()).collect()
    }

    fn press(app: &mut App) {
        app.world_mut()
            .write_message(ActionFired::new(Action::ToggleShellContext, crate::input::InputContext::Global));
        app.update();
    }

    #[test]
    fn repl_attach_opens_shell_dock_and_fg_returns_to_conversation() {
        let mut app = app();
        let ctx = ContextId::new();
        app.world_mut().resource_mut::<DocumentCache>().set_active(ctx);
        app.world_mut().resource_mut::<ReplDockState>().in_flight = true;
        app.world_mut().write_message(RpcResultMessage::ReplAttached {
            client_label: "kaijutsu-app (ctx)".into(),
            result: Ok(ReplSnapshot {
                repl_id: 7,
                context_id: ctx,
                cwd: "/tmp".into(),
                last_exit_code: 0,
                entries: Vec::new(),
                history: Vec::new(),
                jobs: Vec::new(),
            }),
        });
        app.update();
        assert_eq!(*app.world().resource::<ActiveSurface>(), ActiveSurface::Shell);
        assert_eq!(*app.world().resource::<FocusArea>(), FocusArea::Compose);
        assert_eq!(app.world().resource::<ReplDockState>().repl_id, Some(7));

        // `fg` reply returns to conversation.
        app.world_mut().write_message(RpcResultMessage::ReplExecuted {
            repl_id: 7,
            result: Ok(ReplExecReply {
                entry: ReplEntry {
                    id: 1,
                    command: "fg".into(),
                    stdout: String::new(),
                    stderr: String::new(),
                    exit_code: 0,
                    elapsed_ms: 1,
                    data_json: None,
                },
                cwd: "/tmp".into(),
                jobs: Vec::new(),
                resume_client: true,
                host_suspend: false,
            }),
        });
        app.update();
        assert_eq!(*app.world().resource::<ActiveSurface>(), ActiveSurface::Chat);
        assert_eq!(*app.world().resource::<FocusArea>(), FocusArea::Conversation);
    }

    #[test]
    fn ctrl_z_while_in_shell_dock_closes_back_to_conversation() {
        let mut app = app();
        *app.world_mut().resource_mut::<ActiveSurface>() = ActiveSurface::Shell;
        *app.world_mut().resource_mut::<FocusArea>() = FocusArea::Compose;
        press(&mut app);
        assert_eq!(*app.world().resource::<ActiveSurface>(), ActiveSurface::Chat);
        assert_eq!(*app.world().resource::<FocusArea>(), FocusArea::Conversation);
    }

    #[test]
    fn a_press_with_no_context_on_screen_says_so() {
        let mut app = app();
        press(&mut app);
        assert!(errors(&app).iter().any(|e| e.contains("no context attached")), "{:?}", errors(&app));
    }
}
