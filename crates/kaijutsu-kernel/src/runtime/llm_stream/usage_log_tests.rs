use super::usage_log_suffix;
use crate::llm::{ClaudeUsageExtra, OpenAiCompatUsageExtra, UsageExtra};

#[test]
fn no_extra_leaves_the_line_unchanged() {
    assert_eq!(usage_log_suffix(&None), "");
}

#[test]
fn claude_logs_additive_cache_counts() {
    let extra = Some(UsageExtra::Claude(ClaudeUsageExtra {
        cache_read_input_tokens: 12000,
        cache_creation_input_tokens: 345, cache_creation_1h_input_tokens: 0,
        ..Default::default()
    }));
    assert_eq!(usage_log_suffix(&extra), ", cache_read=12000, cache_write=345");
}

#[test]
fn openai_compat_logs_hit_and_miss_under_other_names() {
    let extra = Some(UsageExtra::OpenAiCompat(OpenAiCompatUsageExtra {
        prompt_cache_hit_tokens: 900,
        prompt_cache_miss_tokens: 100,
        reasoning_tokens: 7,
        prompt_cache_write_tokens: 0, ..Default::default()
    }));
    assert_eq!(usage_log_suffix(&extra), ", cache_hit=900, cache_miss=100");
}
