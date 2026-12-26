//! Durable identity is separate from the currently connected SSH channel.
use std::{collections::HashMap, time::Duration};
use kaijutsu_types::kaishd::Hello;
use tokio::sync::{mpsc, oneshot};

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Binding {
    pub provider: String,
    pub workspace: String,
    pub generation: String,
    pub fingerprint: String,
}

pub struct Probe {
    pub command: String,
    pub reply: oneshot::Sender<Result<String, String>>,
}

#[derive(Default)]
pub struct Registry {
    sessions: parking_lot::Mutex<HashMap<String, (Binding, mpsc::Sender<Probe>)>>,
}

impl Registry {
    pub fn register(&self, fingerprint: String, hello: Hello) -> Result<(Binding, mpsc::Receiver<Probe>), String> {
        let label = |s: &str| !s.is_empty() && s.len() <= 128 && s.bytes().all(|b| b.is_ascii_alphanumeric() || b"_-".contains(&b));
        if hello.version != 1 || fingerprint.is_empty() || hello.provider != fingerprint
            || !label(&hello.workspace) || !label(&hello.generation) {
            return Err("invalid execution identity, workspace or protocol".into());
        }
        let binding = Binding { provider: hello.provider, fingerprint, workspace: hello.workspace, generation: hello.generation };
        let mut sessions = self.sessions.lock();
        if sessions.get(&binding.provider).is_some_and(|(_, tx)| !tx.is_closed()) {
            return Err("execution provider already connected".into());
        }
        let (tx, rx) = mpsc::channel(8);
        sessions.insert(binding.provider.clone(), (binding.clone(), tx));
        Ok((binding, rx))
    }

    pub fn resolve(&self, provider: &str, workspace: &str) -> Result<Binding, String> {
        self.sessions.lock().get(provider)
            .filter(|(b, tx)| b.workspace == workspace && !tx.is_closed())
            .map(|(b, _)| b.clone()).ok_or_else(|| "execution environment unavailable".into())
    }

    pub fn available(&self, binding: &Binding) -> bool {
        self.resolve(&binding.provider, &binding.workspace).as_ref().ok() == Some(binding)
    }

    pub async fn run(&self, binding: &Binding, command: &str) -> Result<String, String> {
        if !matches!(command, "pwd" | "cat .kaishd-sentinel" | "git rev-parse HEAD") {
            return Err("unsupported execution probe".into());
        }
        let tx = self.sessions.lock().get(&binding.provider)
            .filter(|(b, _)| b == binding).map(|(_, tx)| tx.clone())
            .ok_or("stale execution binding")?;
        let (reply, rx) = oneshot::channel();
        tx.try_send(Probe { command: command.into(), reply }).map_err(|_| "execution provider unavailable or busy")?;
        let result = tokio::time::timeout(Duration::from_secs(10), rx).await
            .map_err(|_| "execution probe timed out")?.map_err(|_| "execution provider disconnected")?;
        if !self.sessions.lock().get(&binding.provider).is_some_and(|(_, current)| current.same_channel(&tx)) {
            return Err("stale execution reply".into());
        }
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn kaishd_pins_identity_and_generation_without_fallback() {
        let r = Registry::default();
        let hello = |g: &str| Hello { version: 1, provider: "key".into(), workspace: "repo".into(), generation: g.into() };
        assert!(r.register("other".into(), hello("one")).is_err());
        let (binding, mut jobs) = r.register("key".into(), hello("one")).unwrap();
        assert!(r.register("key".into(), hello("two")).is_err());
        assert!(r.run(&binding, "pwd; pwd").await.is_err());
        assert!(jobs.try_recv().is_err());
        let (result, ()) = tokio::join!(r.run(&binding, "pwd"), async {
            jobs.recv().await.unwrap().reply.send(Ok("/work/project".into())).unwrap();
        });
        assert_eq!(result.unwrap(), "/work/project");
        drop(jobs);
        assert!(!r.available(&binding));
        let (_, mut next) = r.register("key".into(), hello("two")).unwrap();
        assert!(r.run(&binding, "pwd").await.is_err());
        assert!(next.try_recv().is_err());
    }

    fn connected() -> (Registry, Binding, mpsc::Receiver<Probe>) {
        let r = Registry::default();
        let (binding, jobs) = r.register("key".into(), hello("one")).unwrap();
        (r, binding, jobs)
    }

    fn hello(generation: &str) -> Hello {
        Hello { version: 1, provider: "key".into(), workspace: "repo".into(), generation: generation.into() }
    }

    #[tokio::test(start_paused = true)]
    async fn an_unanswered_probe_times_out() {
        let (r, binding, mut jobs) = connected();
        let started = tokio::time::Instant::now();
        // The provider takes the probe and keeps its reply channel open.
        let (result, _held) = tokio::join!(
            tokio::time::timeout(Duration::from_secs(60), r.run(&binding, "pwd")),
            async { jobs.recv().await.unwrap() },
        );
        assert_eq!(result.expect("the probe ends on its own"), Err("execution probe timed out".to_string()));
        assert_eq!(started.elapsed().as_secs(), 10);
    }

    #[tokio::test]
    async fn a_probe_dropped_without_a_reply_reads_as_disconnected() {
        let (r, binding, mut jobs) = connected();
        let (result, ()) = tokio::join!(r.run(&binding, "pwd"), async {
            drop(jobs.recv().await.unwrap().reply);
        });
        assert_eq!(result, Err("execution provider disconnected".to_string()));
    }

    /// The reply of a generation that has since been replaced answers nothing.
    #[tokio::test]
    async fn a_reply_from_a_replaced_generation_is_refused() {
        let (r, binding, mut jobs) = connected();
        let (result, ()) = tokio::join!(r.run(&binding, "pwd"), async {
            let probe = jobs.recv().await.unwrap();
            drop(jobs);
            r.register("key".into(), hello("two")).unwrap();
            probe.reply.send(Ok("/work/old".into())).unwrap();
        });
        assert_eq!(result, Err("stale execution reply".to_string()));
    }
}
