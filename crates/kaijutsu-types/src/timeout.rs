//! Kernel-wide and client-side timeout policies.
//!
//! Ordering invariants (inner deadline < outer budget, closest-to-caller hop
//! fires first) are enforced by unit tests in this module.

use std::time::Duration;

use serde::{Deserialize, Serialize};

/// Reference timeout tiers and external host ceilings.
pub mod tiers {
    use std::time::Duration;

    /// Liveness probe only.
    pub const PROBE: Duration = Duration::from_millis(200);
    /// Single round trip without disk/upstream work.
    pub const HANDSHAKE: Duration = Duration::from_secs(5);
    /// Single call doing real work.
    pub const REQUEST: Duration = Duration::from_secs(30);
    /// Long-running job (e.g. LLM streaming).
    pub const WORK: Duration = Duration::from_secs(300);
    /// Interactive work (e.g. builds/tests).
    pub const INTERACTIVE: Duration = Duration::from_secs(1800);

    /// External constraint: Claude Code hook timeout.
    pub const CC_HOOK_DEADLINE: Duration = Duration::from_secs(5);
    /// External constraint: Codex `SessionEnd` maximum hook timeout.
    pub const CODEX_SESSION_END_DEADLINE: Duration = Duration::from_secs(3);
    /// Tightest host hook ceiling; all hook budgets nest under this.
    pub const HOST_HOOK_DEADLINE: Duration = CODEX_SESSION_END_DEADLINE;

    /// Listener budget on the hook critical path (under [`HOOK_CLIENT`] so we
    /// degrade cleanly with a permissive response before the host kills the hook).
    pub const HOOK_PATH: Duration = Duration::from_millis(2500);
    /// Hook client total deadline (between [`HOOK_PATH`] and [`HOST_HOOK_DEADLINE`]).
    pub const HOOK_CLIENT: Duration = Duration::from_millis(2800);
}

/// Three-hop audio-node request ladder (kernel → server bridge → daemon):
/// closest-to-caller hop fires first so a stalled daemon is reported cleanly
/// rather than racing the kernel timeout.
pub mod audio_node {
    use std::time::Duration;

    /// The daemon waits for its local handler to pick up and reply.
    pub const CLIENT_DISPATCH: Duration = Duration::from_secs(15);
    /// Server forwards the request to the daemon's `AudioNodeCommands`.
    pub const SERVER_FORWARD: Duration = Duration::from_secs(20);
    /// Kernel waits for the full round trip.
    pub const KERNEL_WAIT: Duration = Duration::from_secs(30);
}

/// Four-hop gate ladder (`run_gate` < broker < client RPC) so the innermost
/// hop times out first and preserves the ask id in the error message.
pub mod gate {
    use std::time::Duration;

    /// Headroom between adjacent hops for recording terminal ledger state.
    pub const MARGIN: Duration = Duration::from_secs(15);
    /// Outermost client RPC deadline for tool calls that may hit the gate.
    pub const CLIENT_CALL: Duration = Duration::from_secs(330);
    /// Broker `call_tool` cap for gate-capable instances (`CLIENT_CALL - MARGIN`).
    pub const BROKER_CALL: Duration = Duration::from_secs(CLIENT_CALL.as_secs() - MARGIN.as_secs());
    /// Ceiling on `gate_wait_timeout` (`BROKER_CALL - MARGIN`).
    pub const MAX_KERNEL_WAIT: Duration = Duration::from_secs(BROKER_CALL.as_secs() - MARGIN.as_secs());
}

/// Kernel-wide timeout policy for kaish, LLM, and MCP execution paths.
/// Wire/persisted form uses milliseconds (`kaijutsu.capnp`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TimeoutPolicy {
    /// Default per-request watchdog for `EmbeddedKaish`.
    pub kaish_request_timeout: Duration,
    /// Per-script limit for rc lifecycle `.kai` scripts (exit 124 on elapse).
    pub rc_script_timeout: Duration,
    /// Per-call limit for `HookBody::Kaish`.
    pub hook_body_timeout: Duration,
    /// Per-context init script limit.
    pub init_script_timeout: Duration,
    /// Total wall-clock limit per LLM stream (overridable per backend).
    pub llm_request_timeout: Duration,
    /// Max gap between successive LLM stream chunks (overridable per backend).
    pub llm_idle_timeout: Duration,
    /// External MCP server spawn, handshake, and initial `list_tools` limit.
    pub mcp_connect_timeout: Duration,
    /// Default foreground shell command limit when `timeout_ms` is omitted.
    pub shell_command_default: Duration,
    /// Maximum `timeout_ms` a shell call may request.
    pub shell_command_max: Duration,
    /// Default `InstancePolicy::call_timeout` for newly registered MCP servers.
    pub mcp_call_timeout_default: Duration,
    /// Operator-configured gate wait before an unanswered ask expires.
    /// Read via [`Self::effective_gate_wait`] so it stays clamped under [`gate::MAX_KERNEL_WAIT`].
    pub gate_wait_timeout: Duration,
}

impl TimeoutPolicy {
    /// Gate wait clamped under [`gate::MAX_KERNEL_WAIT`] so the [`gate`] ladder holds.
    pub fn effective_gate_wait(&self) -> Duration {
        self.gate_wait_timeout.min(gate::MAX_KERNEL_WAIT)
    }
}

impl Default for TimeoutPolicy {
    fn default() -> Self {
        Self {
            // Backstop above `shell_command_max` so commands hit their own limit first.
            kaish_request_timeout: Duration::from_secs(3600 + 60),
            rc_script_timeout: Duration::from_secs(30),
            hook_body_timeout: Duration::from_secs(15),
            init_script_timeout: Duration::from_secs(10),
            llm_request_timeout: Duration::from_secs(300),
            llm_idle_timeout: Duration::from_secs(120),
            mcp_connect_timeout: Duration::from_secs(10),
            mcp_call_timeout_default: Duration::from_secs(120),
            shell_command_default: Duration::from_secs(600),
            shell_command_max: Duration::from_secs(3600),
            gate_wait_timeout: Duration::from_secs(300),
        }
    }
}

/// Client-side SSH, reconnect FSM, liveness, RPC, and audio-node dispatch timeouts.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TransportTimeouts {
    /// SSH inactivity timeout; russh closes the session if idle this long.
    pub ssh_inactivity_timeout: Duration,
    /// Interval between SSH keep-alive probes.
    pub ssh_keepalive_interval: Duration,
    /// Missed SSH keep-alive probes before teardown.
    pub ssh_keepalive_max: usize,

    // Reconnect FSM connect-phase budgets
    pub ssh_dial_timeout: Duration,
    pub rpc_bind_kernel_timeout: Duration,
    pub rpc_join_context_timeout: Duration,
    pub subscribe_timeout: Duration,
    /// Safety net >= sum of the four connect-phase budgets above.
    pub connect_total_budget: Duration,

    // Liveness pinger
    pub ping_interval: Duration,
    pub ping_timeout: Duration,

    /// Default per-RPC call deadline (triggers `CallError::Timeout` without dropping the connection).
    pub rpc_call_timeout: Duration,

    // Reconnect backoff
    pub backoff_base: Duration,
    pub backoff_max: Duration,

    /// Daemon hop of [`audio_node`] (waits for the local handler's reply).
    pub audio_node_dispatch: Duration,
}

impl TransportTimeouts {
    pub const DEFAULT: Self = Self {
        ssh_inactivity_timeout: Duration::from_secs(300),
        ssh_keepalive_interval: Duration::from_secs(30),
        ssh_keepalive_max: 3,
        ssh_dial_timeout: Duration::from_secs(5),
        rpc_bind_kernel_timeout: Duration::from_secs(5),
        rpc_join_context_timeout: Duration::from_secs(5),
        subscribe_timeout: Duration::from_secs(5),
        connect_total_budget: Duration::from_secs(25),
        ping_interval: Duration::from_secs(30),
        ping_timeout: Duration::from_secs(5),
        rpc_call_timeout: Duration::from_secs(30),
        backoff_base: Duration::from_secs(1),
        backoff_max: Duration::from_secs(30),
        audio_node_dispatch: audio_node::CLIENT_DISPATCH,
    };
}

impl Default for TransportTimeouts {
    fn default() -> Self {
        Self::DEFAULT
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_are_sane() {
        let p = TimeoutPolicy::default();
        assert!(p.init_script_timeout < p.rc_script_timeout);
        assert!(p.hook_body_timeout < p.rc_script_timeout);
        assert!(p.llm_idle_timeout < p.llm_request_timeout);
        assert!(p.mcp_connect_timeout < p.mcp_call_timeout_default);
    }

    /// The tier ladder must stay ordered, or "declare a tier" stops meaning
    /// anything — a knob could claim `handshake` while outlasting `request`.
    #[test]
    fn tiers_are_ordered() {
        use tiers::*;
        assert!(PROBE < HANDSHAKE);
        assert!(HANDSHAKE < REQUEST);
        assert!(REQUEST < WORK);
        assert!(WORK < INTERACTIVE);
    }

    /// The audio-node ladder's whole point: the hop closest to the caller fires
    /// first, so the caller reports a clean failure instead of racing the
    /// kernel's timeout. This previously held by luck across three hardcoded
    /// constants in three crates, with two doc comments already drifted off
    /// the real values.
    #[test]
    fn audio_node_ladder_fires_caller_first() {
        assert!(
            audio_node::CLIENT_DISPATCH < audio_node::SERVER_FORWARD,
            "client must give up before the server does, or the client races \
             the server's timeout and reports the wrong cause"
        );
        assert!(
            audio_node::SERVER_FORWARD < audio_node::KERNEL_WAIT,
            "server must give up before the kernel does, for the same reason"
        );
    }

    /// Anything on the Claude Code hook critical path has to finish inside
    /// CC's own 5s hook timeout — a bound we do not own. A `request`-tier
    /// deadline is NOT safe there, and this pins the trap: the gap is what
    /// makes hook-path work need its own budget rather than the default.
    #[test]
    fn request_tier_does_not_fit_the_cc_hook_deadline() {
        assert!(
            tiers::REQUEST > tiers::CC_HOOK_DEADLINE,
            "if these ever cross, the hook-path carve-out below is obsolete \
             and this test should be replaced, not deleted"
        );
        assert!(
            tiers::HANDSHAKE <= tiers::CC_HOOK_DEADLINE,
            "handshake tier is the largest that may sit on the hook path"
        );
    }

    /// The hook ladder: the listener's budget plus one ping round fits the
    /// client's deadline, and the client's fits the tightest host ceiling,
    /// each with a probe of headroom so the inner hop answers first. Same
    /// caller-fires-first rule as the peer ladder, against external hosts
    /// whose deadlines we do not control.
    #[test]
    fn hook_ladder_nests_under_every_host_deadline() {
        assert!(
            tiers::HOOK_PATH + tiers::PROBE <= tiers::HOOK_CLIENT,
            "client deadline {:?} leaves no room for a ping plus the listener's {:?}",
            tiers::HOOK_CLIENT,
            tiers::HOOK_PATH
        );
        for host in [tiers::CC_HOOK_DEADLINE, tiers::CODEX_SESSION_END_DEADLINE] {
            assert!(tiers::HOST_HOOK_DEADLINE <= host, "{host:?} is tighter than HOST_HOOK_DEADLINE");
            assert!(
                tiers::HOOK_CLIENT + tiers::PROBE <= host,
                "client deadline {:?} is too close to the host's {host:?}",
                tiers::HOOK_CLIENT
            );
        }
    }

    /// The gate ladder's whole point: the hop closest to the caller fires
    /// first, so the client reports the gate's own honest reason instead of
    /// racing a broker or kernel timeout that knows nothing about it. This
    /// previously held — barely — across four independently-tuned numbers
    /// in three crates, and the outermost of them (`RPC_CALL_TIMEOUT`, 30s)
    /// was actually the SHORTEST, so it fired first and destroyed the
    /// message. One source, one test, ordering enforced rather than hoped.
    #[test]
    fn gate_ladder_fires_caller_first() {
        assert!(
            gate::MAX_KERNEL_WAIT < gate::BROKER_CALL,
            "the gate must give up before the broker cancels the call, or its \
             reason is lost to a generic broker timeout"
        );
        assert!(
            gate::BROKER_CALL < gate::CLIENT_CALL,
            "the broker must give up before the client does, for the same reason"
        );
        assert_eq!(gate::BROKER_CALL, gate::CLIENT_CALL - gate::MARGIN);
        assert_eq!(gate::MAX_KERNEL_WAIT, gate::BROKER_CALL - gate::MARGIN);
    }

    /// The shipped default and the ladder ceiling must not drift apart
    /// silently — if `TimeoutPolicy::default()` ever moved past
    /// `gate::MAX_KERNEL_WAIT`, `effective_gate_wait()` would silently start
    /// clamping the DEFAULT, and the doc claiming "300s by default" would be
    /// describing a value nobody actually gets.
    #[test]
    fn default_gate_wait_matches_the_ladder_ceiling() {
        assert_eq!(
            TimeoutPolicy::default().gate_wait_timeout,
            gate::MAX_KERNEL_WAIT
        );
    }

    /// `effective_gate_wait()` is the one clamp site: a configured value
    /// past the ceiling gets capped, and a smaller one passes through
    /// unchanged (an operator legitimately shortening the wait must not be
    /// silently overridden upward).
    #[test]
    fn effective_gate_wait_clamps_only_above_the_ceiling() {
        let too_large = TimeoutPolicy {
            gate_wait_timeout: gate::MAX_KERNEL_WAIT + Duration::from_secs(600),
            ..TimeoutPolicy::default()
        };
        assert_eq!(too_large.effective_gate_wait(), gate::MAX_KERNEL_WAIT);

        let smaller = TimeoutPolicy {
            gate_wait_timeout: Duration::from_secs(30),
            ..TimeoutPolicy::default()
        };
        assert_eq!(smaller.effective_gate_wait(), Duration::from_secs(30));
    }

    /// If the margin were ever tuned to zero, every assertion above would
    /// still pass on `<` alone while the ladder lost all usable headroom —
    /// this pins the margin itself so a retune can't silently hollow it out.
    #[test]
    fn gate_margin_is_not_a_no_op() {
        assert!(
            gate::MARGIN > Duration::ZERO,
            "if this fails the margin became a no-op and the ladder stopped \
             testing anything — it would still be \"ordered\" with zero \
             usable headroom between hops"
        );
    }

    #[test]
    fn json_roundtrip() {
        let p = TimeoutPolicy::default();
        let j = serde_json::to_string(&p).unwrap();
        let back: TimeoutPolicy = serde_json::from_str(&j).unwrap();
        assert_eq!(p, back);
    }

    #[test]
    fn cbor_roundtrip() {
        let p = TimeoutPolicy::default();
        let bytes = crate::codec::encode(&p).unwrap();
        let back: TimeoutPolicy = crate::codec::decode(&bytes).unwrap();
        assert_eq!(p, back);
    }

    /// Fields whose doc comments claim the handshake tier by value. If one
    /// of these drifts off `tiers::HANDSHAKE` the doc comment silently
    /// starts lying about which bucket the timeout belongs to — the same
    /// failure mode the tier ladder exists to catch.
    #[test]
    fn transport_handshake_tier_fields_match_the_handshake_tier() {
        let t = TransportTimeouts::default();
        assert_eq!(t.ssh_dial_timeout, tiers::HANDSHAKE);
        assert_eq!(t.rpc_bind_kernel_timeout, tiers::HANDSHAKE);
        assert_eq!(t.rpc_join_context_timeout, tiers::HANDSHAKE);
        assert_eq!(t.subscribe_timeout, tiers::HANDSHAKE);
        assert_eq!(t.ping_timeout, tiers::HANDSHAKE);
    }

    /// `rpc_call_timeout`'s doc claims the request tier ("a single call
    /// that may do real work") almost verbatim from [`tiers::REQUEST`]'s
    /// own doc. Pin the value so the claim stays true.
    #[test]
    fn transport_rpc_call_timeout_matches_the_request_tier() {
        assert_eq!(TransportTimeouts::default().rpc_call_timeout, tiers::REQUEST);
    }

    /// `TransportTimeouts::DEFAULT` must reproduce every value
    /// `kaijutsu-client::constants` hardcoded before this struct existed —
    /// that crate's `pub const`s now derive from these defaults, so a
    /// silent change here would silently change client transport behavior
    /// with no diff at any call site to review.
    #[test]
    fn transport_defaults_match_the_values_client_constants_used_to_hardcode() {
        let t = TransportTimeouts::default();
        assert_eq!(t.ssh_inactivity_timeout, Duration::from_secs(300));
        assert_eq!(t.ssh_keepalive_interval, Duration::from_secs(30));
        assert_eq!(t.ssh_keepalive_max, 3);
        assert_eq!(t.ssh_dial_timeout, Duration::from_secs(5));
        assert_eq!(t.rpc_bind_kernel_timeout, Duration::from_secs(5));
        assert_eq!(t.rpc_join_context_timeout, Duration::from_secs(5));
        assert_eq!(t.subscribe_timeout, Duration::from_secs(5));
        assert_eq!(t.connect_total_budget, Duration::from_secs(25));
        assert_eq!(t.ping_interval, Duration::from_secs(30));
        assert_eq!(t.ping_timeout, Duration::from_secs(5));
        assert_eq!(t.rpc_call_timeout, Duration::from_secs(30));
        assert_eq!(t.backoff_base, Duration::from_secs(1));
        assert_eq!(t.backoff_max, Duration::from_secs(30));
        assert_eq!(t.audio_node_dispatch, Duration::from_secs(15));
    }

    #[test]
    fn transport_json_roundtrip() {
        let t = TransportTimeouts::default();
        let j = serde_json::to_string(&t).unwrap();
        let back: TransportTimeouts = serde_json::from_str(&j).unwrap();
        assert_eq!(t, back);
    }

    #[test]
    fn transport_cbor_roundtrip() {
        let t = TransportTimeouts::default();
        let bytes = crate::codec::encode(&t).unwrap();
        let back: TransportTimeouts = crate::codec::decode(&bytes).unwrap();
        assert_eq!(t, back);
    }
}
