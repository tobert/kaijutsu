//! Enum conversions. Every match is exhaustive in both directions, so a variant
//! added on one side and not the other fails to compile.

use crate::common_capnp as common;
use crate::control_capnp as control;
use crate::ui_capnp as wire;

macro_rules! wire_enum {
    ($mod:ident :: $domain:ident { $($variant:ident),+ $(,)? }) => {
        wire_enum!($mod :: $domain => kaijutsu_types::$domain { $($variant),+ });
    };
    ($mod:ident :: $name:ident => $domain:ty { $($variant:ident),+ }) => {
        impl From<$domain> for $mod::$name {
            fn from(value: $domain) -> Self {
                match value {
                    $(<$domain>::$variant => Self::$variant,)+
                }
            }
        }

        impl From<$mod::$name> for $domain {
            fn from(value: $mod::$name) -> Self {
                match value {
                    $($mod::$name::$variant => Self::$variant,)+
                }
            }
        }
    };
}

wire_enum!(wire::Role { User, Model, System, Tool, Asset });
wire_enum!(wire::Status { Pending, Running, Done, Error, Draft, Waiting });
wire_enum!(wire::BlockKind {
    Text, Thinking, ToolCall, ToolResult, Drift, File, Error, Notification, Resource, Trace, Task,
});
wire_enum!(wire::ToolKind { Shell, Mcp, Builtin, Hosted });
wire_enum!(wire::DriftKind { Push, Pull, Merge, Distill, Notification, Fork });
impl From<kaijutsu_types::BlockFlowKind> for wire::BlockFlowKind {
    fn from(value: kaijutsu_types::BlockFlowKind) -> Self {
        use kaijutsu_types::BlockFlowKind as K;
        match value {
            K::Inserted => Self::Inserted,
            K::Deleted => Self::Deleted,
            K::StatusChanged => Self::StatusChanged,
            K::CollapsedChanged => Self::CollapsedChanged,
            K::Moved => Self::Moved,
            K::OutputChanged => Self::OutputChanged,
            K::MetadataChanged => Self::MetadataChanged,
            K::ContextSwitched => Self::ContextSwitched,
            K::ExcludedChanged => Self::ExcludedChanged,
            K::RenderCue => Self::RenderCue,
            K::BeatSync => Self::BeatSync,
            K::TextReplaced => Self::TextReplaced,
            K::SpansChanged => Self::SpansChanged,
        }
    }
}

/// Convert a wire `BlockFlowKind` to the domain type.
pub fn parse_block_flow_kind(value: wire::BlockFlowKind) -> Option<kaijutsu_types::BlockFlowKind> {
    use kaijutsu_types::BlockFlowKind as K;
    Some(match value {
        wire::BlockFlowKind::Inserted => K::Inserted,
        wire::BlockFlowKind::Deleted => K::Deleted,
        wire::BlockFlowKind::StatusChanged => K::StatusChanged,
        wire::BlockFlowKind::CollapsedChanged => K::CollapsedChanged,
        wire::BlockFlowKind::Moved => K::Moved,
        wire::BlockFlowKind::OutputChanged => K::OutputChanged,
        wire::BlockFlowKind::MetadataChanged => K::MetadataChanged,
        wire::BlockFlowKind::ContextSwitched => K::ContextSwitched,
        wire::BlockFlowKind::ExcludedChanged => K::ExcludedChanged,
        wire::BlockFlowKind::RenderCue => K::RenderCue,
        wire::BlockFlowKind::BeatSync => K::BeatSync,
        wire::BlockFlowKind::TextReplaced => K::TextReplaced,
        wire::BlockFlowKind::SpansChanged => K::SpansChanged,
    })
}

impl From<wire::BlockFlowKind> for kaijutsu_types::BlockFlowKind {
    fn from(value: wire::BlockFlowKind) -> Self {
        parse_block_flow_kind(value).unwrap_or(Self::TextReplaced)
    }
}
wire_enum!(wire::ErrorCategory { Tool, Stream, Rpc, Render, Parse, Validation, Kernel, Context });
wire_enum!(wire::ErrorSeverity { Warning, Error, Fatal });
wire_enum!(wire::NotificationKind {
    ToolAdded, ToolRemoved, Log, PromptsChanged, Coalesced, ToolChanged, ToolLoaded,
});
wire_enum!(wire::LogLevel { Trace, Debug, Info, Warn, Error });
wire_enum!(common::RefusalKind {
    Denied, Pending, GateUnavailable, CapabilityDenied, FacadeDenied, LoadoutDenied,
});
wire_enum!(common::AskStatus { Pending, Claimed, Allowed, Denied, Expired, Abandoned });
wire_enum!(control::AskOrigin { Hook, HookResult, ShellGate, KjVerb, Drift, Refusal, Board });
wire_enum!(control::AskView { Queue, History });
wire_enum!(control::AskVerdict { Allow, Deny, PromptCancelled });
wire_enum!(control::RememberScope { Session, Always, Character });
wire_enum!(control::AskAnswerFailureKind { NotFound, NotReviewer, AlreadyAnswered, Archived, Refused });
wire_enum!(wire::SelectionShape => kaijutsu_types::editor::SelectionShape { Charwise, Linewise, Blockwise });
wire_enum!(wire::RegisterShape => kaijutsu_types::editor::RegisterShape { Charwise, Linewise, Blockwise });

/// A VFS verdict. The wire's `ok` is `None` here; read it before trusting the
/// rest of a reply.
pub fn parse_vfs_error_kind(kind: common::VfsErrorKind) -> Option<kaijutsu_types::VfsErrorKind> {
    use kaijutsu_types::VfsErrorKind as K;
    use common::VfsErrorKind as W;
    Some(match kind {
        W::Ok => return None,
        W::NotFound => K::NotFound,
        W::PermissionDenied => K::PermissionDenied,
        W::ReadOnly => K::ReadOnly,
        W::NotADirectory => K::NotADirectory,
        W::IsADirectory => K::IsADirectory,
        W::NotEmpty => K::NotEmpty,
        W::AlreadyExists => K::AlreadyExists,
        W::InvalidPath => K::InvalidPath,
        W::CrossDevice => K::CrossDevice,
        W::TooManySymlinks => K::TooManySymlinks,
        W::NameTooLong => K::NameTooLong,
        W::Disconnected => K::Disconnected,
        W::TimedOut => K::TimedOut,
        W::Io => K::Io,
    })
}

/// The wire value of a VFS refusal.
pub fn vfs_error_kind_to_wire(kind: kaijutsu_types::VfsErrorKind) -> common::VfsErrorKind {
    use kaijutsu_types::VfsErrorKind as K;
    use common::VfsErrorKind as W;
    match kind {
        K::NotFound => W::NotFound,
        K::PermissionDenied => W::PermissionDenied,
        K::ReadOnly => W::ReadOnly,
        K::NotADirectory => W::NotADirectory,
        K::IsADirectory => W::IsADirectory,
        K::NotEmpty => W::NotEmpty,
        K::AlreadyExists => W::AlreadyExists,
        K::InvalidPath => W::InvalidPath,
        K::CrossDevice => W::CrossDevice,
        K::TooManySymlinks => W::TooManySymlinks,
        K::NameTooLong => W::NameTooLong,
        K::Disconnected => W::Disconnected,
        K::TimedOut => W::TimedOut,
        K::Io => W::Io,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Walk every value the schema defines and take it through the domain type
    /// and back.
    fn covers<W, D>() -> usize
    where
        W: TryFrom<u16> + Copy + PartialEq + std::fmt::Debug + From<D>,
        D: From<W>,
    {
        let mut count = 0;
        for ordinal in 0u16.. {
            let Ok(value) = W::try_from(ordinal) else { break };
            assert_eq!(W::from(D::from(value)), value);
            count += 1;
        }
        count
    }

    #[test]
    fn every_wire_enumerant_survives_the_domain_type() {
        use kaijutsu_types as t;
        assert!(covers::<wire::Role, t::Role>() > 0);
        assert!(covers::<wire::Status, t::Status>() > 0);
        assert!(covers::<wire::BlockKind, t::BlockKind>() > 0);
        assert!(covers::<wire::ToolKind, t::ToolKind>() > 0);
        assert!(covers::<wire::DriftKind, t::DriftKind>() > 0);
        for ordinal in 0u16.. {
            let Ok(value) = wire::BlockFlowKind::try_from(ordinal) else { break };
            let kind = parse_block_flow_kind(value).expect("no retired ordinals in protocol v2");
            assert_eq!(wire::BlockFlowKind::from(kind), value);
        }
        assert!(covers::<wire::ErrorCategory, t::ErrorCategory>() > 0);
        assert!(covers::<wire::ErrorSeverity, t::ErrorSeverity>() > 0);
        assert!(covers::<wire::NotificationKind, t::NotificationKind>() > 0);
        assert!(covers::<wire::LogLevel, t::LogLevel>() > 0);
        assert!(covers::<common::RefusalKind, t::RefusalKind>() > 0);
        assert!(covers::<common::AskStatus, t::AskStatus>() > 0);
        assert!(covers::<control::AskOrigin, t::AskOrigin>() > 0);
        assert!(covers::<control::AskView, t::AskView>() > 0);
        assert!(covers::<control::AskVerdict, t::AskVerdict>() > 0);
        assert!(covers::<control::RememberScope, t::RememberScope>() > 0);
        assert!(covers::<control::AskAnswerFailureKind, t::AskAnswerFailureKind>() > 0);
        assert!(covers::<wire::SelectionShape, t::editor::SelectionShape>() > 0);
        assert!(covers::<wire::RegisterShape, t::editor::RegisterShape>() > 0);

        for ordinal in 0u16.. {
            let Ok(value) = common::VfsErrorKind::try_from(ordinal) else { break };
            match parse_vfs_error_kind(value) {
                None => assert_eq!(value, common::VfsErrorKind::Ok),
                Some(kind) => assert_eq!(vfs_error_kind_to_wire(kind), value),
            }
        }
    }
}
