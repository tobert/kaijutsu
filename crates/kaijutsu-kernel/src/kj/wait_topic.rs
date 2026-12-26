use kaijutsu_types::ContextId;

use crate::flows::FlowRecv;

use super::{KjCaller, KjDispatcher, KjResult};

#[cfg(test)]
mod tests {
    use super::*;
    use crate::flows::{BlockFlow, FlowBus};
    use crate::kj::test_helpers::{registered_caller, test_dispatcher};
    use crate::kj::wait_schedule::Schedule;
    use tokio::time::{Duration, Instant};

    #[tokio::test(start_paused = true)]
    async fn closed_topic_flow_rechecks_durable_posts_and_obeys_deadline_and_cancel() {
        let d = test_dispatcher().await;
        let caller = registered_caller(&d);
        let post = ["board", "post", ".", "--title", "Queue", "first"].map(String::from);
        let posted = d.dispatch(&post, &caller).await;
        assert!(posted.is_ok(), "{}", posted.message());
        // Subscriptions hold only a weak reference to this temporary bus.
        let closed = |_| FlowBus::<BlockFlow>::new(1).subscribe("block.*");
        let schedule = |seconds| {
            let now = Instant::now();
            Schedule::new(now, now + Duration::from_secs(seconds), true)
        };
        let start = Instant::now();
        let result = d.wait_topic_with("./queue", Some(1), schedule(3), &caller, closed).await;
        assert_eq!(start.elapsed(), Duration::from_secs(3));
        assert!(matches!(result, KjResult::Ok { data: Some(ref data), .. }
            if data["reason"] == "timeout" && data["cursor"] == 1), "{:?}", result.message());
        let message = result.message();
        assert!(message.contains("[timeout; cursor 1]"), "{message}");
        assert!(message.contains("Timeout reached."), "{message}");

        let mut wait = std::pin::pin!(d.wait_topic_with("./queue", Some(1), schedule(60), &caller, closed));
        assert!(futures::poll!(wait.as_mut()).is_pending());
        let reply = ["board", "reply", "./queue", "second"].map(String::from);
        let replied = d.dispatch(&reply, &caller).await;
        assert!(replied.is_ok(), "{}", replied.message());
        let result = tokio::time::timeout(Duration::from_secs(3), wait).await.unwrap();
        assert!(matches!(result, KjResult::Ok { data: Some(data), .. } if data["posts"][0]["text"] == "second"));

        let mut wait = std::pin::pin!(d.wait_topic_with("./queue", Some(2), schedule(60), &caller, closed));
        assert!(futures::poll!(wait.as_mut()).is_pending());
        let start = Instant::now();
        caller.cancel.cancel();
        assert_eq!(wait.await.message(), "kj wait: cancelled");
        assert_eq!(start.elapsed(), Duration::ZERO);
    }
}

impl KjDispatcher {
    #[cfg(test)]
    pub(crate) async fn wait_for_topic(
        &self, topic: &str, after: Option<usize>, deadline: tokio::time::Instant, caller: &KjCaller,
    ) -> KjResult {
        let schedule = super::wait_schedule::Schedule::new(tokio::time::Instant::now(), deadline, false);
        self.wait_for_topic_scheduled(topic, after, schedule, caller).await
    }

    pub(super) async fn wait_for_topic_scheduled(
        &self, topic: &str, after: Option<usize>, schedule: super::wait_schedule::Schedule, caller: &KjCaller,
    ) -> KjResult {
        self.wait_topic_with(topic, after, schedule, caller, |document| {
            self.kernel().block_flows().subscribe_filtered("block.*", move |event| event.context_id() == document)
        }).await
    }

    async fn wait_topic_with(
        &self, topic: &str, after: Option<usize>, mut schedule: super::wait_schedule::Schedule, caller: &KjCaller,
        subscribe: impl Fn(ContextId) -> crate::flows::Subscription<crate::flows::BlockFlow>,
    ) -> KjResult {
        let after = after.unwrap_or(0);
        let mut closed = false;
        let cancelled = || KjResult::Err("kj wait: cancelled".into());
        let mut subscription = None;
        loop {
            if caller.cancel.is_cancelled() {
                return cancelled();
            }
            let mut result = self.board_read(topic, super::board::ReadPosts::After(after), false, caller);
            let KjResult::Ok { message, data: Some(data), .. } = &mut result else {
                return result;
            };
            let Some(document) = data["document_id"].as_str().and_then(|id| ContextId::parse(id).ok()) else {
                return KjResult::Err("kj wait: board read returned no document id".into());
            };
            if let Some((pinned, _)) = &subscription && *pinned != document {
                return KjResult::Err("kj wait: topic reference changed while waiting".into());
            }
            let Some(posts) = data.get("posts").and_then(|p| p.as_array()) else {
                return KjResult::Err("kj wait: board read returned no post list".into());
            };
            let cursor = posts.last().and_then(|p| p.get("number")).and_then(|n| n.as_u64()).unwrap_or(after as u64);
            let found = !posts.is_empty();
            let Some(deadline) = schedule.next(tokio::time::Instant::now()).filter(|_| !found) else {
                let reason = if found { "posts" } else { "timeout" };
                data["cursor"] = cursor.into();
                data["reason"] = reason.into();
                message.push_str(&format!("\n[{}; cursor {}]", reason, cursor));
                if reason == "timeout" {
                    message.push_str("\nTimeout reached.");
                }
                return result;
            };
            // A closed receiver stays ready. Disable it and reread just this
            // topic every two seconds, never past the next scheduled check.
            let deadline = if closed {
                deadline.min(tokio::time::Instant::now() + std::time::Duration::from_secs(2))
            } else {
                deadline
            };
            // Resolve with the reader first, then read again after subscribing to
            // close the gap. A flow overflow needs the same subscribe/read order.
            let Some((_, sub)) = &mut subscription else {
                subscription = Some((document, subscribe(document)));
                continue;
            };
            tokio::select! {
                biased;
                _ = caller.cancel.cancelled() => return cancelled(),
                _ = tokio::time::sleep_until(deadline) => continue,
                event = sub.recv_event(), if !closed => match event {
                    Some(FlowRecv::Message(_)) => {},
                    Some(FlowRecv::Terminated(_)) => *sub = subscribe(document),
                    None => closed = true,
                },
            }
        }
    }
}
