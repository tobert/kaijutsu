//! Usage accumulation for ACP turns settled with `kj session settle-turn`.

use agent_client_protocol::v1::schema::UsageUpdate;
use serde_json::Value;

/// Token usage captured during a single ACP prompt turn.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TurnUsage {
    pub input_tokens: Option<u64>,
    pub output_tokens: Option<u64>,
    pub cache_read_tokens: Option<u64>,
    pub cache_write_tokens: Option<u64>,
    pub reasoning_tokens: Option<u64>,
    pub size: Option<u64>,
}

impl TurnUsage {
    /// Merge an ACP `UsageUpdate` notification into this turn's usage snapshot.
    pub fn record_usage_update(&mut self, update: &UsageUpdate) {
        self.input_tokens = Some(update.used);
        self.size = Some(update.size);
        let Some(turn_usage) = update
            .meta
            .as_ref()
            .and_then(|meta| meta.get("antigravity"))
            .and_then(|agy| agy.get("turnUsage"))
            .and_then(Value::as_object)
        else {
            return;
        };
        let get = |keys: &[&str]| {
            keys.iter()
                .find_map(|key| turn_usage.get(*key).and_then(Value::as_u64))
        };
        if let Some(v) = get(&["inputTokens", "input_tokens"]) {
            self.input_tokens = Some(v);
        }
        if let Some(v) = get(&["outputTokens", "output_tokens"]) {
            self.output_tokens = Some(v);
        }
        if let Some(v) = get(&["cacheReadTokens", "cache_read_tokens"]) {
            self.cache_read_tokens = Some(v);
        }
        if let Some(v) = get(&["cacheWriteTokens", "cache_write_tokens"]) {
            self.cache_write_tokens = Some(v);
        }
        if let Some(v) = get(&["reasoningTokens", "reasoning_tokens", "thoughtTokens", "thought_tokens"]) {
            self.reasoning_tokens = Some(v);
        }
    }

    pub fn is_empty(&self) -> bool {
        self.input_tokens.is_none()
            && self.output_tokens.is_none()
            && self.cache_read_tokens.is_none()
            && self.cache_write_tokens.is_none()
            && self.reasoning_tokens.is_none()
    }

    /// Append usage flags to a `kj session settle-turn` argv when any count is present.
    pub fn append_settle_args(&self, argv: &mut Vec<String>, provider: &str, model: &str) {
        if self.is_empty() {
            return;
        }
        argv.push("--provider".to_string());
        argv.push(provider.to_string());
        argv.push("--model".to_string());
        argv.push(model.to_string());
        for (flag, value) in [
            ("--input-tokens", self.input_tokens),
            ("--output-tokens", self.output_tokens),
            ("--cache-read-tokens", self.cache_read_tokens),
            ("--cache-write-tokens", self.cache_write_tokens),
            ("--reasoning-tokens", self.reasoning_tokens),
        ] {
            if let Some(n) = value {
                argv.push(flag.to_string());
                argv.push(n.to_string());
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn records_usage_update_and_antigravity_breakdown() {
        let mut usage = TurnUsage::default();
        let update = UsageUpdate::new(42_000, 1_048_576).meta(
            json!({
                "antigravity": {
                    "turnUsage": {
                        "outputTokens": 1200,
                        "cacheReadTokens": 30000,
                        "cacheWriteTokens": 500,
                        "thoughtTokens": 400
                    }
                }
            })
            .as_object()
            .cloned(),
        );
        usage.record_usage_update(&update);
        let mut argv = vec!["session".into(), "settle-turn".into()];
        usage.append_settle_args(&mut argv, "agy-acp", "gemini-3");
        assert!(argv.windows(2).any(|w| w == ["--provider", "agy-acp"]));
        assert!(argv.windows(2).any(|w| w == ["--model", "gemini-3"]));
        assert!(argv.windows(2).any(|w| w == ["--input-tokens", "42000"]));
        assert!(argv.windows(2).any(|w| w == ["--output-tokens", "1200"]));
        assert!(argv.windows(2).any(|w| w == ["--cache-read-tokens", "30000"]));
        assert!(argv.windows(2).any(|w| w == ["--cache-write-tokens", "500"]));
        assert!(argv.windows(2).any(|w| w == ["--reasoning-tokens", "400"]));
    }
}
