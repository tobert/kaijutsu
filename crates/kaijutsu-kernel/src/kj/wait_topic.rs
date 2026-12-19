use std::time::Duration;

use super::{KjCaller, KjDispatcher, KjResult};

impl KjDispatcher {
    pub(crate) async fn wait_for_topic(
        &self,
        topic: &str,
        after: Option<usize>,
        deadline: tokio::time::Instant,
        caller: &KjCaller,
    ) -> KjResult {
        let after = after.unwrap_or(0);
        // Subscribe before the snapshot; notifications are hints, not the source of truth.
        let mut sub = self.kernel().block_flows().subscribe("block.>");
        let mut open = true;
        loop {
            let mut result = self.board_read(topic, 0, Some(after), false, caller);
            let KjResult::Ok { message, data: Some(data), .. } = &mut result else {
                return result;
            };
            let Some(posts) = data.get("posts").and_then(|p| p.as_array()) else {
                return KjResult::Err("kj wait: board read returned no post list".into());
            };
            let cursor = posts.last().and_then(|p| p.get("number")).and_then(|n| n.as_u64()).unwrap_or(after as u64);
            let found = !posts.is_empty();
            let timed_out = tokio::time::Instant::now() >= deadline;
            if found || timed_out {
                let reason = if found { "posts" } else { "timeout" };
                data["cursor"] = cursor.into();
                data["reason"] = reason.into();
                message.push_str(&format!("\n[{}; cursor {}]", reason, cursor));
                return result;
            }
            // Rescan periodically even if a subscription overflows or closes.
            let delay = deadline.saturating_duration_since(tokio::time::Instant::now()).min(Duration::from_secs(2));
            if open {
                if let Ok(None) = tokio::time::timeout(delay, sub.recv()).await {
                    open = false;
                }
            } else {
                tokio::time::sleep(delay).await;
            }
        }
    }
}
