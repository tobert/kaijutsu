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
    /// The `optional` entries as listed. Switching one on needs an exact match.
    pub optional: Vec<crate::mcp::Capability>,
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

/// Why an authority file did not parse. `Display` is safe to show a `kj`
/// caller: it names the table and position, never the file's text. `detail`
/// carries the full parser message and is for logs only.
#[derive(Debug, Clone)]
pub struct AuthorityParseError {
    public: String,
    pub detail: String,
}

impl std::fmt::Display for AuthorityParseError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.public)
    }
}

/// 1-based line of byte offset `at` in `text`.
fn line_of(text: &str, at: usize) -> usize {
    text.as_bytes()[..at.min(text.len())].iter().filter(|b| **b == b'\n').count() + 1
}

/// Parse an authority file. Every entry must parse as a `kj binding allow`
/// capability; anything unknown refuses the whole file.
pub fn parse(text: &str) -> Result<AuthorityFile, AuthorityParseError> {
    let raw: RawFile = toml::from_str(text).map_err(|e| AuthorityParseError {
        public: match e.span() {
            Some(span) => format!("authority file: not valid at line {}", line_of(text, span.start)),
            None => "authority file: not valid".to_string(),
        },
        detail: format!("authority file: {e}"),
    })?;
    if raw.version != 1 {
        return Err(AuthorityParseError {
            public: "authority file: version is not supported; expected 1".to_string(),
            detail: format!("authority file: version {} is not supported; expected 1", raw.version),
        });
    }
    let placement = |name: &str, raw: Option<RawPlacement>| -> Result<Option<PlacementAuthority>, AuthorityParseError> {
        let Some(raw) = raw else { return Ok(None) };
        let mut grants = ContextToolBinding::new();
        let mut ceiling = ContextToolBinding::new();
        let mut optional_entries = Vec::new();
        for (list_name, list, optional) in [("grants", &raw.grants, false), ("optional", &raw.optional, true)] {
            for (index, entry) in list.iter().enumerate() {
                let cap = crate::kj::binding::parse_capability(entry).map_err(|e| AuthorityParseError {
                    public: format!(
                        "authority file: [{name}] {list_name} entry {} is not a recognised capability",
                        index + 1
                    ),
                    detail: format!("authority file: [{name}] {list_name} entry {} '{entry}': {e}", index + 1),
                })?;
                if !optional {
                    grants.grant(cap.clone());
                } else {
                    optional_entries.push(cap.clone());
                }
                ceiling.grant(cap);
            }
        }
        Ok(Some(PlacementAuthority { grants, ceiling, optional: optional_entries }))
    };
    Ok(AuthorityFile { native: placement("native", raw.native)?, client: placement("client", raw.client)? })
}

fn valid_character_path(character: &str) -> bool {
    !character.contains('\\') && character.split('/').all(|seg| !matches!(seg, "" | "." | ".."))
}

/// Open `<root>/<character>/<file>` (`authority.toml` or `config-writes.toml`)
/// without following a symlink at any component below `root`: each directory is opened with `O_NOFOLLOW` relative
/// to its parent's descriptor, so nothing can be swapped in between a check and
/// the read. `Ok(None)` only when a component is absent. A link, or a non-file
/// where the file belongs, is an error: a path a context could have steered
/// outside the rc tree must never be loaded.
fn open_beneath(root: &Path, character: &str, file: &str) -> Result<Option<std::fs::File>, String> {
    use rustix::fs::{FileType, Mode, OFlags, fstat, open, openat};
    use rustix::io::Errno;

    let denied = |component: &str, errno: Errno| match errno {
        Errno::NOENT => None,
        Errno::LOOP => Some(format!("'{component}' is a symlink; authority files are never read through links")),
        // `O_DIRECTORY|O_NOFOLLOW` on a link reports ENOTDIR.
        Errno::NOTDIR => Some(format!("'{component}' is not a real directory (a symlink is never followed)")),
        e => Some(format!("'{component}': {}", std::io::Error::from(e))),
    };
    let dir_flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    let mut dir = match open(root, OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC, Mode::empty()) {
        Ok(fd) => fd,
        Err(Errno::NOENT) => return Ok(None),
        Err(e) => return Err(format!("the rc root: {}", std::io::Error::from(e))),
    };
    for segment in character.split('/') {
        dir = match openat(&dir, segment, dir_flags, Mode::empty()) {
            Ok(fd) => fd,
            Err(e) => return denied(segment, e).map_or(Ok(None), Err),
        };
    }
    // A host that folds case would open `Authority.toml` for the exact name
    // below, so any other spelling makes the directory unusable.
    let mut exact = 0;
    for entry in rustix::fs::Dir::read_from(&dir).map_err(|e| format!("listing the directory: {}", std::io::Error::from(e)))? {
        let entry = entry.map_err(|e| format!("listing the directory: {}", std::io::Error::from(e)))?;
        let name = entry.file_name().to_bytes();
        if name.eq_ignore_ascii_case(file.as_bytes()) {
            if name != file.as_bytes() {
                return Err(format!("the directory holds a case variant of {file}"));
            }
            exact += 1;
        }
    }
    if exact > 1 {
        return Err(format!("the directory holds more than one {file}"));
    }
    let fd = match openat(&dir, file, OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC, Mode::empty()) {
        Ok(fd) => fd,
        Err(e) => return denied(file, e).map_or(Ok(None), Err),
    };
    let stat = fstat(&fd).map_err(|e| format!("{file}: {}", std::io::Error::from(e)))?;
    if FileType::from_raw_mode(stat.st_mode) != FileType::RegularFile {
        return Err(format!("{file} is not a regular file"));
    }
    Ok(Some(std::fs::File::from(fd)))
}

fn read_beneath(root: &Path, character: &str, file: &str) -> Result<Option<Vec<u8>>, String> {
    use std::io::Read;
    let Some(mut handle) = open_beneath(root, character, file)? else { return Ok(None) };
    let mut bytes = Vec::new();
    handle.read_to_end(&mut bytes).map_err(|e| format!("{file}: {e}"))?;
    Ok(Some(bytes))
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

/// Why [`AuthorityService::load_observed`] gave no file.
#[derive(Debug)]
enum ObservedError {
    /// The file is missing its directory, unreadable, not UTF-8, or does not parse.
    Unusable(String),
    /// The file changed and the database could not clear what it no longer allows.
    PruneFailed(String),
}

impl std::fmt::Display for ObservedError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ObservedError::Unusable(e) | ObservedError::PruneFailed(e) => f.write_str(e),
        }
    }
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
        let weak = Arc::downgrade(&mounts);
        Self::new(move || {
            weak.upgrade()?
                .resolve_real_path_sync(Path::new(kaijutsu_types::paths::RC_ROOT))
        })
    }

    fn rc_root(&self) -> Option<&Path> {
        if let Some(root) = self.root.get() {
            return Some(root);
        }
        let resolved = (self.resolver)()?;
        Some(self.root.get_or_init(|| resolved))
    }

    /// Check presence without reading the file or consuming a change that the
    /// next authority check must observe to prune stale grants.
    pub(crate) fn file_present(&self, character: &str) -> Result<bool, String> {
        if !valid_character_path(character) { return Ok(false); }
        let Some(root) = self.rc_root() else { return Ok(false) };
        Ok(open_beneath(root, character, AUTHORITY_FILE)?.is_some())
    }

    /// The character's current authority file: `None` when absent or when the
    /// name cannot map to a file (an empty, `.` or `..` segment, or a
    /// backslash), `Err` for an unreadable file or a parse error. A name's
    /// `/`-separated segments are nested directories (`audio/host`).
    pub fn load(&self, character: &str) -> Result<Option<Arc<AuthorityFile>>, String> {
        Ok(self.load_tracked(character)?.map(|(file, _, _)| file))
    }

    /// The `/config` paths a person granted `character` in its host-only
    /// `rc/<character>/config-writes.toml`, read fresh on each call. Empty
    /// when the file is absent. `Err` names the file when it is unreadable,
    /// does not parse, or the name maps to no file. Reading it converts
    /// nothing: it is separate from `authority.toml` and its latch.
    pub fn load_config_writes(&self, character: &str) -> Result<Vec<PathBuf>, String> {
        use crate::vfs::CONFIG_WRITES_FILE;
        let shown = format!("rc/{character}/{CONFIG_WRITES_FILE}");
        if !valid_character_path(character) {
            return Err(format!("{shown}: the character name maps to no file"));
        }
        let root = self.rc_root().ok_or_else(|| format!("{shown}: the rc root has no host directory"))?;
        let bytes = match read_beneath(root, character, CONFIG_WRITES_FILE) {
            Ok(Some(bytes)) => bytes,
            Ok(None) => return Ok(Vec::new()),
            Err(e) => return Err(format!("{shown}: {e}")),
        };
        let text = std::str::from_utf8(&bytes).map_err(|e| format!("{shown}: {e}"))?;
        crate::vfs::config_writes::parse_grants(text).map_err(|e| format!("{shown}: {e}"))
    }

    /// [`Self::load`] that also reports whether the bytes differ from the
    /// cache (the first load counts) and the cache key.
    fn load_tracked(&self, character: &str) -> Result<Option<(Arc<AuthorityFile>, bool, PathBuf)>, String> {
        if !valid_character_path(character) {
            return Ok(None);
        }
        let root = self.rc_root().ok_or_else(|| "the rc root has no host directory".to_string())?;
        let mut path = root.to_path_buf();
        path.extend(character.split('/'));
        path.push(AUTHORITY_FILE);
        // Callers see the rc-relative name; the host path stays in the log.
        let shown = format!("rc/{character}/{AUTHORITY_FILE}");
        let bytes = match read_beneath(root, character, AUTHORITY_FILE) {
            Ok(Some(bytes)) => bytes,
            Ok(None) => {
                self.forget(&path);
                return Ok(None);
            }
            Err(e) => {
                tracing::error!(path = %path.display(), error = %e, "authority file path refused");
                return Err(format!("{shown}: {e}"));
            }
        };
        let mut cache = self.cache.lock().unwrap_or_else(|p| p.into_inner());
        if let Some((cached, file)) = cache.get(&path)
            && *cached == bytes
        {
            return Ok(Some((file.clone(), false, path)));
        }
        let text = std::str::from_utf8(&bytes).map_err(|e| {
            tracing::warn!(path = %path.display(), error = %e, "authority file is not UTF-8");
            format!("{shown}: {e}")
        })?;
        let file = Arc::new(parse(text).map_err(|e| {
            tracing::warn!(path = %path.display(), detail = %e.detail, "authority file does not parse");
            format!("{shown}: {e}")
        })?);
        cache.insert(path.clone(), (bytes, file.clone()));
        Ok(Some((file, true, path)))
    }

    /// [`Self::load`] for `character`, acting on a change it observes: when
    /// the bytes differ from the cache (or the cache is empty), delete the
    /// activations the new file no longer lists under `optional`. A prune the
    /// database cannot do now (an open transaction) or fails forgets the
    /// cache entry, so the next check sees the change again.
    fn load_observed(&self, db: &KernelDb, character: PrincipalId, name: &str) -> Result<Option<Arc<AuthorityFile>>, ObservedError> {
        let Some((file, changed, path)) = self.load_tracked(name).map_err(ObservedError::Unusable)? else { return Ok(None) };
        if changed {
            let pruned = db.prune_stale_activations(character, &file).and_then(|done| {
                if done { db.prune_removed_grants(character, &file) } else { Ok(false) }
            });
            match pruned {
                Ok(true) => {}
                Ok(false) => self.forget(&path),
                Err(e) => {
                    self.forget(&path);
                    return Err(ObservedError::PruneFailed(format!(
                        "rc/{name}/{AUTHORITY_FILE}: stale activations or removed grants could not be cleared: {e}"
                    )));
                }
            }
        }
        Ok(Some(file))
    }

    /// Read `character`'s file as a transaction must: it was settled before
    /// the transaction opened, so the bytes must equal what that read saw. A
    /// change here cannot be pruned (both prunes need autocommit), so the
    /// cache entry is forgotten, the next check observes it, and the
    /// transaction is refused.
    fn load_settled(&self, name: &str) -> Result<Option<Arc<AuthorityFile>>, String> {
        let Some((file, changed, path)) = self.load_tracked(name)? else { return Ok(None) };
        if changed {
            self.forget(&path);
            return Err(format!(
                "rc/{name}/{AUTHORITY_FILE} changed after it was settled; call `settle_authority` before opening the transaction"
            ));
        }
        Ok(Some(file))
    }

    /// Observe a character's file outside any transaction, so a change is
    /// pruned where the prunes can run, and record the one-way latch if the
    /// file exists (or is unusable). An unusable file is not an error here:
    /// the placement check refuses it, naming the file.
    pub fn observe(&self, db: &KernelDb, character: PrincipalId) -> Result<(), String> {
        if self.rc_root().is_none() {
            return Ok(());
        }
        let Some(sheet) = db.get_character(character).map_err(|e| e.to_string())? else { return Ok(()) };
        match self.load_observed(db, character, &sheet.name) {
            Ok(Some(_)) => {
                let _ = db.latch_character_authority(character);
                Ok(())
            }
            Ok(None) => Ok(()),
            Err(ObservedError::PruneFailed(e)) => Err(e),
            Err(ObservedError::Unusable(_)) => {
                let _ = db.latch_character_authority(character);
                Ok(())
            }
        }
    }

    fn forget(&self, path: &Path) {
        self.cache.lock().unwrap_or_else(|p| p.into_inner()).remove(path);
    }

    /// What a context of `character` in `placement` is given and may hold.
    /// Every non-internal character is governed by its host-only
    /// `rc/<character>/authority.toml`; a missing table, missing file, or
    /// unusable file fails closed naming the character, placement, file, and
    /// `outcome`.
    pub fn placement_authority_with(
        &self,
        db: &KernelDb,
        character: PrincipalId,
        placement: ContextPlacement,
        outcome: &str,
    ) -> Result<PlacementAuthority, String> {
        if db.is_internal_actor(character).map_err(|e| e.to_string())? {
            let binding = crate::runtime::console_assist::assist_binding();
            return Ok(PlacementAuthority { grants: binding.clone(), ceiling: binding, optional: Vec::new() });
        }
        let sheet = db
            .get_character(character)
            .map_err(|e| e.to_string())?
            .ok_or_else(|| format!("character {} has no sheet", character.short()))?;
        let table = placement_table(placement);
        let refusal = |why: &str| {
            format!(
                "character '{name}' placement '{table}': {why} (rc/{name}/{AUTHORITY_FILE}); {outcome}. \
                 Write the [{table}] table in that file",
                name = sheet.name
            )
        };
        let loaded = if db.in_transaction_open() {
            self.load_settled(&sheet.name)
        } else {
            self.load_observed(db, character, &sheet.name).map_err(|e| e.to_string())
        };
        match loaded {
            Ok(Some(file)) => {
                if !db.in_transaction_open() {
                    let _ = db.latch_character_authority(character);
                }
                file.for_placement(placement)
                    .cloned()
                    .ok_or_else(|| refusal(&format!("the file has no [{table}] table")))
            }
            Ok(None) => Err(refusal("the authority file is missing")),
            Err(e) => {
                if !db.in_transaction_open() {
                    let _ = db.latch_character_authority(character);
                }
                Err(refusal(&format!("the authority file is unusable: {e}")))
            }
        }
    }

    /// The most `ctx` may hold. Returns `None` only when the context row is
    /// absent or has no performer. Any missing sheet, missing file, missing
    /// table, or read error fails closed with an empty ceiling.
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
        match db.is_internal_actor(performer) {
            Ok(true) => return Some(crate::runtime::console_assist::assist_binding()),
            Ok(false) => {}
            Err(e) => {
                tracing::error!(context = %ctx, error = %e, "authority: internal actor check failed; denying");
                return deny();
            }
        }
        let character = match db.get_character(performer) {
            Ok(Some(character)) => character,
            Ok(None) => {
                tracing::error!(context = %ctx, performer = %performer.short(), "authority: character sheet missing; denying");
                return deny();
            }
            Err(e) => {
                tracing::error!(context = %ctx, error = %e, "authority: character read failed; denying");
                return deny();
            }
        };
        let latch = || match db.latch_character_authority(performer) {
            Ok(()) => true,
            Err(e) => {
                tracing::error!(character = %character.name, error = %e, "authority: latch write failed");
                false
            }
        };
        if self.rc_root().is_none() {
            tracing::warn!(character = %character.name, "authority: the rc root cannot be resolved; denying");
            return deny();
        }
        match self.load_observed(db, performer, &character.name) {
            Ok(Some(file)) => {
                if !db.in_transaction_open() && !latch() {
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
            Ok(None) => {
                tracing::warn!(character = %character.name, "authority: missing rc/{}/{AUTHORITY_FILE}; denying", character.name);
                deny()
            }
            Err(e) => {
                if !db.in_transaction_open() {
                    latch();
                }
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
            ("version = 1\n[native]\ngrants = [\"\"]\n", "entry 1 ''"),
            ("version = 1\n[native]\ngrants = []\nextra = 1\n", "unknown field"),
            ("version = 1\n[hosted]\ngrants = []\n", "unknown field"),
            ("[native]\ngrants = []\n", "version"),
            ("version = 1\n[client]\noptional = [\"exec\"]\n", "grants"),
        ] {
            let err = parse(text).unwrap_err().detail;
            assert!(err.contains(needle), "{text:?}: {err}");
        }
    }

    const OK_FILE: &str = "version = 1\n[native]\ngrants = [\"drift\"]\n";

    fn planted() -> tempfile::TempDir {
        let out = tempfile::tempdir().unwrap();
        std::fs::write(out.path().join(AUTHORITY_FILE), OK_FILE).unwrap();
        out
    }

    #[test]
    fn load_reads_a_real_file_and_a_slashed_name() {
        let root = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(root.path().join("audio/host")).unwrap();
        std::fs::write(root.path().join("audio/host").join(AUTHORITY_FILE), OK_FILE).unwrap();
        let svc = AuthorityService::with_root(root.path());
        assert!(svc.load("audio/host").unwrap().is_some());
        assert!(svc.load("absent").unwrap().is_none());
    }

    /// Falsified by a load that follows a linked character directory.
    #[test]
    fn load_refuses_a_symlinked_character_directory() {
        let root = tempfile::tempdir().unwrap();
        let out = planted();
        std::os::unix::fs::symlink(out.path(), root.path().join("evil")).unwrap();
        std::fs::create_dir(root.path().join("audio")).unwrap();
        std::os::unix::fs::symlink(out.path(), root.path().join("audio/host")).unwrap();
        let svc = AuthorityService::with_root(root.path());
        for name in ["evil", "audio/host"] {
            let err = svc.load(name).unwrap_err();
            assert!(err.contains("symlink"), "{name}: {err}");
        }
        // a link in the middle of a slashed name
        std::os::unix::fs::symlink(out.path(), root.path().join("mid")).unwrap();
        std::fs::create_dir(out.path().join("host")).unwrap();
        std::fs::write(out.path().join("host").join(AUTHORITY_FILE), OK_FILE).unwrap();
        assert!(svc.load("mid/host").unwrap_err().contains("symlink"));
    }

    /// Falsified by a load that follows a linked authority file.
    #[test]
    fn load_refuses_a_symlinked_authority_file() {
        let root = tempfile::tempdir().unwrap();
        let out = planted();
        std::fs::create_dir(root.path().join("kohai")).unwrap();
        std::os::unix::fs::symlink(out.path().join(AUTHORITY_FILE), root.path().join("kohai").join(AUTHORITY_FILE))
            .unwrap();
        let svc = AuthorityService::with_root(root.path());
        assert!(svc.load("kohai").unwrap_err().contains("symlink"));
        // a directory where the file belongs is no file either
        std::fs::create_dir(root.path().join("dirchar")).unwrap();
        std::fs::create_dir(root.path().join("dirchar").join(AUTHORITY_FILE)).unwrap();
        assert!(svc.load("dirchar").is_err());
    }

    /// On a case-insensitive host `Authority.toml` opens as `authority.toml`,
    /// so any other spelling next to (or instead of) the real name is unusable.
    #[test]
    fn load_fails_closed_on_a_case_variant_of_the_file() {
        let root = tempfile::tempdir().unwrap();
        let svc = AuthorityService::with_root(root.path());
        for (name, variant) in [("only", "Authority.toml"), ("upper", "AUTHORITY.TOML")] {
            std::fs::create_dir(root.path().join(name)).unwrap();
            std::fs::write(root.path().join(name).join(variant), OK_FILE).unwrap();
            assert!(svc.load(name).is_err(), "{variant} alone must not load or read as absent");
        }
        std::fs::create_dir(root.path().join("both")).unwrap();
        std::fs::write(root.path().join("both").join(AUTHORITY_FILE), OK_FILE).unwrap();
        assert!(svc.load("both").unwrap().is_some(), "the exact name alone loads");
        std::fs::write(root.path().join("both").join("Authority.toml"), OK_FILE).unwrap();
        assert!(svc.load("both").is_err(), "an exact file plus a variant is refused");
    }

    /// The text reaches `kj` callers; the host path stays in the log.
    #[test]
    fn load_errors_do_not_name_the_host_path() {
        let root = tempfile::tempdir().unwrap();
        let needle = root.path().to_string_lossy().into_owned();
        let out = planted();
        std::fs::create_dir(root.path().join("bad")).unwrap();
        std::fs::write(root.path().join("bad").join(AUTHORITY_FILE), "version = 9\n").unwrap();
        std::fs::create_dir(root.path().join("binary")).unwrap();
        std::fs::write(root.path().join("binary").join(AUTHORITY_FILE), [0xff, 0xfe]).unwrap();
        std::os::unix::fs::symlink(out.path(), root.path().join("link")).unwrap();
        std::fs::create_dir(root.path().join("dirchar")).unwrap();
        std::fs::create_dir(root.path().join("dirchar").join(AUTHORITY_FILE)).unwrap();
        let svc = AuthorityService::with_root(root.path());
        for name in ["bad", "binary", "link", "dirchar"] {
            let err = svc.load(name).unwrap_err();
            assert!(!err.contains(&needle), "{name}: {err}");
            assert!(err.contains(&format!("rc/{name}/{AUTHORITY_FILE}")), "{name}: names the file: {err}");
        }
    }

    #[test]
    fn the_unsupported_version_message_omits_the_number() {
        let err = parse("version = 2\n").unwrap_err();
        assert_eq!(err.to_string(), "authority file: version is not supported; expected 1");
        assert!(err.detail.contains("version 2"));
    }

    /// The refusal text reaches `kj` callers; it names place and position, never content.
    #[test]
    fn parse_errors_do_not_echo_file_contents() {
        for text in [
            "version = 1\n[native]\ngrants = [\"SENTINEL-c0ffee:\"]\n",
            "version = 1\n[native]\ngrants = []\nSENTINEL-c0ffee = 1\n",
            "version = 1\n[SENTINEL-c0ffee\n",
            "version = \"SENTINEL-c0ffee\"\n",
        ] {
            let err = parse(text).unwrap_err();
            assert!(!err.to_string().contains("SENTINEL-c0ffee"), "{text:?}: {err}");
            assert!(err.detail.contains("SENTINEL-c0ffee"), "detail kept for logs: {text:?}: {}", err.detail);
        }
        let err = parse("version = 1\n[native]\ngrants = [\"ok\", \"SENTINEL-c0ffee:\"]\n").unwrap_err();
        assert!(err.to_string().contains("[native]") && err.to_string().contains("entry 2"), "{err}");
        assert!(err.detail.contains("SENTINEL-c0ffee"));
    }

    /// Deleting `authority.toml` clears its cache entry so restoring the
    /// exact same bytes triggers a refresh check (`changed == true`).
    #[test]
    fn deleting_then_restoring_identical_bytes_triggers_changed() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("kohai");
        std::fs::create_dir(&dir).unwrap();
        let path = dir.join(AUTHORITY_FILE);
        std::fs::write(&path, OK_FILE).unwrap();
        let svc = AuthorityService::with_root(root.path());
        assert!(svc.load_tracked("kohai").unwrap().unwrap().1, "first load is changed");
        assert!(!svc.load_tracked("kohai").unwrap().unwrap().1, "identical cached bytes are unchanged");
        std::fs::remove_file(&path).unwrap();
        assert!(svc.load_tracked("kohai").unwrap().is_none(), "deleted file reads as None");
        std::fs::write(&path, OK_FILE).unwrap();
        assert!(
            svc.load_tracked("kohai").unwrap().unwrap().1,
            "restoring identical bytes after deletion must trigger a refresh check"
        );
    }
}
