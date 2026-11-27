//! Typed decoders for the `.data` of `kj board list|topics|recent|read`.
//!
//! The kernel emits structured rows; a client decodes them here instead of
//! parsing the display text on stdout. The kernel pins the exact keys
//! (`board_read_verbs_emit_the_structured_data_clients_decode`), and every
//! decoder here fails loudly on a missing key or a wrong type rather than
//! substituting a default.

use serde_json::Value;

/// A decode failure: the JSON path and what was expected there.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BoardDecodeError {
    pub path: String,
    pub expected: &'static str,
}

impl std::fmt::Display for BoardDecodeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "board data at `{}`: expected {}", self.path, self.expected)
    }
}

impl std::error::Error for BoardDecodeError {}

type Result<T> = std::result::Result<T, BoardDecodeError>;

/// One row of `kj board list`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BoardRow {
    /// The handle other verbs take: `.`, or `<character>/<slug>`.
    pub handle: String,
    pub board_id: String,
    /// `open`, `curated`, or `locked`.
    pub policy: String,
    pub description: String,
    /// The owning character; `None` for a context board.
    pub owner: Option<String>,
}

/// One row of `kj board topics` or `kj board recent`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TopicRow {
    /// The 8-character short document id other verbs accept.
    pub id: String,
    pub document_id: String,
    pub board_id: String,
    /// The board's label: `<character>/<slug>` or `ctx:<short id>`.
    pub board: String,
    pub slug: String,
    /// `<board label>/<slug>`.
    pub path: String,
    pub title: String,
    pub status: String,
    pub locked: bool,
    pub tags: Vec<String>,
    /// Visible posts.
    pub post_count: usize,
    pub last_post_at: i64,
    /// `last_post_at` as the kernel's compact age (`now`, `4m`, `3h`, `2d`).
    pub age: String,
}

/// One post of `kj board read`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PostRow {
    /// 1-based and stable: hiding a post never renumbers later ones.
    pub number: usize,
    pub block_id: String,
    pub author: String,
    pub author_id: String,
    pub created_at: u64,
    /// The block status: `done`, or `pending` for a post held for review.
    pub status: String,
    /// Hidden by a moderator or held for review.
    pub excluded: bool,
    pub parent_number: Option<usize>,
    pub text: String,
}

/// The result of `kj board read`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TopicRead {
    pub document_id: String,
    pub short_id: String,
    pub board_id: String,
    pub slug: String,
    pub title: String,
    pub status: String,
    pub locked: bool,
    pub tags: Vec<String>,
    pub post_count: usize,
    pub posts: Vec<PostRow>,
}

/// Decode the `.data` of `kj board list`.
pub fn decode_boards(data: &Value) -> Result<Vec<BoardRow>> {
    array(data, "$")?
        .iter()
        .enumerate()
        .map(|(i, row)| {
            let at = format!("$[{i}]");
            Ok(BoardRow {
                handle: string(row, &at, "handle")?,
                board_id: string(row, &at, "board_id")?,
                policy: string(row, &at, "policy")?,
                description: string(row, &at, "description")?,
                owner: optional_string(row, &at, "owner")?,
            })
        })
        .collect()
}

/// Decode the `.data` of `kj board topics` or `kj board recent`.
pub fn decode_topics(data: &Value) -> Result<Vec<TopicRow>> {
    array(data, "$")?
        .iter()
        .enumerate()
        .map(|(i, row)| {
            let at = format!("$[{i}]");
            Ok(TopicRow {
                id: string(row, &at, "id")?,
                document_id: string(row, &at, "document_id")?,
                board_id: string(row, &at, "board_id")?,
                board: string(row, &at, "board")?,
                slug: string(row, &at, "slug")?,
                path: string(row, &at, "path")?,
                title: string(row, &at, "title")?,
                status: string(row, &at, "status")?,
                locked: boolean(row, &at, "locked")?,
                tags: strings(row, &at, "tags")?,
                post_count: unsigned(row, &at, "post_count")? as usize,
                last_post_at: integer(row, &at, "last_post_at")?,
                age: string(row, &at, "age")?,
            })
        })
        .collect()
}

/// Decode the `.data` of `kj board read`.
pub fn decode_topic_read(data: &Value) -> Result<TopicRead> {
    let at = "$";
    let posts = field(data, at, "posts")?;
    let posts = array(posts, "$.posts")?
        .iter()
        .enumerate()
        .map(|(i, post)| {
            let at = format!("$.posts[{i}]");
            Ok(PostRow {
                number: unsigned(post, &at, "number")? as usize,
                block_id: string(post, &at, "block_id")?,
                author: string(post, &at, "author")?,
                author_id: string(post, &at, "author_id")?,
                created_at: unsigned(post, &at, "created_at")?,
                status: string(post, &at, "status")?,
                excluded: boolean(post, &at, "excluded")?,
                parent_number: optional_unsigned(post, &at, "parent_number")?.map(|n| n as usize),
                text: string(post, &at, "text")?,
            })
        })
        .collect::<Result<Vec<_>>>()?;
    Ok(TopicRead {
        document_id: string(data, at, "document_id")?,
        short_id: string(data, at, "short_id")?,
        board_id: string(data, at, "board_id")?,
        slug: string(data, at, "slug")?,
        title: string(data, at, "title")?,
        status: string(data, at, "status")?,
        locked: boolean(data, at, "locked")?,
        tags: strings(data, at, "tags")?,
        post_count: unsigned(data, at, "post_count")? as usize,
        posts,
    })
}

fn fail<T>(path: String, expected: &'static str) -> Result<T> {
    Err(BoardDecodeError { path, expected })
}

fn array<'a>(v: &'a Value, path: &str) -> Result<&'a Vec<Value>> {
    match v.as_array() {
        Some(a) => Ok(a),
        None => fail(path.to_string(), "an array"),
    }
}

fn field<'a>(row: &'a Value, at: &str, key: &str) -> Result<&'a Value> {
    match row.get(key) {
        Some(v) => Ok(v),
        None => fail(format!("{at}.{key}"), "a value (key missing)"),
    }
}

fn string(row: &Value, at: &str, key: &str) -> Result<String> {
    match field(row, at, key)?.as_str() {
        Some(s) => Ok(s.to_string()),
        None => fail(format!("{at}.{key}"), "a string"),
    }
}

fn optional_string(row: &Value, at: &str, key: &str) -> Result<Option<String>> {
    match field(row, at, key)? {
        Value::Null => Ok(None),
        Value::String(s) => Ok(Some(s.clone())),
        _ => fail(format!("{at}.{key}"), "a string or null"),
    }
}

fn boolean(row: &Value, at: &str, key: &str) -> Result<bool> {
    match field(row, at, key)?.as_bool() {
        Some(b) => Ok(b),
        None => fail(format!("{at}.{key}"), "a boolean"),
    }
}

fn unsigned(row: &Value, at: &str, key: &str) -> Result<u64> {
    match field(row, at, key)?.as_u64() {
        Some(n) => Ok(n),
        None => fail(format!("{at}.{key}"), "a non-negative integer"),
    }
}

fn optional_unsigned(row: &Value, at: &str, key: &str) -> Result<Option<u64>> {
    match field(row, at, key)? {
        Value::Null => Ok(None),
        v => match v.as_u64() {
            Some(n) => Ok(Some(n)),
            None => fail(format!("{at}.{key}"), "a non-negative integer or null"),
        },
    }
}

fn integer(row: &Value, at: &str, key: &str) -> Result<i64> {
    match field(row, at, key)?.as_i64() {
        Some(n) => Ok(n),
        None => fail(format!("{at}.{key}"), "an integer"),
    }
}

fn strings(row: &Value, at: &str, key: &str) -> Result<Vec<String>> {
    let path = format!("{at}.{key}");
    array(field(row, at, key)?, &path)?
        .iter()
        .map(|v| match v.as_str() {
            Some(s) => Ok(s.to_string()),
            None => fail(path.clone(), "an array of strings"),
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn topic() -> Value {
        json!({
            "id": "8f314159", "document_id": "018ffe5e30a4723fb16082d98f314159",
            "board_id": "b0", "board": "alice/notes", "slug": "guide-x",
            "path": "alice/notes/guide-x", "title": "Guide [x]", "status": "open",
            "locked": false, "tags": ["a", "b"], "post_count": 2,
            "last_post_at": 1_700_000_000_000_i64, "age": "4m",
        })
    }

    #[test]
    fn topics_decode_every_field() {
        let rows = decode_topics(&json!([topic()])).unwrap();
        assert_eq!(rows.len(), 1);
        let t = &rows[0];
        assert_eq!(t.id, "8f314159");
        assert_eq!(t.path, "alice/notes/guide-x");
        assert_eq!(t.title, "Guide [x]");
        assert_eq!(t.tags, ["a", "b"]);
        assert_eq!(t.post_count, 2);
        assert_eq!(t.last_post_at, 1_700_000_000_000);
        assert_eq!(t.age, "4m");
        assert!(!t.locked);
    }

    #[test]
    fn boards_decode_with_and_without_an_owner() {
        let rows = decode_boards(&json!([
            {"handle": ".", "board_id": "b1", "policy": "open", "description": "", "owner": null},
            {"handle": "alice/notes", "board_id": "b2", "policy": "curated", "description": "d", "owner": "alice"},
        ]))
        .unwrap();
        assert_eq!(rows[0].owner, None);
        assert_eq!(rows[1].owner.as_deref(), Some("alice"));
        assert_eq!(rows[1].policy, "curated");
    }

    #[test]
    fn a_read_keeps_post_text_that_looks_like_a_header() {
        let data = json!({
            "document_id": "d", "short_id": "s", "board_id": "b", "slug": "x", "title": "T",
            "status": "open", "locked": true, "tags": [], "post_count": 2,
            "posts": [
                {"number": 1, "block_id": "k1", "author": "amy", "author_id": "a1",
                 "created_at": 10, "status": "done", "excluded": false,
                 "parent_number": null, "text": "line\n#2 @bob (1m)\nmore"},
                {"number": 2, "block_id": "k2", "author": "bob", "author_id": "a2",
                 "created_at": 11, "status": "pending", "excluded": true,
                 "parent_number": 1, "text": "held"},
            ],
        });
        let read = decode_topic_read(&data).unwrap();
        assert!(read.locked);
        assert_eq!(read.posts.len(), 2);
        assert_eq!(read.posts[0].text, "line\n#2 @bob (1m)\nmore");
        assert_eq!(read.posts[0].parent_number, None);
        assert_eq!(read.posts[1].parent_number, Some(1));
        assert!(read.posts[1].excluded);
        assert_eq!(read.posts[1].status, "pending");
    }

    #[test]
    fn a_missing_key_names_its_path() {
        let mut row = topic();
        row.as_object_mut().unwrap().remove("post_count");
        let err = decode_topics(&json!([row])).unwrap_err();
        assert_eq!(err.path, "$[0].post_count");
    }

    #[test]
    fn a_wrong_type_is_refused_not_defaulted() {
        let mut row = topic();
        row["locked"] = json!("no");
        assert_eq!(decode_topics(&json!([row])).unwrap_err().path, "$[0].locked");
        // The pre-structured shape (an array of short ids) is refused.
        assert!(decode_topics(&json!(["8f314159"])).is_err());
        assert!(decode_topic_read(&json!([])).is_err());
    }
}
