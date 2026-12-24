//! Canonical VFS path constants, builders, and component-boundary predicates
//! for `/config/*`, `/run/*`, `/v/*`, and `/r`.

/// Parent of configuration trees (no backend of its own; `/config/rc`,
/// `/config/kernel`, `/config/client`, `/config/midi`, `/config/skills` are
/// siblings).
pub const CONFIG_NAMESPACE_ROOT: &str = "/config";

/// Root of the rc lifecycle-script tree (`/config/rc/<rc_dir>/<verb>/[S]XX-name.{kai,md}`).
pub const RC_ROOT: &str = "/config/rc";

/// Default rc directory for a root character (`docs/character.md`).
pub const PERSON_RC_DIR: &str = "person";

/// Root of the kernel-global config tree (`/config/kernel/<name>`).
pub const CONFIG_ROOT: &str = "/config/kernel";

/// Root of the per-client config tree (`/config/client/default/<name>` or `<client_id>/<name>`).
pub const CLIENT_ROOT: &str = "/config/client";

/// Root of the MIDI device profile tree (`/config/midi/devices/<name>`).
pub const MIDI_ROOT: &str = "/config/midi";

/// Root of the Markdown skill catalog tree (`/config/skills/<slug>/SKILL.md`).
pub const SKILLS_ROOT: &str = "/config/skills";

/// All configuration trees in mount-declaration order.
pub const CONFIG_TREES: [&str; 5] = [RC_ROOT, CONFIG_ROOT, CLIENT_ROOT, MIDI_ROOT, SKILLS_ROOT];

/// Single path component naming a config tree (`/config/rc` → `rc`), or `None`.
pub fn config_tree_name(tree_root: &str) -> Option<&'static str> {
    CONFIG_TREES
        .into_iter()
        .find(|t| *t == tree_root)
        .and_then(|t| t.strip_prefix(&format!("{CONFIG_NAMESPACE_ROOT}/")))
}

/// Root of the kernel's ephemeral runtime state tree (not persisted across restarts).
pub const RUN_ROOT: &str = "/run";

/// Root of the sink-fed MIDI presence store (`/run/midi/<device>`).
pub const MIDI_RUN_ROOT: &str = "/run/midi";

/// Root of the sink-fed audio inventory store (`/run/audio/<node-dir>/inventory.json`).
pub const AUDIO_RUN_ROOT: &str = "/run/audio";

/// Root of the ephemeral live roster view (`/run/roster/index`).
pub const ROSTER_RUN_ROOT: &str = "/run/roster";

/// Root of the read-only price tables as CSV (`/run/prices/current.csv`, `history.csv`).
pub const PRICES_RUN_ROOT: &str = "/run/prices";

/// Root of the read-only content-addressed object pool (`/v/cas/<shard>/<hash>`).
pub const CAS_ROOT: &str = "/v/cas";

/// Root of the conversation-document view mount.
pub const DOCS_ROOT: &str = "/v/docs";

/// Root of the read-only dirty-file-buffer swap mount (`/v/swap/<kernel_id>/...`).
pub const SWAP_ROOT: &str = "/v/swap";

/// Root of the client-shares namespace (`/r/<client-id>/<share-name>/...` plus `/r/index`).
pub const R_ROOT: &str = "/r";

/// Top-level trees served by the kernel (excluded from user read-write mounts and recursive walks).
pub const KERNEL_ROOTS: [&str; 5] = [CONFIG_NAMESPACE_ROOT, RUN_ROOT, "/v", R_ROOT, "/dev"];

// Builders

/// The directory an rc directory's scripts for `verb` live in:
/// `/config/rc/<dir>/<verb>`.
pub fn rc_dir(dir: &str, verb: &str) -> String {
    format!("{RC_ROOT}/{dir}/{verb}")
}

/// One rc script's canonical path: `/config/rc/<dir>/<verb>/<name>`.
/// `name` is the full filename (`[S]XX-name.{kai,md}`).
pub fn rc_script_path(dir: &str, verb: &str, name: &str) -> String {
    format!("{}/{name}", rc_dir(dir, verb))
}

/// One kernel-global config file's canonical path: `/config/kernel/<name>`.
pub fn config_path(name: &str) -> String {
    format!("{CONFIG_ROOT}/{name}")
}

/// The directory name holding the shared client default, as opposed to one
/// client's override. A real path segment so a client id can never collide
/// with a config filename.
pub const CLIENT_DEFAULT_DIR: &str = "default";

/// One client config file's canonical path. `client_id = None` is the shared
/// default (`/config/client/default/<name>`); `Some(id)` is that client's
/// override (`/config/client/<id>/<name>`).
///
/// Both forms are `<root>/<segment>/<name>`. The shared default used to sit at
/// `<root>/<name>`, which made a segment after the root a filename OR a client
/// id depending on which happened to be there — survivable on kernel
/// documents, a collision waiting to happen on a real filesystem.
pub fn client_config_path(client_id: Option<&str>, name: &str) -> String {
    match client_id {
        Some(id) => format!("{CLIENT_ROOT}/{id}/{name}"),
        None => format!("{CLIENT_ROOT}/{CLIENT_DEFAULT_DIR}/{name}"),
    }
}

/// One MIDI device profile's canonical path: `/config/midi/devices/<name>`.
pub fn midi_device_path(name: &str) -> String {
    format!("{MIDI_ROOT}/devices/{name}")
}

/// One device's presence record path: `/run/midi/<device>`. The leaf name is
/// the same `<device>` key as [`midi_device_path`] — presence is keyed by
/// profile name, so `/config/midi/devices/<name>` and `/run/midi/<name>` are the
/// durable and ephemeral halves of one device.
pub fn midi_presence_path(device: &str) -> String {
    format!("{MIDI_RUN_ROOT}/{device}")
}

/// `/run/audio`'s node-directory encoding: a peer nick such as
/// `"audio/moltar"` with every `/` replaced by `-`, giving `"audio-moltar"`.
/// The nick's own `audio/` prefix already makes the directory name
/// self-describing; this is the one place the encoding is defined, so a
/// daemon's own node-directory name and a reader's lookup can never drift
/// apart.
pub fn audio_node_dir(nick: &str) -> String {
    nick.replace('/', "-")
}

/// A live client's root under `/r`: `/r/<client_id>`.
pub fn r_client_path(client_id: &str) -> String {
    format!("{R_ROOT}/{client_id}")
}

/// One share's canonical path: `/r/<client_id>/<share>`.
pub fn r_share_path(client_id: &str, share: &str) -> String {
    format!("{R_ROOT}/{client_id}/{share}")
}

// Predicates

/// True if `path` is `root` itself or a component child (`root/`).
fn is_or_under(path: &str, root: &str) -> bool {
    path == root || (path.starts_with(root) && path.as_bytes().get(root.len()) == Some(&b'/'))
}

/// The kernel root (see [`KERNEL_ROOTS`]) that `path` is or is under.
pub fn kernel_root_of(path: &str) -> Option<&'static str> {
    KERNEL_ROOTS.into_iter().find(|root| is_or_under(path, root))
}

/// True if `path` is under the rc tree (`/config/rc`).
pub fn is_rc_path(path: &str) -> bool {
    is_or_under(path, RC_ROOT)
}

/// True if `path` is under the kernel-global config tree (`/config/kernel`).
pub fn is_config_path(path: &str) -> bool {
    is_or_under(path, CONFIG_ROOT)
}

/// True if `path` is under the per-client config tree (`/config/client`).
pub fn is_client_path(path: &str) -> bool {
    is_or_under(path, CLIENT_ROOT)
}

/// True if `path` is under the MIDI device profile tree (`/config/midi`).
pub fn is_midi_path(path: &str) -> bool {
    is_or_under(path, MIDI_ROOT)
}

/// True if `path` is under the Markdown skill catalog tree (`/config/skills`).
pub fn is_skills_path(path: &str) -> bool {
    is_or_under(path, SKILLS_ROOT)
}

/// True if `path` is under one of the five `/config/*` `LocalBackend` trees
/// (which carry a `FileDocumentCache` shadow that writers must invalidate).
pub fn is_config_doc_root(path: &str) -> bool {
    is_rc_path(path) || is_config_path(path) || is_client_path(path) || is_midi_path(path) || is_skills_path(path)
}

/// True if `path` is under `/run/midi` (ephemeral; disjoint from [`is_midi_path`]).
pub fn is_midi_run_path(path: &str) -> bool {
    is_or_under(path, MIDI_RUN_ROOT)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn kernel_root_of_names_the_tree_a_path_is_in() {
        assert_eq!(kernel_root_of("/v/cas/ab/cdef"), Some("/v"));
        assert_eq!(kernel_root_of("/config"), Some("/config"));
        assert_eq!(kernel_root_of("/run/midi/x"), Some("/run"));
        assert_eq!(kernel_root_of("/r/laptop/src"), Some("/r"));
        assert_eq!(kernel_root_of("/dev/null"), Some("/dev"));
        assert_eq!(kernel_root_of("/configuration"), None);
        assert_eq!(kernel_root_of("/app"), None);
        assert_eq!(kernel_root_of("/tmp"), None);
        assert_eq!(kernel_root_of("/"), None);
    }

    #[test]
    fn rc_builders_join_components() {
        assert_eq!(rc_dir("coder", "create"), "/config/rc/coder/create");
        assert_eq!(
            rc_script_path("coder", "create", "S00-stance.kai"),
            "/config/rc/coder/create/S00-stance.kai"
        );
    }

    #[test]
    fn config_builder_joins_the_flat_namespace() {
        assert_eq!(config_path("theme.toml"), "/config/kernel/theme.toml");
    }

    #[test]
    fn client_config_builder_covers_shared_and_override() {
        // Both forms are `<root>/<segment>/<name>`: the shared default gets a
        // real `default/` segment so a client id can never be mistaken for a
        // filename, or a filename for a client id.
        assert_eq!(
            client_config_path(None, "metronome.toml"),
            "/config/client/default/metronome.toml"
        );
        assert_eq!(
            client_config_path(Some("abc-123"), "metronome.toml"),
            "/config/client/abc-123/metronome.toml"
        );
        assert_eq!(
            client_config_path(None, "metronome.toml").matches('/').count(),
            client_config_path(Some("abc-123"), "metronome.toml").matches('/').count(),
            "shared and override must sit at the same depth, or a segment is ambiguous"
        );
    }

    #[test]
    fn r_builders_join_components() {
        assert_eq!(r_client_path("c-123"), "/r/c-123");
        assert_eq!(r_share_path("c-123", "downloads"), "/r/c-123/downloads");
    }

    #[test]
    fn midi_builder_joins_the_devices_namespace() {
        assert_eq!(
            midi_device_path("minibrute"),
            "/config/midi/devices/minibrute"
        );
    }

    #[test]
    fn midi_presence_builder_joins_the_run_namespace() {
        assert_eq!(midi_presence_path("keystep-pro"), "/run/midi/keystep-pro");
        // The durable and ephemeral halves share the device key, not the tree.
        assert_eq!(
            midi_presence_path("minibrute")
                .rsplit('/')
                .next()
                .unwrap(),
            midi_device_path("minibrute").rsplit('/').next().unwrap()
        );
    }

    #[test]
    fn predicates_match_root_and_children_only() {
        assert!(is_rc_path("/config/rc"));
        assert!(is_rc_path("/config/rc/coder/create/S00-stance.md"));
        assert!(!is_rc_path("/config/rcfoo"));
        assert!(!is_rc_path("/config"));
        assert!(!is_rc_path("/etc/rc"), "the host's /etc is not ours any more");

        assert!(is_config_path("/config/kernel"));
        assert!(is_config_path("/config/kernel/theme.toml"));
        assert!(!is_config_path("/config/kernelish"));

        assert!(is_client_path("/config/client"));
        assert!(is_client_path("/config/client/default/metronome.toml"));
        assert!(is_client_path("/config/client/abc-123/metronome.toml"));
        assert!(!is_client_path("/config/clientele"));

        assert!(is_midi_path("/config/midi"));
        assert!(is_midi_path("/config/midi/devices/minibrute"));
        assert!(!is_midi_path("/config/midifoo"));

        assert!(is_skills_path("/config/skills"));
        assert!(is_skills_path("/config/skills/review-by-counterexample/SKILL.md"));
        assert!(!is_skills_path("/config/skillsfoo"));

        // The five are SIBLINGS, never nested: a root that contained the
        // others would make every predicate below it true. This is why the
        // kernel-global tree is `/config/kernel` and not `/config` itself.
        for path in [RC_ROOT, CONFIG_ROOT, CLIENT_ROOT, MIDI_ROOT, SKILLS_ROOT] {
            let others = [RC_ROOT, CONFIG_ROOT, CLIENT_ROOT, MIDI_ROOT, SKILLS_ROOT]
                .into_iter()
                .filter(|r| *r != path)
                .filter(|r| is_or_under(path, r))
                .collect::<Vec<_>>();
            assert!(others.is_empty(), "{path} must not sit under {others:?}");
        }

        assert!(is_midi_run_path("/run/midi"));
        assert!(is_midi_run_path("/run/midi/keystep-pro"));
        assert!(!is_midi_run_path("/run/midifoo"));
        assert!(!is_midi_run_path("/run"));
    }

    /// The durable profile tree and the ephemeral presence store never claim
    /// each other's paths — a `/run/midi` record must not read as config.
    #[test]
    fn presence_store_and_profile_tree_are_disjoint() {
        assert!(!is_midi_path(MIDI_RUN_ROOT));
        assert!(!is_midi_run_path(MIDI_ROOT));
        assert!(!is_config_path(MIDI_RUN_ROOT));
        assert!(!is_rc_path(MIDI_RUN_ROOT));
    }

    /// The rc/config/client/midi trees never falsely overlap each other, even
    /// though they share the `/etc` parent and near-identical names.
    #[test]
    fn trees_do_not_cross_match() {
        assert!(!is_rc_path(CONFIG_ROOT));
        assert!(!is_config_path(RC_ROOT));
        assert!(!is_client_path(CONFIG_ROOT));
        assert!(!is_config_path(CLIENT_ROOT));
        assert!(!is_midi_path(RC_ROOT));
        assert!(!is_midi_path(CONFIG_ROOT));
        assert!(!is_midi_path(CLIENT_ROOT));
        assert!(!is_rc_path(MIDI_ROOT));
        assert!(!is_config_path(MIDI_ROOT));

        assert!(!is_skills_path(RC_ROOT));
        assert!(!is_skills_path(CONFIG_ROOT));
        assert!(!is_skills_path(CLIENT_ROOT));
        assert!(!is_skills_path(MIDI_ROOT));
        assert!(!is_rc_path(SKILLS_ROOT));
        assert!(!is_config_path(SKILLS_ROOT));
        assert!(!is_client_path(SKILLS_ROOT));
        assert!(!is_midi_path(SKILLS_ROOT));
    }

    /// `is_config_doc_root` enumerates the five `/config/*` trees with `FileDocumentCache` shadows.
    #[test]
    fn is_config_doc_root_covers_exactly_the_five_config_trees() {
        for root in [RC_ROOT, CONFIG_ROOT, CLIENT_ROOT, MIDI_ROOT, SKILLS_ROOT] {
            assert!(is_config_doc_root(root), "{root} must be a config root");
        }
        assert!(is_config_doc_root("/config/rc/coder/create/S00.kai"));
        assert!(is_config_doc_root("/config/kernel/theme.toml"));
        assert!(is_config_doc_root("/config/client/default/metronome.toml"));
        assert!(is_config_doc_root("/config/midi/devices/minibrute"));
        assert!(is_config_doc_root("/config/skills/review-by-counterexample/SKILL.md"));
        // The namespace parent has no backend and is not itself a root.
        assert!(!is_config_doc_root(CONFIG_NAMESPACE_ROOT));
        assert!(!is_config_doc_root("/etc"));
        assert!(!is_config_doc_root("/etc/passwd"));
        assert!(!is_config_doc_root(MIDI_RUN_ROOT), "the ephemeral presence tree is not a doc root");
        assert!(!is_config_doc_root("/home/atobey/src/kaijutsu/notes.md"));
    }
}
