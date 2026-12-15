//! Character authority files (`docs/character-authority.md`).
//!
//! `<rc root>/<character>/authority.toml` names, per placement, the grants a
//! context of that character may hold. The kernel reads it from the host and
//! enforces it at every check; no context or `kj` verb reads or writes it.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};

use kaijutsu_types::{ContextId, PrincipalId};
use serde::Deserialize;

use crate::kernel_db::{ContextPlacement, KernelDb};
use crate::mcp::ContextToolBinding;

/// The file name, directly under the character's directory in the rc root.
pub const AUTHORITY_FILE: &str = "authority.toml";

/// The authority file's table name for a placement.
pub fn placement_table(placement: ContextPlacement) -> &'static str {
    match placement {
        ContextPlacement::Kernel => "native",
        ContextPlacement::Client => "client",
    }
}

/// One placement's grants, parsed into bindings.
#[derive(Debug, Clone)]
pub struct PlacementAuthority {
    /// What a new context of this placement is given.
    pub grants: ContextToolBinding,
    /// The most any context of this placement may hold: `grants` plus every
    /// `optional` entry. An optional entry still needs the operator to turn it
    /// on for one context.
    pub ceiling: ContextToolBinding,
}

/// A parsed authority file. A placement without a table is unsupported.
#[derive(Debug, Clone)]
pub struct AuthorityFile {
    pub native: Option<PlacementAuthority>,
    pub client: Option<PlacementAuthority>,
}

impl AuthorityFile {
    pub fn for_placement(&self, placement: ContextPlacement) -> Option<&PlacementAuthority> {
        match placement {
            ContextPlacement::Kernel => self.native.as_ref(),
            ContextPlacement::Client => self.client.as_ref(),
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawFile {
    version: u32,
    native: Option<RawPlacement>,
    client: Option<RawPlacement>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawPlacement {
    grants: Vec<String>,
    #[serde(default)]
    optional: Vec<String>,
}

/// Parse an authority file. Every entry must parse as a `kj binding allow`
/// capability; anything unknown refuses the whole file.
pub fn parse(text: &str) -> Result<AuthorityFile, String> {
    let raw: RawFile = toml::from_str(text).map_err(|e| format!("authority file: {e}"))?;
    if raw.version != 1 {
        return Err(format!("authority file: version {} is not supported; expected 1", raw.version));
    }
    let placement = |name: &str, raw: Option<RawPlacement>| -> Result<Option<PlacementAuthority>, String> {
        let Some(raw) = raw else { return Ok(None) };
        let mut grants = ContextToolBinding::new();
        let mut ceiling = ContextToolBinding::new();
        for (list, optional) in [(&raw.grants, false), (&raw.optional, true)] {
            for entry in list {
                let cap = crate::kj::binding::parse_capability(entry)
                    .map_err(|e| format!("authority file: [{name}] '{entry}': {e}"))?;
                if !optional {
                    grants.grant(cap.clone());
                }
                ceiling.grant(cap);
            }
        }
        Ok(Some(PlacementAuthority { grants, ceiling }))
    };
    Ok(AuthorityFile { native: placement("native", raw.native)?, client: placement("client", raw.client)? })
}

type RootResolver = Box<dyn Fn() -> Option<PathBuf> + Send + Sync>;

/// Reads authority files from the host and derives each context's ceiling.
///
/// Files are read on every call (they are tiny) and the cached parse is
/// reused only for identical bytes, so an edit takes effect at the next call
/// whatever its timestamp.
pub struct AuthorityService {
    resolver: RootResolver,
    /// The first successful resolution; the mount table cannot answer while
    /// it is write-locked, and the root does not move after startup.
    root: OnceLock<PathBuf>,
    cache: Mutex<HashMap<PathBuf, (Vec<u8>, Arc<AuthorityFile>)>>,
}

impl AuthorityService {
    pub fn new(resolver: impl Fn() -> Option<PathBuf> + Send + Sync + 'static) -> Self {
        Self { resolver: Box::new(resolver), root: OnceLock::new(), cache: Mutex::new(HashMap::new()) }
    }

    /// A service reading from a fixed host directory.
    pub fn with_root(root: impl Into<PathBuf>) -> Self {
        let root = root.into();
        Self::new(move || Some(root.clone()))
    }

    /// A service resolving the rc root through the kernel's mount table.
    pub fn from_mounts(mounts: Arc<crate::vfs::MountTable>) -> Self {
        Self::new(move || mounts.resolve_real_path_sync(Path::new(kaijutsu_types::paths::RC_ROOT)))
    }

    fn rc_root(&self) -> Option<&Path> {
        if let Some(root) = self.root.get() {
            return Some(root);
        }
        let resolved = (self.resolver)()?;
        Some(self.root.get_or_init(|| resolved))
    }

    /// The character's current authority file: `None` when absent or when the
    /// name cannot map to a file (an empty, `.` or `..` segment, or a
    /// backslash), `Err` for an unreadable file or a parse error. A name's
    /// `/`-separated segments are nested directories (`audio/host`).
    pub fn load(&self, character: &str) -> Result<Option<Arc<AuthorityFile>>, String> {
        if character.is_empty()
            || character.contains('\\')
            || character.split('/').any(|seg| seg.is_empty() || seg == "." || seg == "..")
        {
            return Ok(None);
        }
        let root = self.rc_root().ok_or_else(|| "the rc root has no host directory".to_string())?;
        let mut path = root.to_path_buf();
        path.extend(character.split('/'));
        path.push(AUTHORITY_FILE);
        let bytes = match std::fs::read(&path) {
            Ok(bytes) => bytes,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(format!("{}: {e}", path.display())),
        };
        let mut cache = self.cache.lock().unwrap_or_else(|p| p.into_inner());
        if let Some((cached, file)) = cache.get(&path)
            && *cached == bytes
        {
            return Ok(Some(file.clone()));
        }
        let text = std::str::from_utf8(&bytes).map_err(|e| format!("{}: {e}", path.display()))?;
        let file = Arc::new(parse(text).map_err(|e| format!("{}: {e}", path.display()))?);
        cache.insert(path, (bytes, file.clone()));
        Ok(Some(file))
    }

    /// Whether `character` is converted: it has an authority file, a
    /// malformed one included, or the kernel latched it. Loading a file
    /// latches. A character that does not exist is not converted.
    pub fn converted(&self, db: &KernelDb, character: PrincipalId) -> Result<bool, String> {
        let would = self.would_convert(db, character)?;
        if would && !db.character_authority_latched(character).map_err(|e| e.to_string())? {
            db.latch_character_authority(character).map_err(|e| e.to_string())?;
        }
        Ok(would)
    }

    /// [`Self::converted`] without writing the latch.
    pub fn would_convert(&self, db: &KernelDb, character: PrincipalId) -> Result<bool, String> {
        let Some(sheet) = db.get_character(character).map_err(|e| e.to_string())? else {
            return Ok(false);
        };
        if db.character_authority_latched(character).map_err(|e| e.to_string())? {
            return Ok(true);
        }
        if self.rc_root().is_none() {
            return Ok(false);
        }
        match self.load(&sheet.name) {
            Ok(None) => Ok(false),
            Ok(Some(_)) | Err(_) => Ok(true),
        }
    }

    /// What a context of `character` in `placement` is given and may hold:
    /// `Ok(None)` for a character that is not converted, `Err(reason)` for a
    /// converted one the kernel cannot place (no table, missing or malformed
    /// file). The reason names the character, the placement and the file.
    pub fn placement_authority(
        &self,
        db: &KernelDb,
        character: PrincipalId,
        placement: ContextPlacement,
    ) -> Result<Option<PlacementAuthority>, String> {
        if !self.converted(db, character)? {
            return Ok(None);
        }
        let sheet = db
            .get_character(character)
            .map_err(|e| e.to_string())?
            .ok_or_else(|| format!("character {} has no sheet", character.short()))?;
        let table = placement_table(placement);
        let refusal = |why: &str| {
            format!(
                "character '{name}' placement '{table}': {why} (rc/{name}/{AUTHORITY_FILE}); nothing was created. \
                 Write the [{table}] table in that file",
                name = sheet.name
            )
        };
        match self.load(&sheet.name) {
            Ok(Some(file)) => file
                .for_placement(placement)
                .cloned()
                .map(Some)
                .ok_or_else(|| refusal(&format!("the file has no [{table}] table"))),
            Ok(None) => Err(refusal("the authority file is missing")),
            Err(e) => Err(refusal(&format!("the authority file is unusable: {e}"))),
        }
    }

    /// The most `ctx` may hold, or `None` for a character with no authority
    /// file that was never latched. Any failure denies everything.
    pub fn ceiling_for(&self, db: &KernelDb, ctx: ContextId) -> Option<ContextToolBinding> {
        let deny = || Some(ContextToolBinding::new());
        let row = match db.get_context(ctx) {
            Ok(Some(row)) => row,
            Ok(None) => return None,
            Err(e) => {
                tracing::error!(context = %ctx, error = %e, "authority: context read failed; denying");
                return deny();
            }
        };
        let Some(performer) = row.performer else { return None };
        let character = match db.get_character(performer) {
            Ok(Some(character)) => character,
            Ok(None) => return None,
            Err(e) => {
                tracing::error!(context = %ctx, error = %e, "authority: character read failed; denying");
                return deny();
            }
        };
        let latched = match db.character_authority_latched(performer) {
            Ok(latched) => latched,
            Err(e) => {
                tracing::error!(character = %character.name, error = %e, "authority: latch read failed; denying");
                return deny();
            }
        };
        // The opt-in counts only once it is durable.
        let latch = || match db.latch_character_authority(performer) {
            Ok(()) => true,
            Err(e) => {
                tracing::error!(character = %character.name, error = %e, "authority: latch write failed");
                false
            }
        };
        if self.rc_root().is_none() {
            tracing::warn!(character = %character.name, "authority: the rc root cannot be resolved");
            return if latched { deny() } else { None };
        }
        match self.load(&character.name) {
            Ok(Some(file)) => {
                if !latched && !latch() {
                    return deny();
                }
                match db.context_placement(ctx) {
                    Ok(placement) => match file.for_placement(placement) {
                        Some(table) => match db.context_ceiling(ctx, table) {
                            Ok(ceiling) => Some(ceiling),
                            Err(e) => {
                                tracing::error!(context = %ctx, error = %e, "authority: activation read failed; denying");
                                deny()
                            }
                        },
                        None => deny(),
                    },
                    Err(e) => {
                        tracing::error!(context = %ctx, error = %e, "authority: placement read failed; denying");
                        deny()
                    }
                }
            }
            Ok(None) => if latched { deny() } else { None },
            Err(e) => {
                latch();
                tracing::error!(character = %character.name, error = %e, "authority file unusable; denying everything");
                deny()
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mcp::{Capability, InstanceId};

    const CLAUDE: &str = r#"
version = 1

[native]
grants = ["facade:shell", "drift"]
optional = ["exec"]

[client]
grants = ["*", "cc"]
"#;

    #[test]
    fn each_placement_parses_into_grants_and_a_ceiling() {
        let file = parse(CLAUDE).unwrap();
        let native = file.for_placement(ContextPlacement::Kernel).unwrap();
        assert!(native.grants.allows(&Capability::Facade("shell".into())));
        assert!(native.grants.allows(&Capability::Drift));
        assert!(!native.grants.allows(&Capability::Exec), "optional is not granted");
        assert!(native.ceiling.allows(&Capability::Exec), "optional is under the ceiling");
        assert!(!native.ceiling.allows(&Capability::Cc));

        let client = file.for_placement(ContextPlacement::Client).unwrap();
        assert!(client.grants.allows(&Capability::Cc));
        assert!(client.grants.allows(&Capability::Instance(InstanceId::new("builtin.file"))));
        assert!(!client.grants.allows(&Capability::Drive), "`*` implies no authority");
    }

    #[test]
    fn a_missing_table_leaves_that_placement_unsupported() {
        let file = parse("version = 1\n[native]\ngrants = []\n").unwrap();
        assert!(file.for_placement(ContextPlacement::Kernel).is_some());
        assert!(file.for_placement(ContextPlacement::Client).is_none());
    }

    #[test]
    fn anything_unknown_refuses_the_whole_file() {
        for (text, needle) in [
            ("version = 2\n", "version 2"),
            ("version = 1\n[native]\ngrants = [\"\"]\n", "[native] ''"),
            ("version = 1\n[native]\ngrants = []\nextra = 1\n", "unknown field"),
            ("version = 1\n[hosted]\ngrants = []\n", "unknown field"),
            ("[native]\ngrants = []\n", "version"),
            ("version = 1\n[client]\noptional = [\"exec\"]\n", "grants"),
        ] {
            let err = parse(text).unwrap_err();
            assert!(err.contains(needle), "{text:?}: {err}");
        }
    }
}
