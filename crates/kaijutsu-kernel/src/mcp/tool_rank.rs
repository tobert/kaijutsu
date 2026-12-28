//! Ranking and rendering for `tool_search` and `kj tool search`
//! (`docs/tools.md`): BM25 over each bound tool's instance id, name,
//! description, and parameter names and descriptions.

use std::collections::BTreeSet;

use serde_json::Value;

use super::KernelTool;
use super::loaded::LoadedTool;

pub(crate) const DEFAULT_LIMIT: u32 = 10;
pub(crate) const MAX_LIMIT: u32 = 50;

/// Term-frequency saturation and length normalization, the usual BM25 values.
const K1: f64 = 1.2;
const B: f64 = 0.75;

/// Longest first sentence a hit line carries, in chars.
const SENTENCE_CHARS: usize = 160;

/// Lowercase words of `text`: split on anything that is not a letter or
/// digit, and on case changes. A word split by case also yields its unsplit
/// form, so `github` finds `GitHub`.
fn tokens(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    for word in text.split(|c: char| !c.is_alphanumeric()).filter(|w| !w.is_empty()) {
        let chars: Vec<char> = word.chars().collect();
        let mut start = 0;
        for i in 1..chars.len() {
            let after_lower = !chars[i - 1].is_uppercase() && chars[i].is_uppercase();
            let acronym_end = chars[i - 1].is_uppercase()
                && chars[i].is_uppercase()
                && chars.get(i + 1).is_some_and(|c| c.is_lowercase());
            if after_lower || acronym_end {
                out.push(chars[start..i].iter().collect::<String>().to_lowercase());
                start = i;
            }
        }
        if start > 0 {
            out.push(chars[start..].iter().collect::<String>().to_lowercase());
        }
        out.push(word.to_lowercase());
    }
    out
}

/// Every property name and `description` string under `schema`. The keys of
/// `properties` and `$defs` are names, so only their values are walked as
/// schemas.
fn schema_text<'a>(schema: &'a Value, out: &mut Vec<&'a str>) {
    let Value::Object(map) = schema else {
        if let Value::Array(items) = schema {
            items.iter().for_each(|item| schema_text(item, out));
        }
        return;
    };
    for (key, value) in map {
        match (key.as_str(), value) {
            ("description", Value::String(s)) => out.push(s),
            ("properties", Value::Object(props)) => {
                for (name, schema) in props {
                    out.push(name);
                    schema_text(schema, out);
                }
            }
            ("$defs" | "definitions", Value::Object(defs)) => {
                defs.values().for_each(|schema| schema_text(schema, out));
            }
            ("items" | "additionalProperties" | "anyOf" | "oneOf" | "allOf", _) => schema_text(value, out),
            _ => {}
        }
    }
}

fn document(tool: &KernelTool) -> Vec<String> {
    let mut texts = vec![tool.instance.as_str(), tool.name.as_str()];
    texts.extend(tool.description.as_deref());
    schema_text(&tool.input_schema, &mut texts);
    texts.into_iter().flat_map(tokens).collect()
}

/// Indexes into `bound` of the tools sharing a word with `query`, best first.
/// Ties order by visible name.
pub(crate) fn rank(bound: &[(String, KernelTool)], query: &str) -> Vec<usize> {
    let terms: BTreeSet<String> = tokens(query).into_iter().collect();
    let documents: Vec<Vec<String>> = bound.iter().map(|(_, t)| document(t)).collect();
    let total: usize = documents.iter().map(Vec::len).sum();
    if total == 0 {
        return Vec::new();
    }
    let count = documents.len() as f64;
    let average = total as f64 / count;

    let mut scores = vec![0.0_f64; documents.len()];
    for term in &terms {
        let frequencies: Vec<usize> =
            documents.iter().map(|d| d.iter().filter(|t| *t == term).count()).collect();
        let containing = frequencies.iter().filter(|f| **f > 0).count() as f64;
        let idf = (1.0 + (count - containing + 0.5) / (containing + 0.5)).ln();
        for (i, &frequency) in frequencies.iter().enumerate() {
            if frequency == 0 {
                continue;
            }
            let tf = frequency as f64;
            let length = documents[i].len() as f64 / average;
            scores[i] += idf * tf * (K1 + 1.0) / (tf + K1 * (1.0 - B + B * length));
        }
    }

    let mut hits: Vec<usize> = (0..bound.len()).filter(|&i| scores[i] > 0.0).collect();
    hits.sort_by(|&a, &b| scores[b].total_cmp(&scores[a]).then_with(|| bound[a].0.cmp(&bound[b].0)));
    hits
}

/// A search result: the text both surfaces print, and its hits as data.
#[derive(Debug)]
pub(crate) struct Search {
    pub text: String,
    pub hits: Vec<Value>,
}

/// The search behind `tool_search` and `kj tool search`. `bound` is all it
/// reads tools from. A `limit` of `None` or 0 means [`DEFAULT_LIMIT`].
pub(crate) fn search(
    bound: &[(String, KernelTool)],
    loaded: &BTreeSet<LoadedTool>,
    query: &str,
    limit: Option<u32>,
) -> Result<Search, String> {
    if tokens(query).is_empty() {
        return Err("the query has no letters or digits to search for".to_string());
    }
    let limit = match limit {
        Some(0) | None => DEFAULT_LIMIT,
        Some(n) => n.min(MAX_LIMIT),
    } as usize;
    let ranked = rank(bound, query);
    let shown = &ranked[..ranked.len().min(limit)];
    if shown.is_empty() {
        return Ok(Search {
            text: format!(
                "no match among {} bound tools; `kj tool list` names each one",
                bound.len()
            ),
            hits: Vec::new(),
        });
    }

    let mut lines = vec![format!(
        "{} of {} matches among {} bound tools, best first",
        shown.len(),
        ranked.len(),
        bound.len()
    )];
    let mut hits = Vec::new();
    let mut unloaded: Vec<&str> = Vec::new();
    for &i in shown {
        let (visible, tool) = &bound[i];
        let is_loaded = loaded.contains(&(tool.instance.clone(), tool.name.clone()));
        if !is_loaded {
            unloaded.push(visible);
        }
        let parameters = parameter_names(&tool.input_schema);
        let state = if is_loaded { "loaded" } else { "not loaded" };
        let mut line = format!("{visible}  {}  {state}", one_line(tool.instance.as_str()));
        let sentence = first_sentence(tool.description.as_deref().unwrap_or(""));
        if !sentence.is_empty() {
            line.push_str("  ");
            line.push_str(&sentence);
        }
        if !parameters.is_empty() {
            line.push_str("  params: ");
            line.push_str(&parameters.join(", "));
        }
        lines.push(line);
        hits.push(serde_json::json!({
            "name": visible,
            "instance": tool.instance.as_str(),
            "tool": tool.name,
            "loaded": is_loaded,
            "parameters": parameters,
        }));
    }
    if unloaded.is_empty() {
        lines.push("every hit shown is loaded".to_string());
    } else {
        lines.push("load the hits not yet loaded:".to_string());
        lines.push(load_command(&unloaded));
    }
    Ok(Search { text: lines.join("\n"), hits })
}

/// The command that loads `names`, each one literal word. Visible names are
/// `[A-Za-z0-9_-]`, so single quotes hold them; `--` keeps a leading `-` from
/// reading as a flag.
fn load_command(names: &[&str]) -> String {
    let mut command = String::from("kj tool load");
    if names.iter().any(|n| n.starts_with('-')) {
        command.push_str(" --");
    }
    for name in names {
        command.push_str(" '");
        command.push_str(name);
        command.push('\'');
    }
    command
}

/// The schema's top-level parameter names, its variants' included.
pub(crate) fn parameter_names(schema: &Value) -> Vec<String> {
    let variants = ["anyOf", "oneOf", "allOf"]
        .into_iter()
        .filter_map(|key| schema.get(key).and_then(Value::as_array))
        .flatten();
    let mut names: Vec<String> = Vec::new();
    for object in std::iter::once(schema).chain(variants) {
        for name in object.get("properties").and_then(Value::as_object).into_iter().flatten().map(|(n, _)| n) {
            let name = one_line(name);
            if !names.contains(&name) {
                names.push(name);
            }
        }
    }
    names
}

/// `text` with every run of whitespace and control chars as one space, so a
/// server's strings cannot break a hit across lines.
fn one_line(text: &str) -> String {
    text.split(|c: char| c.is_whitespace() || c.is_control())
        .filter(|w| !w.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
}

/// The first sentence of a description: up to a blank line, or to `.`, `!`,
/// or `?` followed by a word that does not start in lower case. Cut at
/// [`SENTENCE_CHARS`].
fn first_sentence(description: &str) -> String {
    let paragraph = description.trim().split("\n\n").next().unwrap_or("");
    let line = one_line(paragraph);
    let end = line
        .match_indices(['.', '!', '?'])
        .map(|(at, mark)| at + mark.len())
        .find(|&end| {
            let rest = &line[end..];
            rest.is_empty()
                || rest.strip_prefix(' ').is_some_and(|r| !r.starts_with(|c: char| c.is_lowercase()))
        })
        .unwrap_or(line.len());
    let sentence = &line[..end];
    match sentence.char_indices().nth(SENTENCE_CHARS) {
        Some((cut, _)) => format!("{}...", &sentence[..cut]),
        None => sentence.to_string(),
    }
}

#[cfg(test)]
mod recall {
    use super::*;
    use crate::mcp::InstanceId;
    use std::collections::HashMap;

    /// The synthetic fixture as a bound set, with visible names resolved as
    /// the broker resolves them: `instance__tool` where a name repeats.
    pub(super) fn fixture() -> Vec<(String, KernelTool)> {
        let mut tools = Vec::new();
        let mut instance = "";
        for line in include_str!("tool_rank/recall_fixture.txt").lines() {
            if line.starts_with('#') || line.is_empty() {
                continue;
            }
            if let Some(name) = line.strip_prefix('@') {
                instance = name;
                continue;
            }
            let mut fields = line.split('|');
            let (name, description, params) =
                (fields.next().unwrap(), fields.next().unwrap(), fields.next().unwrap());
            let properties: serde_json::Map<String, serde_json::Value> = params
                .split(';')
                .filter(|p| !p.is_empty())
                .map(|p| {
                    let (n, d) = p.split_once(':').unwrap();
                    (n.to_string(), serde_json::json!({"type": "string", "description": d}))
                })
                .collect();
            tools.push(KernelTool {
                instance: InstanceId::new(instance),
                name: name.to_string(),
                description: Some(description.to_string()),
                input_schema: serde_json::json!({"type": "object", "properties": properties}),
            });
        }
        let mut counts: HashMap<String, usize> = HashMap::new();
        for t in &tools {
            *counts.entry(t.name.clone()).or_default() += 1;
        }
        tools
            .into_iter()
            .map(|t| {
                let visible = if counts[&t.name] > 1 {
                    format!("{}__{}", t.instance.as_str(), t.name).replace('.', "_")
                } else {
                    t.name.clone()
                };
                (visible, t)
            })
            .collect()
    }

    /// Task phrasings and the tool each one is after.
    const TASKS: &[(&str, &str, &str)] = &[
        ("file a bug about the login page crashing", "issue_tracker", "create_issue"),
        ("post a message to the team chat channel", "chat", "post_message"),
        ("send an email to a customer with an attachment", "mail", "send_email"),
        ("see why the last build failed", "ci", "get_job_log"),
        ("roll back the production deployment to the previous version", "deploy", "rollback_release"),
        ("find slow database queries", "database", "list_slow_queries"),
        ("who is on call right now", "oncall", "get_current_oncall"),
        ("open a pull request for my branch", "repo", "create_pull_request"),
        ("leave a review comment on a line of the diff", "repo", "add_review_comment"),
        ("schedule a meeting with three people next week", "calendar", "create_event"),
        ("when is everyone free for an hour", "calendar", "find_free_slots"),
        ("graph CPU usage for a service over the past day", "metrics", "query_range"),
        ("search application logs for timeout errors", "logs", "search_logs"),
        ("turn on a feature flag for ten percent of users", "feature_flags", "set_rollout_percentage"),
        ("rotate an API key that leaked", "secrets", "rotate_secret"),
        ("point a new subdomain at our load balancer", "dns", "create_record"),
        ("restart the crashed pod", "cluster", "restart_pod"),
        ("refund a customer's last charge", "billing", "create_refund"),
        ("upload a screenshot to the shared drive", "drive", "upload_file"),
        ("translate this paragraph into Japanese", "translate", "translate_text"),
        ("who changed this line of code last", "repo", "get_blame"),
        ("acknowledge the alert that just paged me", "oncall", "acknowledge_incident"),
        // Aimed at a name or purpose that another instance shares.
        ("ship version 2 of the payments service to staging", "deploy", "create_release"),
        ("share this file in the engineering channel", "chat", "upload_file"),
        ("when is the next rotation for the on-call schedule", "oncall", "list_schedules"),
    ];

    /// Tasks whose tool BM25 does not rank in the top five. Each needs a
    /// meaning the tool's text does not spell: "meeting" for an event,
    /// "subdomain" for a DNS record, "roll back" for `rollback`; "file a bug"
    /// is outweighed by the many tools about files and pages.
    const KNOWN_MISSES: &[&str] = &[
        "create_issue",
        "rollback_release",
        "create_event",
        "create_record",
    ];

    #[test]
    fn task_phrasings_find_their_tools_in_the_top_five() {
        let bound = fixture();
        assert_eq!(bound.len(), 300);
        let (mut misses, mut report) = (Vec::new(), Vec::new());
        for (task, instance, tool) in TASKS {
            let top: Vec<String> = rank(&bound, task)
                .into_iter()
                .take(5)
                .map(|i| format!("{}:{}", bound[i].1.instance.as_str(), bound[i].1.name))
                .collect();
            let want = format!("external.{instance}:{tool}");
            if !top.contains(&want) {
                misses.push(*tool);
                report.push(format!("'{task}': want {want}, got {top:?}"));
            }
        }
        assert_eq!(
            misses,
            KNOWN_MISSES,
            "the misses changed. A new one is a ranking regression: fix the ranker. \
             One that is now found: delete it from KNOWN_MISSES.\n{}",
            report.join("\n")
        );
    }

    fn none() -> BTreeSet<LoadedTool> {
        BTreeSet::new()
    }

    fn tool(instance: &str, name: &str, description: &str, schema: Value) -> (String, KernelTool) {
        let tool = KernelTool {
            instance: InstanceId::new(instance),
            name: name.to_string(),
            description: Some(description.to_string()),
            input_schema: schema,
        };
        (name.to_string(), tool)
    }

    #[test]
    fn names_split_on_punctuation_and_case() {
        assert_eq!(tokens("builtin.file_read-all"), ["builtin", "file", "read", "all"]);
        assert_eq!(tokens("getHTTPResponse"), ["get", "http", "response", "gethttpresponse"]);
        assert_eq!(tokens("GitHub s3"), ["git", "hub", "github", "s3"]);
        assert!(tokens(" ._- ").is_empty());
    }

    #[test]
    fn a_word_found_only_in_a_parameter_finds_the_tool() {
        let bound = [
            tool("a", "alpha", "One.", serde_json::json!({"properties": {"zoneName": {}}})),
            tool("a", "beta", "Two.", serde_json::json!({"properties": {"x": {
                "items": {"properties": {"y": {"description": "a kumquat"}}}}}})),
            tool("a", "gamma", "Three.", serde_json::json!({"$defs": {"t": {
                "properties": {"tangerine": {}}}}, "properties": {}})),
        ];
        assert_eq!(rank(&bound, "zone"), [0]);
        assert_eq!(rank(&bound, "kumquat"), [1]);
        assert_eq!(rank(&bound, "tangerine"), [2]);
        assert!(rank(&bound, "properties items").is_empty(), "schema keywords are not words of a tool");
    }

    #[test]
    fn ties_order_by_visible_name() {
        let mut bound = vec![
            tool("b", "zulu", "Same.", serde_json::json!({})),
            tool("b", "kilo", "Same.", serde_json::json!({})),
            tool("b", "echo", "Same.", serde_json::json!({})),
        ];
        let order = |bound: &[(String, KernelTool)]| -> Vec<String> {
            rank(bound, "same").into_iter().map(|i| bound[i].0.clone()).collect()
        };
        assert_eq!(order(&bound), ["echo", "kilo", "zulu"]);
        bound.reverse();
        assert_eq!(order(&bound), ["echo", "kilo", "zulu"]);
    }

    #[test]
    fn the_limit_defaults_to_ten_and_caps_at_fifty() {
        let bound = fixture();
        // Every fixture instance is `external`.
        for (limit, want) in [(None, 10), (Some(0), 10), (Some(3), 3), (Some(50), 50), (Some(1000), 50)] {
            let found = search(&bound, &none(), "external", limit).unwrap();
            assert_eq!(found.hits.len(), want, "{limit:?}");
            assert!(found.text.starts_with(&format!("{want} of 300 matches among 300 bound tools")), "{}", found.text);
        }
    }

    #[test]
    fn a_query_without_words_is_refused_and_one_without_matches_says_so() {
        let bound = fixture();
        assert!(search(&bound, &none(), " .- ", None).is_err());
        let found = search(&bound, &none(), "xyzzy", None).unwrap();
        assert!(found.hits.is_empty());
        assert!(found.text.starts_with("no match among 300 bound tools"), "{}", found.text);
    }

    #[test]
    fn a_hit_is_one_line_and_the_result_ends_by_loading_the_unloaded() {
        let schema = serde_json::json!({"properties": {"jql": {}, "max\nrows": {}}});
        let bound = [
            tool("jira", "find_things", "Find things,\ne.g. by owner. Not this part.", schema),
            tool("jira", "drop_things", "Drop things.", serde_json::json!({})),
        ];
        let loaded: BTreeSet<LoadedTool> = [(InstanceId::new("jira"), "drop_things".to_string())].into();
        let found = search(&bound, &loaded, "things", None).unwrap();
        let lines: Vec<&str> = found.text.lines().collect();
        assert_eq!(lines.len(), 5, "{}", found.text);
        assert_eq!(lines[1], "drop_things  jira  loaded  Drop things.");
        assert_eq!(lines[2], "find_things  jira  not loaded  Find things, e.g. by owner.  params: jql, max rows");
        assert_eq!(lines[4], "kj tool load 'find_things'");

        let all: BTreeSet<LoadedTool> =
            bound.iter().map(|(_, t)| (t.instance.clone(), t.name.clone())).collect();
        let found = search(&bound, &all, "things", None).unwrap();
        assert!(found.text.ends_with("every hit shown is loaded"), "{}", found.text);
    }

    #[test]
    fn a_long_first_sentence_is_cut_at_a_char_boundary() {
        let cut = first_sentence(&"é".repeat(400));
        assert_eq!(cut.chars().count(), SENTENCE_CHARS + 3);
    }

    #[test]
    fn a_name_that_looks_like_a_flag_is_loaded_after_the_separator() {
        assert_eq!(load_command(&["-x", "y"]), "kj tool load -- '-x' 'y'");
    }
}
