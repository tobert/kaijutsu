use rusqlite::params;

use kaijutsu_types::{CastId, DocKind, WorkspaceId};

use super::*;
use crate::kernel_db::{
    BackendModelRow, BackendRow, CharacterModelRow, CharacterRow, CharacterSlotRow, ContextRow, DocumentRow, ModelTunablesRow,
    blob_param, insert_context_with_doc, make_context_row, now_millis,
    setup_test_db,
};
use crate::kj::context::{CharacterPlacement, insert_new_context_rows};

/// One slot of a fixture cast: a named set of slots a test hands a
/// character with `default_cast`.
#[derive(Clone)]
struct CastSlotRow {
    cast_id: CastId,
    role: String,
    backend_id: BackendId,
    model: String,
    max_tokens: Option<i64>,
    temperature: Option<f64>,
    top_p: Option<f64>,
    effort: Option<String>,
    thinking_budget: Option<i64>,
    thinking_style: Option<String>,
}

struct World {
    db: KernelDb,
    /// The fixture casts: label and slots by id.
    casts: std::cell::RefCell<std::collections::HashMap<CastId, (String, Vec<CastSlotRow>)>>,
    ws: WorkspaceId,
    anthropic: BackendId,
    deepseek: BackendId,
    /// A council server (kind `council`).
    nagaya: BackendId,
    /// Next `created_at` a test context takes, so creation order is explicit.
    clock: std::cell::Cell<i64>,
}

fn world() -> World {
    let db = KernelDb::temporary().unwrap();
    let ws = setup_test_db(&db);
    let backend = |name: &str, kind: &str| {
        db.upsert_backend(&BackendRow {
            backend_id: BackendId::new(),
            name: name.into(),
            kind: kind.into(),
            base_url: None,
            api_key_env: None,
            api_key_file: None,
            key_optional: false,
            request_timeout_secs: None,
            idle_timeout_secs: None,
            max_concurrent: None,
            created_at: now_millis(),
            created_by: PrincipalId::system(),
        })
        .unwrap()
        .backend_id
    };
    let anthropic = backend("anthropic", "anthropic");
    let deepseek = backend("deepseek", "deepseek");
    let nagaya = backend("nagaya", "council");
    World { db, casts: Default::default(), ws, anthropic, deepseek, nagaya, clock: std::cell::Cell::new(1_000) }
}

impl World {
    fn character(&self, name: &str) -> PrincipalId {
        let principal_id = PrincipalId::new();
        self.db
            .insert_character(&CharacterRow { rc_dir: Some("coder".into()), console_ctx: None, mcp_hub_ctx: None,
                principal_id,
                name: name.into(),
                created_at: 0,
                retired_at: None,
                handoff_ctx: None,
                root_ctx: None,
                root: false,
            })
            .unwrap();
        principal_id
    }

    fn model_row(&self, backend: BackendId, model: &str, tunables: ModelTunablesRow, window: Option<i64>) {
        self.db
            .set_backend_model(&BackendModelRow {
                backend_id: backend,
                model_id: model.into(),
                context_window: window,
                extra: None,
                tunables,
                embedding_profile: None,
            })
            .unwrap();
    }

    fn slot(&self, cast: CastId, role: &str, backend: BackendId, model: &str, max_tokens: Option<i64>) -> CastSlotRow {
        let row = CastSlotRow {
            cast_id: cast,
            role: role.into(),
            backend_id: backend,
            model: model.into(),
            max_tokens,
            temperature: None,
            top_p: None,
            effort: None,
            thinking_budget: None,
            thinking_style: None,
        };
        self.set_cast_slot(&row);
        row
    }

    /// Record `row` in its fixture cast.
    fn set_cast_slot(&self, row: &CastSlotRow) {
        let mut casts = self.casts.borrow_mut();
        let (_, slots) = casts.get_mut(&row.cast_id).expect("a slot goes in a cast made with `cast`");
        slots.retain(|slot| slot.role != row.role);
        slots.push(row.clone());
    }

    fn cast(&self, label: &str) -> CastId {
        let cast_id = CastId::new();
        self.casts.borrow_mut().insert(cast_id, (label.to_string(), Vec::new()));
        cast_id
    }

    /// Give `character`, in place of what it had, the cast's `distill` and
    /// `image` slots and its one chat role as the character's model. A `gate`
    /// slot becomes `image`; a `judge` slot has no place on a character and
    /// is left out.
    fn default_cast(&self, character: PrincipalId, cast: CastId) {
        for existing in self.db.list_character_slots(character).unwrap() {
            self.db.delete_character_slot(character, &existing.role).unwrap();
        }
        self.db.delete_character_model(character).unwrap();
        let casts = self.casts.borrow();
        let (_, slots) = &casts[&cast];
        let chat: Vec<&CastSlotRow> =
            slots.iter().filter(|slot| !matches!(slot.role.as_str(), "distill" | "gate" | "judge")).collect();
        assert!(chat.len() <= 1, "a character has one model; the cast has {} chat roles", chat.len());
        if let Some(slot) = chat.first() {
            self.db
                .set_character_model(&CharacterModelRow {
                    principal_id: character,
                    backend_id: slot.backend_id,
                    model: slot.model.clone(),
                    max_tokens: slot.max_tokens,
                    temperature: slot.temperature,
                    top_p: slot.top_p,
                    effort: slot.effort.clone(),
                    thinking_budget: slot.thinking_budget,
                    thinking_style: slot.thinking_style.clone(),
                    decide: None, preview_kib: None, verbosity: None, reasoning_summary: None, context_cap: None, replay_phase: None,
                })
                .unwrap();
        }
        for slot in slots.iter().filter(|slot| matches!(slot.role.as_str(), "distill" | "image")) {
            self.db
                .set_character_slot(&CharacterSlotRow {
                    principal_id: character,
                    role: slot.role.clone(),
                    backend_id: slot.backend_id,
                    model: slot.model.clone(),
                    max_tokens: slot.max_tokens,
                    temperature: slot.temperature,
                    top_p: slot.top_p,
                    effort: slot.effort.clone(),
                    thinking_budget: slot.thinking_budget,
                    thinking_style: slot.thinking_style.clone(),
                })
                .unwrap();
        }
        for slot in slots.iter().filter(|slot| slot.role == "gate") {
            self.db
                .set_character_slot(&CharacterSlotRow {
                    principal_id: character,
                    role: "image".into(),
                    backend_id: slot.backend_id,
                    model: slot.model.clone(),
                    max_tokens: slot.max_tokens,
                    temperature: slot.temperature,
                    top_p: slot.top_p,
                    effort: slot.effort.clone(),
                    thinking_budget: slot.thinking_budget,
                    thinking_style: slot.thinking_style.clone(),
                })
                .unwrap();
        }
    }

    /// The standard cast: coder and judge slots on deepseek `ds-flash`, whose
    /// model row carries `max_tokens` 4096 and a 64000 window, and a gate slot
    /// on the council server. The judge slot sets its own `max_tokens`. On the
    /// current schema the coder slot is the character's model.
    fn house(&self) -> CastId {
        self.model_row(
            self.deepseek,
            "ds-flash",
            ModelTunablesRow { max_tokens: Some(4096), top_p: Some(0.9), ..Default::default() },
            Some(64_000),
        );
        let house = self.cast("house");
        self.slot(house, "coder", self.deepseek, "ds-flash", None);
        self.slot(house, "judge", self.deepseek, "ds-flash", Some(2048));
        self.slot(house, "gate", self.nagaya, "gemma", None);
        house
    }

    fn ctx(&self, label: &str, forked_from: Option<&ContextRow>) -> ContextRow {
        let mut row = make_context_row(Some(label));
        row.forked_from = forked_from.map(|f| f.context_id);
        row.created_at = self.clock.get();
        self.clock.set(self.clock.get() + 1);
        insert_context_with_doc(&self.db, &row, self.ws);
        row
    }

    fn exec(&self, sql: &str, params: impl rusqlite::Params) {
        self.db.conn.execute(sql, params).unwrap();
    }

    fn archive(&self, ctx: &ContextRow) {
        self.exec(
            "UPDATE contexts SET archived_at = 5 WHERE context_id = ?1",
            params![blob_param(ctx.context_id.as_bytes())],
        );
    }

    fn cc(&self, ctx: &ContextRow) -> Option<ContextCharacterRow> {
        self.db.context_character(ctx.context_id).unwrap()
    }

    fn slots(&self, ctx: &ContextRow) -> Vec<ContextSlotRow> {
        self.db.list_context_slots(ctx.context_id).unwrap()
    }

    /// Rows in `table`. `context_characters` counts the performed contexts;
    /// no table has that name.
    fn count(&self, table: &str) -> i64 {
        let sql = if table == "context_characters" {
            "SELECT COUNT(*) FROM contexts WHERE performer IS NOT NULL".to_string()
        } else {
            format!("SELECT COUNT(*) FROM {table}")
        };
        self.db.conn.query_row(&sql, [], |r| r.get(0)).unwrap()
    }
}

/// A slot's content without its context, for comparing two contexts' copies.
fn content(slots: Vec<ContextSlotRow>) -> Vec<ContextSlotRow> {
    let nil = ContextId::try_from_slice(&[0; 16]).expect("sixteen bytes");
    slots.into_iter().map(|s| ContextSlotRow { context_id: nil, ..s }).collect()
}

// ── API ─────────────────────────────────────────────────────────────

#[test]
fn write_copies_the_cast_and_fills_unset_parameters_from_the_model_row() {
    let w = world();
    let house = w.house();
    let mut coder = w.slot(house, "coder", w.deepseek, "ds-flash", None);
    coder.temperature = Some(0.2);
    w.set_cast_slot(&coder);
    w.slot(house, "distill", w.deepseek, "ds-flash", Some(2048));
    let who = w.character("coder");
    w.default_cast(who, house);
    let conv = w.ctx("conv", None);

    let row = w.db.write_context_character(conv.context_id, who, None, Some("be terse")).unwrap();

    let slot = w.db.context_slot(conv.context_id, "model").unwrap().expect("model slot");
    assert_eq!(slot.max_tokens, Some(4096), "the model row supplies the slot's unset max_tokens");
    assert_eq!(slot.temperature, Some(0.2), "a parameter the slot sets wins");
    assert_eq!(slot.top_p, Some(0.9), "an unset parameter takes the model row's value");
    assert_eq!(slot.context_window, Some(64_000));
    assert_eq!(slot.effort, None, "an unset parameter stays unset: no value of our own");
    let distill = w.db.context_slot(conv.context_id, "distill").unwrap().unwrap();
    assert_eq!(distill.max_tokens, Some(2048), "the slot's own max_tokens wins over the model row");
    let image = w.db.context_slot(conv.context_id, "image").unwrap().unwrap();
    assert_eq!((image.backend_id, image.max_tokens), (w.nagaya, None), "a council server needs no max_tokens");
    assert_eq!(row.persona.as_deref(), Some("be terse"));
    assert_eq!((row.principal_id, row.supervisor_ctx), (who, None));
    assert_eq!(w.cc(&conv), Some(row));
}

/// A cast edit after create changes no context's slots; a context written
/// after the edit copies the new cast.
#[test]
fn a_cast_edit_after_create_changes_no_slots_and_a_later_context_copies_it() {
    let w = world();
    let house = w.house();
    let who = w.character("coder");
    w.default_cast(who, house);
    let first = w.ctx("first", None);
    w.db.write_context_character(first.context_id, who, None, None).unwrap();
    let before = content(w.slots(&first));

    w.model_row(w.anthropic, "claude-x", ModelTunablesRow { max_tokens: Some(9000), ..Default::default() }, None);
    w.slot(house, "coder", w.anthropic, "claude-x", None);
    w.default_cast(who, house);
    w.model_row(w.deepseek, "ds-flash", ModelTunablesRow { max_tokens: Some(1), ..Default::default() }, None);
    let second = w.ctx("second", None);
    w.db.write_context_character(second.context_id, who, None, None).unwrap();

    assert_eq!(content(w.slots(&first)), before, "the first context's slots are a copy");
    let old = w.db.context_slot(first.context_id, "model").unwrap().unwrap();
    assert_eq!((old.model.as_str(), old.backend_id, old.max_tokens), ("ds-flash", w.deepseek, Some(4096)));
    let new = w.db.context_slot(second.context_id, "model").unwrap().unwrap();
    assert_eq!((new.model.as_str(), new.backend_id, new.max_tokens), ("claude-x", w.anthropic, Some(9000)));
}

// ── a character's one model ─────────────────────────────────────────

impl World {
    /// Give `who` the model `model` on `backend`, with `max_tokens` as given.
    fn give_model(&self, who: PrincipalId, backend: BackendId, model: &str, max_tokens: Option<i64>) -> CharacterModelRow {
        let row = CharacterModelRow {
            principal_id: who,
            backend_id: backend,
            model: model.into(),
            max_tokens,
            temperature: None,
            top_p: None,
            effort: None,
            thinking_budget: None,
            thinking_style: None,
            decide: None, preview_kib: None, verbosity: None, reasoning_summary: None, context_cap: None, replay_phase: None,
        };
        self.db.set_character_model(&row).unwrap();
        row
    }

    fn roles(&self, ctx: &ContextRow) -> Vec<String> {
        self.slots(ctx).into_iter().map(|s| s.role).collect()
    }
}

/// A context's window is the smaller of its character's cap and the model's
/// window, and the cap alone when the window is unknown. `distill` is a
/// one-shot and keeps the model's window.
///
/// Falsified by a cap that is ignored, or one that raises the window.
#[test]
fn a_character_cap_lowers_its_contexts_window() {
    for (window, cap, want) in [
        (Some(500_000), Some(272_000), Some(272_000)),
        (Some(272_000), Some(500_000), Some(272_000)),
        (Some(500_000), None, Some(500_000)),
        (None, Some(272_000), Some(272_000)),
    ] {
        let w = world();
        w.house();
        let tunables = ModelTunablesRow { max_tokens: Some(4096), ..Default::default() };
        w.model_row(w.deepseek, "ds-flash", tunables, window);
        let who = w.character("capped");
        let mut row = w.give_model(who, w.deepseek, "ds-flash", None);
        row.context_cap = cap;
        w.db.set_character_model(&row).unwrap();
        assert_eq!(w.db.get_character_model(who).unwrap().unwrap().context_cap, cap);
        let ctx = w.ctx("conv", None);
        w.db.write_context_character(ctx.context_id, who, None, None).unwrap();
        let bound = |role| w.db.context_slot(ctx.context_id, role).unwrap().unwrap().context_window;
        assert_eq!(bound("model"), want, "window {window:?}, cap {cap:?}");
        assert_eq!(bound("distill"), window);
    }
}

/// A character's model fills its context's `model` and `distill`, with
/// unset parameters taken from the model's row.
///
/// Falsified by a copy that skips the model or does not fill the parameters
/// from `backend_models`.
#[test]
fn a_character_model_fills_model_and_distill() {
    let w = world();
    w.house();
    let who = w.character("one-model");
    let mut row = w.give_model(who, w.deepseek, "ds-flash", None);
    row.temperature = Some(0.3);
    w.db.set_character_model(&row).unwrap();
    let conv = w.ctx("conv", None);

    w.db.write_context_character(conv.context_id, who, None, None).unwrap();

    assert_eq!(w.roles(&conv), ["distill", "model"]);
    for role in ["model", "distill"] {
        let slot = w.db.context_slot(conv.context_id, role).unwrap().unwrap();
        assert_eq!((slot.model.as_str(), slot.backend_id), ("ds-flash", w.deepseek), "{role}");
        assert_eq!(slot.max_tokens, Some(4096), "{role}: the model row supplies max_tokens");
        assert_eq!(slot.top_p, Some(0.9), "{role}: the model row supplies top_p");
        assert_eq!(slot.temperature, Some(0.3), "{role}: the character's own value wins");
        assert_eq!(slot.context_window, Some(64_000), "{role}");
    }
}

/// A character model's decision program reaches its context's `model` slot,
/// and from there the request options of the turn. The `distill` copy runs
/// one-shot prompts and has none.
///
/// Falsified by a copy that drops the program, or one that gives it to `distill`.
#[test]
fn a_character_models_decision_program_reaches_the_model_slot_and_the_turn() {
    let w = world();
    w.house();
    let who = w.character("decider");
    let mut row = w.give_model(who, w.nagaya, "gemma", Some(1024));
    row.decide = Some("/config/rc/musician/programs/bass-bars.json".into());
    w.db.set_character_model(&row).unwrap();
    let conv = w.ctx("conv", None);

    w.db.write_context_character(conv.context_id, who, None, None).unwrap();

    let model = w.db.context_slot(conv.context_id, "model").unwrap().unwrap();
    assert_eq!(model.decide.as_deref(), Some("/config/rc/musician/programs/bass-bars.json"));
    let distill = w.db.context_slot(conv.context_id, "distill").unwrap().unwrap();
    assert_eq!(distill.decide, None, "a one-shot takes no decision program");
    let crate::model_resolution::ContextModelLookup::Model(bound) =
        crate::model_resolution::context_model(&w.db, conv.context_id).unwrap()
    else {
        panic!("the context has a model");
    };
    let opts = crate::llm::apply_tunables(crate::llm::BuildOpts::with_output_limit(&bound.model, bound.max_tokens), &bound.tunables);
    assert_eq!(opts.decide.as_deref(), Some("/config/rc/musician/programs/bass-bars.json"));
}

/// A decision program is an absolute VFS path.
#[test]
fn a_character_model_refuses_a_relative_decision_program() {
    let w = world();
    w.house();
    let who = w.character("relative");
    let mut row = w.give_model(who, w.nagaya, "gemma", Some(1024));
    row.decide = Some("programs/bass-bars.json".into());
    let error = w.db.set_character_model(&row).unwrap_err().to_string();
    assert!(error.contains("absolute VFS path") && error.contains("programs/bass-bars.json"), "{error}");
}

/// A `distill` slot wins over the model for distillation; the model still
/// fills `model`.
#[test]
fn a_distill_slot_wins_over_the_model_for_distill() {
    let w = world();
    w.house();
    w.model_row(w.anthropic, "claude-x", ModelTunablesRow { max_tokens: Some(9000), ..Default::default() }, None);
    let who = w.character("overrides");
    w.give_model(who, w.deepseek, "ds-flash", None);
    w.db.set_character_slot(&CharacterSlotRow {
        principal_id: who,
        role: "distill".into(),
        backend_id: w.anthropic,
        model: "claude-x".into(),
        max_tokens: None,
        temperature: None,
        top_p: None,
        effort: None,
        thinking_budget: None,
        thinking_style: None,
    })
    .unwrap();
    let conv = w.ctx("conv", None);

    w.db.write_context_character(conv.context_id, who, None, None).unwrap();

    let distill = w.db.context_slot(conv.context_id, "distill").unwrap().unwrap();
    assert_eq!(distill.model, "claude-x", "the slot decides its role");
    let model = w.db.context_slot(conv.context_id, "model").unwrap().unwrap();
    assert_eq!(model.model, "ds-flash", "the model fills `model`");
}

/// The model never fills `gate`; it fills `model` and `distill` for every
/// context, an MCP session's included, and a model on a council server
/// does the same, since a council server serves chat turns too. A character
/// with no model gives a context no `model` slot.
///
/// Falsified by keeping the `mcp` carve-out, or by leaving a council model
/// out of `distill`.
#[test]
fn the_model_fills_model_for_every_type_and_never_gate() {
    let w = world();
    w.house();
    let who = w.character("not-everywhere");
    w.give_model(who, w.deepseek, "ds-flash", None);

    let conv = w.ctx("conv", None);
    w.db.write_context_character(conv.context_id, who, None, None).unwrap();
    assert_eq!(w.roles(&conv), ["distill", "model"]);

    let mcp = w.ctx("session", None);
    w.db.write_context_character(mcp.context_id, who, None, None).unwrap();
    assert_eq!(w.roles(&mcp), ["distill", "model"], "an mcp context is like any other");

    let judge = w.character("judge");
    w.give_model(judge, w.nagaya, "gemma", None);
    let shadow = w.ctx("shadow", None);
    w.db.write_context_character(shadow.context_id, judge, None, None).unwrap();
    assert_eq!(w.roles(&shadow), ["distill", "model"], "a council model distills like any model");
    assert_eq!(w.db.context_slot(shadow.context_id, "model").unwrap().unwrap().max_tokens, None);

    let bare = w.character("bare");
    let none = w.ctx("none", None);
    w.db.write_context_character(none.context_id, bare, None, None).unwrap();
    assert!(w.roles(&none).is_empty(), "no model, no model slot");
}

/// A character slot of a role other than `distill` and `gate` cannot be
/// written, and one already in the database refuses the context write,
/// naming the fix, rather than being skipped.
#[test]
fn a_character_slot_of_another_role_refuses() {
    let w = world();
    let who = w.character("old-shape");
    let error = w.db.set_character_slot(&CharacterSlotRow {
        principal_id: who, role: "coder".into(), backend_id: w.deepseek, model: "ds-flash".into(),
        max_tokens: Some(10), temperature: None, top_p: None, effort: None, thinking_budget: None, thinking_style: None,
    }).unwrap_err().to_string();
    assert!(error.contains("kj character model set 'old-shape' '<backend>/<model>'"), "{error}");
    // A retired `gate` slot refuses and points to guardian binding.
    let gate_err = w.db.set_character_slot(&CharacterSlotRow {
        principal_id: who, role: "gate".into(), backend_id: w.deepseek, model: "ds-flash".into(),
        max_tokens: Some(10), temperature: None, top_p: None, effort: None, thinking_budget: None, thinking_style: None,
    }).unwrap_err().to_string();
    assert!(gate_err.contains("no `gate` slot") && gate_err.contains("--guardian"), "{gate_err}");

    w.exec(
        "INSERT INTO character_slots (principal_id, role, backend_id, model, max_tokens) VALUES (?1, 'coder', ?2, 'ds-flash', 10)",
        params![blob_param(who.as_bytes()), blob_param(w.deepseek.as_bytes())],
    );
    let conv = w.ctx("conv", None);
    let error = w.db.write_context_character(conv.context_id, who, None, None).unwrap_err().to_string();
    assert!(error.contains("`coder` slot") && error.contains("kj character slot unset 'old-shape' 'coder'"), "{error}");
    assert!(w.roles(&conv).is_empty(), "a refused write leaves nothing");
}

/// A model refuses the same ways a slot does, naming the character's model.
#[test]
fn a_model_with_no_max_tokens_anywhere_refuses_at_write() {
    let w = world();
    let who = w.character("unsized");
    w.give_model(who, w.deepseek, "no-row-model", None);
    let conv = w.ctx("conv", None);

    let error = w.db.write_context_character(conv.context_id, who, None, None).unwrap_err().to_string();

    for needle in ["model of character unsized", "no-row-model", "max_tokens"] {
        assert!(error.contains(needle), "{needle} missing from: {error}");
    }
    assert_eq!(w.count("context_characters"), 0, "a refused write leaves nothing");
    assert_eq!(w.count("context_slots"), 0);
}

#[test]
fn a_budget_model_is_checked_like_a_budget_slot() {
    let w = world();
    let who = w.character("thinker");
    let mut row = w.give_model(who, w.deepseek, "think-model", Some(4096));
    row.thinking_style = Some("budget".into());
    w.db.set_character_model(&row).unwrap();
    let conv = w.ctx("conv", None);
    let error = w.db.write_context_character(conv.context_id, who, None, None).unwrap_err().to_string();
    assert!(error.contains("model of character thinker") && error.contains("thinking_budget"), "{error}");

    row.thinking_budget = Some(4096);
    w.db.set_character_model(&row).unwrap();
    let error = w.db.write_context_character(conv.context_id, who, None, None).unwrap_err().to_string();
    assert!(error.contains("model of character thinker") && error.contains("max_tokens"), "{error}");
}

/// A root runs no model: the write is refused at the table's door.
#[test]
fn a_root_character_refuses_a_model() {
    let w = world();
    let who = w.character("rooty");
    w.exec("UPDATE characters SET root = 1 WHERE principal_id = ?1", params![blob_param(who.as_bytes())]);
    let error = w
        .db
        .set_character_model(&CharacterModelRow {
            principal_id: who,
            backend_id: w.deepseek,
            model: "ds-flash".into(),
            max_tokens: Some(1),
            temperature: None,
            top_p: None,
            effort: None,
            thinking_budget: None,
            thinking_style: None,
            decide: None, preview_kib: None, verbosity: None, reasoning_summary: None, context_cap: None, replay_phase: None,
        })
        .unwrap_err()
        .to_string();
    assert!(error.contains("root") && error.contains("no model"), "{error}");
    assert!(w.db.get_character_model(who).unwrap().is_none());
}

#[test]
fn a_character_model_is_set_replaced_read_and_unset() {
    let w = world();
    let who = w.character("m");
    assert!(w.db.get_character_model(who).unwrap().is_none());
    w.give_model(who, w.deepseek, "ds-flash", Some(10));
    let second = w.give_model(who, w.anthropic, "claude-x", Some(20));
    assert_eq!(w.db.get_character_model(who).unwrap(), Some(second), "a second set replaces the first");
    assert_eq!(w.count("character_models"), 1);
    assert!(w.db.delete_character_model(who).unwrap());
    assert!(!w.db.delete_character_model(who).unwrap());
}

/// A model edit after create moves no context; the next write copies it.
#[test]
fn a_model_edit_after_create_moves_no_context() {
    let w = world();
    w.house();
    let who = w.character("m");
    w.give_model(who, w.deepseek, "ds-flash", None);
    let first = w.ctx("first", None);
    w.db.write_context_character(first.context_id, who, None, None).unwrap();
    let before = content(w.slots(&first));

    w.model_row(w.anthropic, "claude-x", ModelTunablesRow { max_tokens: Some(9000), ..Default::default() }, None);
    w.give_model(who, w.anthropic, "claude-x", None);
    let second = w.ctx("second", None);
    w.db.write_context_character(second.context_id, who, None, None).unwrap();

    assert_eq!(content(w.slots(&first)), before);
    assert_eq!(w.db.context_slot(second.context_id, "model").unwrap().unwrap().model, "claude-x");
}

/// A slot row with the given thinking knobs and a `max_tokens` of 4096.
fn thinking_slot(w: &World, cast: CastId, role: &str, style: Option<&str>, budget: Option<i64>) {
    let mut row = w.slot(cast, role, w.deepseek, "think-model", Some(4096));
    row.thinking_style = style.map(str::to_string);
    row.thinking_budget = budget;
    w.set_cast_slot(&row);
}

fn write_error(w: &World, cast: CastId) -> String {
    let name = format!("thinker-{}", cast.short());
    let who = w.character(&name);
    w.default_cast(who, cast);
    let conv = w.ctx(&name, None);
    w.db.write_context_character(conv.context_id, who, None, None).unwrap_err().to_string()
}

#[test]
fn an_unknown_thinking_style_is_refused_on_character_slot_and_model_row_writes() {
    let w = world();
    let who = w.character("typo");
    let mut row = CharacterSlotRow {
        principal_id: who,
        role: "distill".into(),
        backend_id: w.deepseek,
        model: "ds-flash".into(),
        max_tokens: Some(4096),
        temperature: None,
        top_p: None,
        effort: None,
        thinking_budget: None,
        thinking_style: Some("budgett".into()),
    };
    let error = w.db.set_character_slot(&row).unwrap_err().to_string();
    assert!(error.contains("thinking_style") && error.contains("budgett"), "{error}");

    let error = w
        .db
        .set_backend_model(&BackendModelRow {
            backend_id: w.deepseek,
            model_id: "typo-model".into(),
            context_window: None,
            extra: None,
            tunables: ModelTunablesRow { thinking_style: Some("on".into()), ..Default::default() },
            embedding_profile: None,
        })
        .unwrap_err()
        .to_string();
    assert!(error.contains("thinking_style") && error.contains("on"), "{error}");

    for style in ["off", "auto", "adaptive", "budget"] {
        row.thinking_style = Some(style.into());
        w.db.set_character_slot(&row).unwrap_or_else(|e| panic!("{style} must be accepted: {e}"));
    }
}

#[test]
fn a_budget_slot_with_no_thinking_budget_refuses_at_write_naming_role_and_model() {
    let w = world();
    let cast = w.cast("nobudget");
    thinking_slot(&w, cast, "distill", Some("budget"), None);

    let error = write_error(&w, cast);

    for needle in ["thinker-", "distill", "think-model", "thinking_budget"] {
        assert!(error.contains(needle), "{needle} missing from: {error}");
    }
    assert_eq!(w.count("context_characters"), 0, "a refused write leaves nothing");
    assert_eq!(w.count("context_slots"), 0);
}

#[test]
fn a_budget_slot_takes_its_thinking_budget_from_the_model_row() {
    let w = world();
    w.model_row(
        w.deepseek,
        "think-model",
        ModelTunablesRow { thinking_budget: Some(1024), ..Default::default() },
        None,
    );
    let cast = w.cast("rowbudget");
    thinking_slot(&w, cast, "distill", Some("budget"), None);
    let who = w.character("thinker");
    w.default_cast(who, cast);
    let conv = w.ctx("conv", None);

    w.db.write_context_character(conv.context_id, who, None, None).unwrap();
}

#[test]
fn a_thinking_budget_not_below_max_tokens_refuses_at_write() {
    let w = world();
    for (label, budget) in [("equal", 4096), ("over", 5000)] {
        let cast = w.cast(label);
        thinking_slot(&w, cast, "distill", Some("budget"), Some(budget));
        let error = write_error(&w, cast);
        for needle in ["thinker-", "distill", "think-model", "thinking_budget", "max_tokens"] {
            assert!(error.contains(needle), "{needle} missing from: {error}");
        }
    }
    let cast = w.cast("below");
    thinking_slot(&w, cast, "distill", Some("budget"), Some(4095));
    let who = w.character("fine");
    w.default_cast(who, cast);
    let conv = w.ctx("conv2", None);
    w.db.write_context_character(conv.context_id, who, None, None).unwrap();
}

#[test]
fn a_council_server_slot_is_exempt_from_the_thinking_checks() {
    let w = world();
    let cast = w.cast("council");
    let mut gate = w.slot(cast, "gate", w.nagaya, "gemma", None);
    gate.thinking_style = Some("budget".into());
    w.set_cast_slot(&gate);
    let who = w.character("thinker");
    w.default_cast(who, cast);
    let conv = w.ctx("conv", None);

    w.db.write_context_character(conv.context_id, who, None, None).unwrap();
}

#[test]
fn a_slot_with_no_max_tokens_anywhere_refuses_naming_role_and_model() {
    let w = world();
    let bare = w.cast("bare");
    w.slot(bare, "coder", w.deepseek, "no-row-model", None);
    let who = w.character("coder");
    w.default_cast(who, bare);
    let conv = w.ctx("conv", None);

    let error = w.db.write_context_character(conv.context_id, who, None, None).unwrap_err().to_string();

    for needle in ["coder", "no-row-model", "max_tokens"] {
        assert!(error.contains(needle), "{needle} missing from: {error}");
    }
    assert_eq!(w.count("context_characters"), 0, "a refused write leaves nothing");
    assert_eq!(w.count("context_slots"), 0);
    assert_eq!(w.cc(&conv), None);

    let house = w.house();
    w.default_cast(who, house);
    w.db.write_context_character(conv.context_id, who, None, None).unwrap();
    let next = w.ctx("next", None);
    w.slot(house, "coder", w.deepseek, "no-row-model", None);
    w.default_cast(who, house);
    let error = w.db.write_context_character(next.context_id, who, None, None).unwrap_err().to_string();
    assert!(error.contains("coder") && error.contains("no-row-model"), "{error}");
    assert_eq!(w.count("context_characters"), 1, "a refused write leaves nothing");
    assert_eq!(w.cc(&next), None);
}

#[test]
fn a_context_may_have_no_slot_for_a_role() {
    let w = world();
    let house = w.house();
    let who = w.character("coder");
    w.default_cast(who, house);
    let with_cast = w.ctx("with-cast", None);
    w.db.write_context_character(with_cast.context_id, who, None, None).unwrap();
    assert!(w.db.context_slot(with_cast.context_id, "musician").unwrap().is_none());

    let castless = w.character("castless");
    let bare = w.ctx("castless", None);
    w.db.write_context_character(bare.context_id, castless, None, None).unwrap();
    assert!(w.db.context_slot(bare.context_id, "model").unwrap().is_none());
    assert!(w.slots(&bare).is_empty());
}

/// The triggers: a context's slots are never changed or deleted, its
/// principal and persona never change, and `senpai_ctx` stays movable.
#[test]
fn slots_principal_and_persona_are_never_changed_but_the_supervisor_moves() {
    let w = world();
    let house = w.house();
    let who = w.character("coder");
    w.default_cast(who, house);
    let seat = w.ctx("seat", None);
    let other = w.ctx("other", None);
    let conv = w.ctx("conv", None);
    w.db.write_context_character(seat.context_id, who, None, None).unwrap();
    w.db.write_context_character(other.context_id, who, None, None).unwrap();
    w.db.write_context_character(conv.context_id, who, Some(seat.context_id), Some("persona")).unwrap();

    for (sql, what) in [
        ("UPDATE context_slots SET max_tokens = 1", "slot update"),
        ("DELETE FROM context_slots", "slot delete"),
        ("UPDATE contexts SET performer = x'00000000000000000000000000000001'", "performer update"),
        ("UPDATE contexts SET performer = NULL", "performer clear"),
        ("UPDATE contexts SET persona = 'x'", "persona update"),
        ("UPDATE contexts SET persona = NULL", "persona clear"),
    ] {
        let error = w.db.conn.execute(sql, []).unwrap_err().to_string();
        assert!(error.contains("never changed"), "{what}: {error}");
    }
    assert_eq!(w.cc(&conv).unwrap().principal_id, who);
    assert_eq!(w.cc(&conv).unwrap().persona.as_deref(), Some("persona"));
    assert_eq!(w.slots(&conv).len(), 3);

    w.db.set_context_supervisor(conv.context_id, Some(other.context_id)).unwrap();
    assert_eq!(w.cc(&conv).unwrap().supervisor_ctx, Some(other.context_id), "senpai_ctx is the one column that moves");
    w.exec("UPDATE contexts SET label = 'renamed' WHERE context_id = ?1", params![blob_param(conv.context_id.as_bytes())]);
}

/// Every reader of a context's performer gets the principal of its context
/// character; a root's console is the pointer on its sheet.
#[test]
fn the_performer_and_the_root_console_are_read_from_the_context_character() {
    let w = world();
    let who = w.character("coder");
    let conv = w.ctx("conv", None);
    assert_eq!(w.db.get_context(conv.context_id).unwrap().unwrap().performer, None, "a context with none performs nothing");
    w.db.write_context_character(conv.context_id, who, None, None).unwrap();
    for read in [
        w.db.get_context(conv.context_id).unwrap().unwrap(),
        w.db.find_context_by_label("conv").unwrap().unwrap(),
        w.db.list_active_contexts().unwrap().into_iter().find(|r| r.context_id == conv.context_id).unwrap(),
        w.db.list_all_contexts().unwrap().into_iter().find(|r| r.context_id == conv.context_id).unwrap(),
        w.db.fork_lineage(conv.context_id).unwrap().remove(0).0,
    ] {
        assert_eq!(read.performer, Some(who), "the context character's principal");
    }
    assert_eq!(w.db.contexts_played_by(who).unwrap().len(), 1);

    let amy = w.character("amy");
    w.db.update_character_root(amy, true).unwrap();
    let console = w.ctx("amy-console", None);
    assert_eq!(w.db.root_console(amy).unwrap(), None);
    w.db.write_context_character(console.context_id, amy, None, None).unwrap();
    w.db.set_character_root_ctx(amy, Some(console.context_id)).unwrap();
    for sheet in [
        w.db.get_character(amy).unwrap().unwrap(),
        w.db.get_character_by_name("amy").unwrap().unwrap(),
        w.db.list_characters(false).unwrap().into_iter().find(|c| c.principal_id == amy).unwrap(),
    ] {
        assert_eq!(sheet.root_ctx, Some(console.context_id));
    }
    assert_eq!(w.db.root_console(amy).unwrap(), Some(console.context_id));
    assert_eq!(w.db.root_console(who).unwrap(), None, "only a root character has a console");
}

/// A context row carries its performer, supervisor and persona: they are
/// columns of the row, written with it and read back.
#[test]
fn a_context_row_stores_its_performer_supervisor_and_persona() {
    let w = world();
    let who = w.character("coder");
    let supervisor = w.ctx("senpai", None);
    let mut row = make_context_row(Some("stores-columns"));
    row.performer = Some(who);
    row.supervisor_ctx = Some(supervisor.context_id);
    row.persona = Some("persona".to_string());
    w.db.insert_document(&DocumentRow {
        document_id: row.context_id,
        workspace_id: w.ws,
        doc_kind: DocKind::Conversation,
        language: None,
        path: None,
        created_at: row.created_at,
        created_by: row.created_by,
    }).unwrap();
    w.db.insert_context(&row).unwrap();
    let read = w.db.get_context(row.context_id).unwrap().unwrap();
    assert_eq!((read.performer, read.supervisor_ctx, read.persona.as_deref()), (Some(who), Some(supervisor.context_id), Some("persona")));
    let character = w.db.context_character(row.context_id).unwrap().unwrap();
    assert_eq!((character.principal_id, character.supervisor_ctx), (who, Some(supervisor.context_id)));
}

#[test]
fn a_context_gets_one_context_character_once() {
    let w = world();
    let house = w.house();
    let who = w.character("coder");
    w.default_cast(who, house);
    let conv = w.ctx("conv", None);
    w.db.write_context_character(conv.context_id, who, None, None).unwrap();

    let again = w.db.write_context_character(conv.context_id, who, None, None);
    assert!(again.is_err(), "a context already has its context character");
    assert!(w.db.copy_context_character(conv.context_id, conv.context_id).is_err(), "a copy onto itself is a second write");
    assert_eq!(w.count("context_characters"), 1);
    assert_eq!(w.count("context_slots"), 3, "a refused write copies no slots");
    let missing = w.db.write_context_character(ContextId::new(), who, None, None);
    assert!(matches!(missing, Err(KernelDbError::NotFound(_))), "{missing:?}");
}

/// A fork copies its source's context character: the same principal and
/// persona, every slot verbatim even after the cast changed, and the source
/// as supervisor. Written through the transaction a fork uses.
#[test]
fn a_fork_copies_the_slots_verbatim_and_takes_the_forker_as_supervisor() {
    let mut w = world();
    let house = w.house();
    let lead = w.character("lead");
    let who = w.character("coder");
    w.default_cast(who, house);
    let top = w.ctx("top", None);
    let source = w.ctx("source", None);
    w.db.write_context_character(top.context_id, lead, None, None).unwrap();
    w.db.write_context_character(source.context_id, who, Some(top.context_id), Some("persona")).unwrap();
    // The cast changes after the source was made.
    w.model_row(w.anthropic, "claude-x", ModelTunablesRow { max_tokens: Some(9000), ..Default::default() }, None);
    w.slot(house, "coder", w.anthropic, "claude-x", None);

    let mut child = make_context_row(Some("child"));
    child.forked_from = Some(source.context_id);
    w.db.insert_forked_context(&child, w.ws, source.context_id, None).unwrap();

    let copy = w.db.context_character(child.context_id).unwrap().expect("the fork has a context character");
    assert_eq!((copy.principal_id, copy.persona.as_deref()), (who, Some("persona")));
    assert_eq!(copy.supervisor_ctx, Some(source.context_id), "the forker, not the forker's senpai");
    assert_eq!(content(w.db.list_context_slots(child.context_id).unwrap()), content(w.slots(&source)), "slots are copied verbatim");
    assert_eq!(w.db.context_slot(child.context_id, "model").unwrap().unwrap().model, "ds-flash", "not the edited cast");
    assert_eq!(w.db.get_context(child.context_id).unwrap().unwrap().performer, Some(who));

    let bare = w.ctx("bare", None);
    let mut bare_child = make_context_row(Some("bare-child"));
    bare_child.forked_from = Some(bare.context_id);
    w.db.insert_forked_context(&bare_child, w.ws, bare.context_id, None).unwrap();
    assert_eq!(w.db.context_character(bare_child.context_id).unwrap(), None, "no performer is invented");
}

/// A rotation's successor is the same character with slots copied fresh from
/// the character and the predecessor's supervisor, through the placement `kj context
/// rotate` writes.
#[test]
fn a_rotation_copies_fresh_slots_and_keeps_the_predecessors_supervisor() {
    let w = world();
    let house = w.house();
    let lead = w.character("lead");
    let who = w.character("coder");
    w.default_cast(who, house);
    let seat = w.ctx("seat", None);
    let lane = w.ctx("lane", None);
    w.db.write_context_character(seat.context_id, lead, None, None).unwrap();
    w.db.write_context_character(lane.context_id, who, Some(seat.context_id), None).unwrap();
    w.model_row(w.anthropic, "claude-x", ModelTunablesRow { max_tokens: Some(9000), ..Default::default() }, None);
    w.slot(house, "coder", w.anthropic, "claude-x", None);
    w.default_cast(who, house);

    let successor = make_context_row(Some("successor"));
    insert_new_context_rows(&w.db, &successor, CharacterPlacement::Rotate { predecessor: lane.context_id }).unwrap();

    let copy = w.db.context_character(successor.context_id).unwrap().unwrap();
    assert_eq!((copy.principal_id, copy.supervisor_ctx), (who, Some(seat.context_id)), "the same character, the predecessor's senpai");
    let slot = w.db.context_slot(successor.context_id, "model").unwrap().unwrap();
    assert_eq!((slot.model.as_str(), slot.backend_id), ("claude-x", w.anthropic), "slots are read fresh from the character");
    let old = w.db.context_slot(lane.context_id, "model").unwrap().unwrap();
    assert_eq!(old.model, "ds-flash", "the predecessor keeps its own");
}

/// Rotating a root character's console moves `characters.root_ctx` in the
/// commit, as it moves `handoff_ctx`, and not before; another character's
/// pointer stays.
#[test]
fn root_ctx_moves_at_commit_rotation() {
    let w = world();
    let [amy, bob] = [w.character("amy"), w.character("bob")];
    for root in [amy, bob] {
        w.db.update_character_root(root, true).unwrap();
    }
    let old = w.ctx("amy-console", None);
    let bob_console = w.ctx("bob-console", None);
    for (who, console) in [(amy, &old), (bob, &bob_console)] {
        w.db.write_context_character(console.context_id, who, None, None).unwrap();
        w.db.set_character_root_ctx(who, Some(console.context_id)).unwrap();
    }
    let successor = make_context_row(Some("amy-next"));
    insert_new_context_rows(&w.db, &successor, CharacterPlacement::Rotate { predecessor: old.context_id }).unwrap();
    assert_eq!(w.db.root_console(amy).unwrap(), Some(old.context_id), "the pointer waits for the commit");

    w.db.commit_rotation(old.context_id, successor.context_id).unwrap();

    assert_eq!(w.db.root_console(amy).unwrap(), Some(successor.context_id), "the commit moves the console");
    assert_eq!(w.db.root_console(bob).unwrap(), Some(bob_console.context_id), "another root's console stays");
    assert!(w.db.get_context(old.context_id).unwrap().unwrap().is_archived());
    assert_eq!(w.db.supervisor_of(old.context_id).unwrap(), Some(successor.context_id), "the archived console answers to its successor, so promote and move can repair it");
    assert_eq!(w.db.supervisor_of(bob_console.context_id).unwrap(), None, "another root's console stays a top");
    assert_eq!(w.db.supervisor_of(successor.context_id).unwrap(), None, "the successor is the top");
}

/// A live context a root character performs, with no supervisor, that no
/// character's `root_ctx` names is a rotation's successor that never
/// committed. Boot archives it and leaves the console, a person's context
/// with a supervisor, a context with no performer, a top a model character
/// performs, and archived rows alone. Falsified by selecting by label.
#[test]
fn an_uncommitted_root_successor_is_archived_and_nothing_else() {
    let w = world();
    let amy = w.character("amy");
    let coder = w.character("coder");
    w.db.update_character_root(amy, true).unwrap();
    let console = w.ctx("amy-console", None);
    w.db.write_context_character(console.context_id, amy, None, None).unwrap();
    w.db.set_character_root_ctx(amy, Some(console.context_id)).unwrap();
    let stray = w.ctx("stray-successor", None);
    w.db.write_context_character(stray.context_id, amy, None, None).unwrap();
    let placed = w.ctx("placed-root", None);
    w.db.write_context_character(placed.context_id, amy, Some(console.context_id), None).unwrap();
    let archived_stray = w.ctx("old-stray", None);
    w.db.write_context_character(archived_stray.context_id, amy, None, None).unwrap();
    w.archive(&archived_stray);
    let unperformed = w.ctx("scratch", None);
    let model_top = w.ctx("model-top", None);
    w.db.write_context_character(model_top.context_id, coder, None, None).unwrap();

    let swept = w.db.archive_uncommitted_root_successors().unwrap();

    assert_eq!(swept.archived, vec![stray.context_id]);
    assert!(swept.failed.is_empty(), "{:?}", swept.failed);
    let live = |ctx: &ContextRow| w.db.get_context(ctx.context_id).unwrap().unwrap().archived_at.is_none();
    assert!(!live(&stray));
    assert!(live(&console) && live(&placed) && live(&unperformed) && live(&model_top), "only the stray goes");
    assert_eq!(w.db.root_console(amy).unwrap(), Some(console.context_id));
    assert_eq!(w.db.archive_uncommitted_root_successors().unwrap(), StraySweep::default(), "a second pass finds none");
}

#[test]
fn the_actor_and_the_live_contexts_of_a_character_are_read_from_the_edge() {
    let w = world();
    let [lead, coder] = [w.character("lead"), w.character("coder")];
    let seat = w.ctx("seat", None);
    let a = w.ctx("a", None);
    let b = w.ctx("b", None);
    let gone = w.ctx("gone", None);
    w.db.write_context_character(seat.context_id, lead, None, None).unwrap();
    for ctx in [&a, &b, &gone] {
        w.db.write_context_character(ctx.context_id, coder, Some(seat.context_id), None).unwrap();
    }
    w.db.archive_context(gone.context_id).unwrap();

    assert_eq!(w.db.actors_of(seat.context_id).unwrap(), vec![a.context_id, b.context_id], "live kohai, oldest first");
    assert_eq!(w.db.character_live_contexts(coder).unwrap(), vec![a.context_id, b.context_id]);
    assert_eq!(w.db.character_live_contexts(lead).unwrap(), vec![seat.context_id]);
    assert!(w.db.actors_of(a.context_id).unwrap().is_empty());
}

// ── a performer has a sheet ─────────────────────────────────────────

/// A performer with no character sheet is refused on every path that sets
/// `contexts.performer`, and the context stays unperformed.
#[test]
fn write_context_character_refuses_a_performer_with_no_sheet() {
    let w = world();
    let sheetless = PrincipalId::new();
    let conv = w.ctx("conv", None);

    let error = w.db.write_context_character(conv.context_id, sheetless, None, None).unwrap_err().to_string();

    assert!(error.contains("no character sheet"), "{error}");
    assert!(w.db.context_character(conv.context_id).unwrap().is_none());
}

#[test]
fn copy_context_character_refuses_a_source_performer_with_no_sheet() {
    let w = world();
    let sheetless = PrincipalId::new();
    let source = w.ctx("source", None);
    // Write the performer past the checks, as a database from before them held it.
    w.exec("UPDATE contexts SET performer = ?2 WHERE context_id = ?1", params![blob_param(source.context_id.as_bytes()), blob_param(sheetless.as_bytes())]);
    let child = w.ctx("child", None);

    let error = w.db.copy_context_character(source.context_id, child.context_id).unwrap_err().to_string();

    assert!(error.contains("no character sheet"), "{error}");
    assert!(w.db.context_character(child.context_id).unwrap().is_none());
}

#[test]
fn insert_new_context_rows_refuses_a_performer_with_no_sheet() {
    let w = world();
    let top = w.ctx("top", None);
    let sheetless = PrincipalId::new();
    let row = make_context_row(Some("new"));

    let start = insert_new_context_rows(
        &w.db, &row, CharacterPlacement::Start { performer: sheetless, supervisor: Some(top.context_id) },
    ).unwrap_err().to_string();
    assert!(start.contains("character"), "{start}");
    assert!(w.db.get_context(row.context_id).unwrap().is_none(), "nothing was written");
}

/// A context with no supervisor must be performed by a LIVE root character: a
/// retired root has no console to make. The root flag alone still makes a
/// person for the wire facts. Falsified by checking the root flag alone.
#[test]
fn only_a_live_root_performs_a_context_with_no_supervisor() {
    let w = world();
    let amy = w.character("amy");
    w.db.update_character_root(amy, true).unwrap();
    let top = w.ctx("amy-top", None);
    assert!(w.db.check_supervisor_edge(top.context_id, Some(amy), None).is_ok(), "a live root may");

    w.db.retire_character(amy, 2).unwrap();
    let error = w.db.check_supervisor_edge(top.context_id, Some(amy), None).unwrap_err().to_string();
    assert!(error.contains("needs a supervisor") && error.contains("live root"), "{error}");
    assert!(w.db.is_person(amy).unwrap(), "a retired root is still a person for the facts");
    assert!(!w.db.is_live_person(amy).unwrap());
}

/// The boot sweep leaves a retired root's contexts alone, and one stray
/// that fails to archive is reported without stopping the rest.
/// Falsified by selecting strays of retired roots, or by returning the
/// first failure.
#[test]
fn the_stray_sweep_skips_retired_roots_and_reports_a_stray_it_cannot_archive() {
    let w = world();
    let [amy, old] = [w.character("amy"), w.character("old")];
    for root in [amy, old] {
        w.db.update_character_root(root, true).unwrap();
    }
    let console = w.ctx("amy-console", None);
    w.db.write_context_character(console.context_id, amy, None, None).unwrap();
    w.db.set_character_root_ctx(amy, Some(console.context_id)).unwrap();
    let [stuck, stray] = ["stuck", "stray"].map(|label| {
        let row = w.ctx(label, None);
        w.db.write_context_character(row.context_id, amy, None, None).unwrap();
        row
    });
    let old_top = w.ctx("old-top", None);
    w.db.write_context_character(old_top.context_id, old, None, None).unwrap();
    w.db.retire_character(old, 2).unwrap();
    w.exec(
        "CREATE TEMP TRIGGER stuck_stays_live BEFORE UPDATE OF archived_at ON contexts
         WHEN OLD.label = 'stuck' BEGIN SELECT RAISE(ABORT, 'injected archive fault'); END",
        [],
    );

    let swept = w.db.archive_uncommitted_root_successors().unwrap();

    assert_eq!(swept.archived, vec![stray.context_id]);
    assert_eq!(swept.failed.len(), 1, "{:?}", swept.failed);
    assert_eq!(swept.failed[0].0, stuck.context_id);
    assert!(swept.failed[0].1.contains("injected archive fault"), "{:?}", swept.failed);
    let live = |ctx: &ContextRow| w.db.get_context(ctx.context_id).unwrap().unwrap().archived_at.is_none();
    assert!(!live(&stray) && live(&stuck) && live(&console));
    assert!(live(&old_top), "a retired root's context is not a rotation's stray");
}

/// The facts are read for the contexts asked about, and only those.
/// Falsified by reading every context, archived ones included.
#[test]
fn context_facts_are_read_for_the_listed_contexts_only() {
    let w = world();
    let amy = w.character("amy");
    w.db.update_character_root(amy, true).unwrap();
    let console = w.ctx("amy-console", None);
    w.db.write_context_character(console.context_id, amy, None, None).unwrap();
    w.db.set_character_root_ctx(amy, Some(console.context_id)).unwrap();
    let other = w.ctx("other", None);
    let gone = w.ctx("gone", None);
    w.archive(&gone);

    let facts = w.db.context_facts_for(&[console.context_id, other.context_id]).unwrap();

    assert_eq!(facts.len(), 2, "{facts:?}");
    assert!(facts[&console.context_id].is_root_console && facts[&console.context_id].performed_by_person);
    assert_eq!(facts[&other.context_id], ContextFacts::default());
    assert!(!facts.contains_key(&gone.context_id));
    assert!(w.db.context_facts_for(&[]).unwrap().is_empty());
}

/// One context is the console of one sheet, and the MCP hub of one sheet.
/// A second sheet's pointer refuses, naming the sheet that holds it; a
/// database that already has two makes `console_owner` refuse, naming both,
/// instead of picking one. Falsified by `ORDER BY principal_id LIMIT 1`, or
/// by a setter that does not look at the other sheets.
#[test]
fn one_context_is_the_console_or_hub_of_one_sheet() {
    let w = world();
    let [amy, bob] = [w.character("amy"), w.character("bob")];
    let shared = w.ctx("shared", None);
    w.db.set_character_console_ctx(amy, Some(shared.context_id)).unwrap();
    w.db.set_character_console_ctx(amy, Some(shared.context_id)).unwrap();
    let error = w.db.set_character_console_ctx(bob, Some(shared.context_id)).unwrap_err().to_string();
    assert!(error.contains("amy") && error.contains("console"), "{error}");
    w.db.set_character_mcp_hub_ctx(amy, Some(shared.context_id)).unwrap();
    let error = w.db.set_character_mcp_hub_ctx(bob, Some(shared.context_id)).unwrap_err().to_string();
    assert!(error.contains("amy") && error.contains("MCP hub"), "{error}");
    assert_eq!(w.db.get_character(bob).unwrap().unwrap().console_ctx, None);
    assert_eq!(w.db.get_character(bob).unwrap().unwrap().mcp_hub_ctx, None);
    assert_eq!(w.db.console_owner(shared.context_id).unwrap(), Some(amy));

    w.exec(
        "UPDATE characters SET console_ctx = ?1 WHERE principal_id = ?2",
        params![blob_param(shared.context_id.as_bytes()), blob_param(bob.as_bytes())],
    );
    let error = w.db.console_owner(shared.context_id).unwrap_err().to_string();
    assert!(error.contains("amy") && error.contains("bob"), "{error}");
    assert!(w.db.is_console(shared.context_id).is_err());
}

/// A `decisions` backend answers gate decisions and runs no chat turn. A
/// `gate` slot may name it and needs no max_tokens; a `distill` slot may
/// not; and a context whose model would be on it refuses to be written,
/// naming the fix.
///
/// Falsified by a decisions model copied into a context's `model` slot, or
/// by a decisions gate slot that requires max_tokens.
#[test]
fn a_decisions_backend_serves_the_gate_and_never_a_chat_turn() {
    let w = world();
    let jev = w
        .db
        .upsert_backend(&BackendRow {
            backend_id: BackendId::new(),
            name: "jev".into(),
            kind: "decisions".into(),
            base_url: Some(crate::llm::decisions::OPENROUTER_DECISIONS_URL.into()),
            api_key_env: None,
            api_key_file: None,
            key_optional: false,
            request_timeout_secs: None,
            idle_timeout_secs: None,
            max_concurrent: None,
            created_at: now_millis(),
            created_by: PrincipalId::system(),
        })
        .unwrap()
        .backend_id;
    let slot = |who: PrincipalId, role: &str| CharacterSlotRow {
        principal_id: who, role: role.into(), backend_id: jev, model: "typesafe/jev-1.13".into(),
        max_tokens: None, temperature: None, top_p: None, effort: None, thinking_budget: None, thinking_style: None,
    };

    let judged = w.character("judged");
    w.db.set_character_model(&CharacterModelRow {
        principal_id: judged, backend_id: w.deepseek, model: "ds-flash".into(), max_tokens: Some(1024),
        temperature: None, top_p: None, effort: None, thinking_budget: None, thinking_style: None, decide: None, preview_kib: None, verbosity: None, reasoning_summary: None, context_cap: None, replay_phase: None,
    }).unwrap();
    let error = w.db.set_character_slot(&slot(judged, "distill")).unwrap_err().to_string();
    assert!(error.contains("jev") && error.contains("decisions") && error.contains("guardian"), "{error}");

    let chat = w.character("chat");
    w.db.set_character_model(&CharacterModelRow {
        principal_id: chat, backend_id: jev, model: "typesafe/jev-1.13".into(), max_tokens: None,
        temperature: None, top_p: None, effort: None, thinking_budget: None, thinking_style: None, decide: None, preview_kib: None, verbosity: None, reasoning_summary: None, context_cap: None, replay_phase: None,
    }).unwrap();
    // Binding the decisions character as a guardian resolves live without max_tokens.
    w.db.set_character_guardian(judged, Some(chat)).unwrap();
    let conv = w.ctx("conv", None);
    w.db.write_context_character(conv.context_id, judged, None, None).unwrap();
    match crate::model_resolution::resolve_guardian(&w.db, conv.context_id).unwrap() {
        crate::model_resolution::GuardianLookup::Resolved(g) => {
            assert_eq!((g.backend.as_str(), g.model.as_str(), g.max_tokens), ("jev", "typesafe/jev-1.13", None));
        }
        other => panic!("expected resolved decisions guardian, got {other:?}"),
    }

    let conv = w.ctx("conv2", None);
    let error = w.db.write_context_character(conv.context_id, chat, None, None).unwrap_err().to_string();
    for needle in ["typesafe/jev-1.13", "decisions", "runs no chat turn", "the model of character chat", "kj character model set"] {
        assert!(error.contains(needle), "missing {needle:?}: {error}");
    }
    assert!(w.roles(&conv).is_empty(), "the refused write left no slot");
}

// ── hosted tools ────────────────────────────────────────────────────

fn web_search() -> crate::llm::stream::HostedToolSpec {
    crate::llm::stream::HostedToolSpec {
        name: "web_search".into(),
        wire_type: "web_search_20250305".into(),
        max_uses: Some(3),
        allowed_domains: vec!["doc.rust-lang.org".into(), "rust-lang.org".into()],
        blocked_domains: Vec::new(),
    }
}

/// A character model's hosted tools reach its context's `model` slot and
/// from there the turn's request; the `distill` copy runs one-shot prompts
/// and gets none.
///
/// Falsified by a copy that drops a tool or its options, one that gives
/// hosted tools to `distill`, or a turn whose request lacks them.
#[test]
fn a_character_models_hosted_tools_reach_the_model_slot_and_the_turn() {
    let w = world();
    w.house();
    let who = w.character("searcher");
    w.give_model(who, w.anthropic, "claude-haiku-5-5", Some(1024));
    w.db.set_character_hosted_tool(who, &web_search()).unwrap();
    assert_eq!(w.db.character_hosted_tools(who).unwrap(), vec![web_search()]);
    let conv = w.ctx("conv", None);

    w.db.write_context_character(conv.context_id, who, None, None).unwrap();

    assert_eq!(w.db.context_slot_hosted_tools(conv.context_id, "model").unwrap(), vec![web_search()]);
    assert!(w.db.context_slot_hosted_tools(conv.context_id, "distill").unwrap().is_empty());
    let crate::model_resolution::ContextModelLookup::Model(bound) =
        crate::model_resolution::context_model(&w.db, conv.context_id).unwrap()
    else {
        panic!("the context has a model");
    };
    let opts = crate::llm::apply_tunables(crate::llm::BuildOpts::with_output_limit(&bound.model, bound.max_tokens), &bound.tunables);
    assert_eq!(opts.hosted, vec![web_search()]);
}

#[test]
fn responses_search_follows_the_copied_grant_not_the_model_name() {
    for kind in ["chatgpt", "openai-responses"] {
        let w = world();
        w.house();
        let backend = w.db.upsert_backend(&BackendRow {
            backend_id: BackendId::new(), name: kind.into(), kind: kind.into(),
            ..w.db.get_backend(w.anthropic).unwrap().unwrap()
        }).unwrap().backend_id;
        let searcher = w.character("searcher");
        let reader = w.character("reader");
        for who in [searcher, reader] {
            w.give_model(who, backend, "gpt-example", Some(1024));
        }
        let before = w.ctx("before", None);
        w.db.write_context_character(before.context_id, searcher, None, None).unwrap();
        let grant = crate::llm::stream::HostedToolSpec {
            name: "web_search".into(), wire_type: "web_search".into(), max_uses: None,
            allowed_domains: vec!["docs.example".into()], blocked_domains: Vec::new(),
        };
        w.db.set_character_hosted_tool(searcher, &grant).unwrap();
        let after = w.ctx("after", None);
        w.db.write_context_character(after.context_id, searcher, None, None).unwrap();
        let other = w.ctx("other", None);
        w.db.write_context_character(other.context_id, reader, None, None).unwrap();
        w.db.remove_character_hosted_tool(searcher, "web_search").unwrap();

        for (ctx, expected) in [(&before, &[][..]), (&after, std::slice::from_ref(&grant)), (&other, &[][..])] {
            let crate::model_resolution::ContextModelLookup::Model(bound) =
                crate::model_resolution::context_model(&w.db, ctx.context_id).unwrap()
            else {
                panic!("the context has a model");
            };
            let opts = crate::llm::apply_tunables(crate::llm::BuildOpts::with_output_limit(&bound.model, bound.max_tokens), &bound.tunables);
            assert_eq!(opts.hosted, expected, "{kind}: {:?}", ctx.label);
            assert!(w.db.context_slot_hosted_tools(ctx.context_id, "distill").unwrap().is_empty());
        }
    }
}

/// A hosted tool the character's backend does not run, or a wire type it
/// does not offer, is refused when it is set, naming the tool.
#[test]
fn a_hosted_tool_the_backend_does_not_run_is_refused() {
    let w = world();
    let who = w.character("ds-searcher");
    w.give_model(who, w.deepseek, "ds-flash", Some(1024));
    let err = w.db.set_character_hosted_tool(who, &web_search()).unwrap_err().to_string();
    assert!(err.contains("web_search") && err.contains("deepseek"), "{err}");

    let claude = w.character("old-type");
    w.give_model(claude, w.anthropic, "claude-haiku-5-5", Some(1024));
    let mut unknown = web_search();
    unknown.wire_type = "web_search_19990101".into();
    let err = w.db.set_character_hosted_tool(claude, &unknown).unwrap_err().to_string();
    assert!(err.contains("web_search_19990101"), "{err}");
    assert!(w.db.character_hosted_tools(claude).unwrap().is_empty(), "a refusal writes nothing");
}

/// Moving a character to a backend that cannot run its hosted tools is
/// refused; the model it had stays.
#[test]
fn a_model_change_to_a_backend_without_its_hosted_tools_is_refused() {
    let w = world();
    let who = w.character("mover");
    w.give_model(who, w.anthropic, "claude-haiku-5-5", Some(1024));
    w.db.set_character_hosted_tool(who, &web_search()).unwrap();
    let mut onto_deepseek = w.db.get_character_model(who).unwrap().unwrap();
    onto_deepseek.backend_id = w.deepseek;
    onto_deepseek.model = "ds-flash".into();
    let err = w.db.set_character_model(&onto_deepseek).unwrap_err().to_string();
    assert!(err.contains("web_search"), "{err}");
    assert_eq!(w.db.get_character_model(who).unwrap().unwrap().backend_id, w.anthropic);
}

/// A hosted tool row the write path never checked (the database edited
/// behind the kernel's back) is refused when a context copies the model.
#[test]
fn an_unchecked_hosted_tool_is_refused_when_a_context_is_made() {
    let w = world();
    w.house();
    let who = w.character("edited");
    w.give_model(who, w.deepseek, "ds-flash", Some(1024));
    w.exec(
        "INSERT INTO character_model_hosted_tools (principal_id, name, wire_type) VALUES (?1, 'web_search', 'web_search_20250305')",
        rusqlite::params![who.as_bytes().to_vec()],
    );
    let conv = w.ctx("conv", None);
    let err = w.db.write_context_character(conv.context_id, who, None, None).unwrap_err().to_string();
    assert!(err.contains("web_search"), "{err}");
    assert!(w.slots(&conv).is_empty(), "a refused copy writes no slot");
}

/// A fork copies the source's hosted tools verbatim; removing one from the
/// character later changes no context already made.
#[test]
fn a_fork_copies_hosted_tools_and_a_removal_moves_no_context() {
    let w = world();
    w.house();
    let who = w.character("forker");
    w.give_model(who, w.anthropic, "claude-haiku-5-5", Some(1024));
    w.db.set_character_hosted_tool(who, &web_search()).unwrap();
    let parent = w.ctx("parent", None);
    w.db.write_context_character(parent.context_id, who, None, None).unwrap();
    let child = w.ctx("child", Some(&parent));
    w.db.copy_context_character(parent.context_id, child.context_id).unwrap();

    assert!(w.db.remove_character_hosted_tool(who, "web_search").unwrap());
    assert!(!w.db.remove_character_hosted_tool(who, "web_search").unwrap(), "nothing left to remove");
    assert!(w.db.character_hosted_tools(who).unwrap().is_empty());
    for ctx in [&parent, &child] {
        assert_eq!(w.db.context_slot_hosted_tools(ctx.context_id, "model").unwrap(), vec![web_search()], "{}", ctx.label.as_deref().unwrap_or(""));
    }
}

/// Setting a supervisor again clears the stored notes that describe the old
/// one and keeps the rest, for that context only.
#[test]
fn setting_a_supervisor_clears_the_notes_about_it_and_keeps_the_others() {
    let db = KernelDb::temporary().unwrap();
    let ws = db.get_or_create_default_workspace(kaijutsu_types::PrincipalId::system()).unwrap();
    let [scratch, other] = ["scratch", "other"].map(|label| {
        let row = make_context_row(Some(label));
        insert_context_with_doc(&db, &row, ws);
        row.context_id
    });
    let add = |kind: &str, ctx: ContextId, note: &str| {
        db.conn
            .execute(
                "INSERT INTO context_character_migration_report (kind, context_id, note, recorded_at) VALUES (?1, ?2, ?3, 1)",
                params![kind, blob_param(ctx.as_bytes()), note],
            )
            .unwrap();
    };
    add("archived_no_senpai", scratch, "archived with no senpai");
    add("dropped", scratch, "a root console has no senpai: senpai_ctx x is not carried");
    add("unmapped", scratch, "no performer: its senpai_ctx x is kept");
    add("dropped", scratch, "has no context character, so its cast and model override run nothing");
    add("root_label_kept", scratch, "the label stays");
    add("senpai_assigned", other, "had no senpai");

    db.set_context_supervisor(scratch, Some(other)).unwrap();

    let left: Vec<(String, Option<ContextId>)> =
        db.context_character_migration_report().unwrap().into_iter().map(|n| (n.kind, n.context_id)).collect();
    let expected = [("dropped", scratch), ("root_label_kept", scratch), ("senpai_assigned", other)];
    assert_eq!(left, expected.map(|(kind, ctx)| (kind.to_string(), Some(ctx))));
}
