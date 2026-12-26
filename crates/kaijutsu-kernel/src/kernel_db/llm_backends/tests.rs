use super::*;

/// A backend named `openrouter` and its `qwen3` embedding model row.
fn embedding_backend(db: &KernelDb) -> BackendId {
    let backend_id = BackendId::new();
    db.conn.execute(
        "INSERT INTO backends (backend_id, name, kind, base_url, key_optional, created_at, created_by)
         VALUES (?1, 'openrouter', 'openai', 'https://openrouter.ai/api/v1', 1, 0, ?2)",
        params![blob_param(backend_id.as_bytes()), blob_param(PrincipalId::system().as_bytes())],
    ).unwrap();
    db.set_backend_model(&BackendModelRow {
        backend_id, model_id: "qwen/qwen3-embedding-8b".into(), context_window: None, extra: None,
        tunables: Default::default(), embedding_profile: Some("qwen3".into()),
    }).unwrap();
    backend_id
}

fn embedding_row(backend_id: BackendId) -> EmbeddingConfigRow {
    EmbeddingConfigRow {
        enabled: true, backend_id, model: "qwen/qwen3-embedding-8b".into(),
        dimensions: 1024, timeout_ms: 30_000, max_in_flight: 2, max_context_bytes: 2048,
    }
}

/// The shape that named its backend by name and held the profile itself.
const NAME_SHAPE: &str = "DROP TABLE embedding_config;
    CREATE TABLE embedding_config (
        id INTEGER NOT NULL PRIMARY KEY DEFAULT 1 CHECK (id = 1),
        enabled INTEGER NOT NULL DEFAULT 1,
        backend TEXT NOT NULL CHECK (backend != ''),
        model TEXT NOT NULL CHECK (model != ''),
        dimensions INTEGER NOT NULL CHECK (dimensions > 0),
        profile TEXT NOT NULL DEFAULT 'plain',
        timeout_ms INTEGER NOT NULL CHECK (timeout_ms > 0),
        max_in_flight INTEGER NOT NULL CHECK (max_in_flight > 0),
        max_context_bytes INTEGER NOT NULL CHECK (max_context_bytes > 0));";

#[test]
fn an_embedding_row_is_refused_when_it_cannot_work() {
    let db = KernelDb::temporary().unwrap();
    let backend_id = embedding_backend(&db);
    for (what, row) in [
        ("empty model", EmbeddingConfigRow { model: String::new(), ..embedding_row(backend_id) }),
        ("zero dimensions", EmbeddingConfigRow { dimensions: 0, ..embedding_row(backend_id) }),
        ("zero timeout", EmbeddingConfigRow { timeout_ms: 0, ..embedding_row(backend_id) }),
        ("zero concurrency", EmbeddingConfigRow { max_in_flight: 0, ..embedding_row(backend_id) }),
        ("zero projection", EmbeddingConfigRow { max_context_bytes: 0, ..embedding_row(backend_id) }),
        ("no such backend", embedding_row(BackendId::new())),
    ] {
        assert!(db.set_embedding_config(&row).is_err(), "accepted: {what}");
    }
    let error = db.set_embedding_config(&EmbeddingConfigRow { model: "no-profile".into(), ..embedding_row(backend_id) })
        .unwrap_err().to_string();
    assert!(error.contains("--embedding-profile") && error.contains("openrouter/no-profile"),
        "a model without a profile names the command that records one: {error}");
    assert_eq!(db.get_embedding_config().unwrap(), None, "a refusal writes nothing");
}

/// An embedding profile is one of the index's tokens; a typo names them.
#[test]
fn a_model_row_refuses_an_unknown_embedding_profile() {
    let db = KernelDb::temporary().unwrap();
    let backend_id = embedding_backend(&db);
    let error = db.set_backend_model(&BackendModelRow {
        backend_id, model_id: "m".into(), context_window: None, extra: None,
        tunables: Default::default(), embedding_profile: Some("gemini".into()),
    }).unwrap_err().to_string();
    assert!(error.contains("plain") && error.contains("qwen3") && error.contains("embeddinggemma"), "{error}");
}
