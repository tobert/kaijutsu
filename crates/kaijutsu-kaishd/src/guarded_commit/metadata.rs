use kaijutsu_types::kaishd::CommitRequest;

use crate::mounts::Workspace;

use super::{GitAccount, Repo};

pub(super) async fn resolve(workspace: &Workspace, req: &CommitRequest, account: &GitAccount) -> Result<Repo, String> {
    if workspace.deny_git {
        return Err("Git is disabled on this provider".into());
    }
    if req.run.read_only {
        return Err("guarded commit requires a writable provider".into());
    }
    if req.run.stdin.is_some() {
        return Err("guarded commit does not accept stdin".into());
    }
    if req.run.background {
        return Err("guarded commit cannot run in background".into());
    }
    req.validate().map_err(|_| "invalid guarded commit input")?;
    if req.run.env.iter().any(|ev| ev.name.starts_with("GIT_")) {
        return Err("guarded commit does not accept Git environment overrides".into());
    }
    #[cfg(target_os = "linux")]
    { linux::resolve(workspace, req, account).await }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = account;
        Err("guarded commit workspace confinement unavailable".into())
    }
}

pub(super) fn check_hooks(repo: &Repo) -> Result<(), String> {
    #[cfg(target_os = "linux")]
    { linux::check_hooks(repo).map_err(str::to_owned) }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = repo;
        Err("guarded commit workspace confinement unavailable".into())
    }
}

#[cfg(target_os = "linux")]
mod linux {
    use std::collections::BTreeMap;
    use std::io::{ErrorKind, Read};
    use std::os::unix::fs::PermissionsExt;
    use std::path::{Component, Path, PathBuf};

    use gix_hash::{Kind, ObjectId};
    use kaijutsu_types::kaishd::{MAX_COMMIT_EMAIL_BYTES, MAX_COMMIT_REMOTES_BYTES};
    use kaish_kernel::KernelBackend;
    use kaish_tools_git::{Identity, ReadRepo};
    use kaish_types::MountInfo;

    use crate::workspace::Tree;

    use super::*;

    type Result<T> = std::result::Result<T, &'static str>;
    const MOUNT: &str = "repository paths must stay in one writable provider mount";
    const DIR: &str = "guarded commit directory is unavailable or unsupported";
    const LAYOUT: &str = "unsupported guarded commit repository layout";
    const CONFIG: &str = "repository config is unavailable, invalid, or unsupported";
    const ACCOUNT_CONFIG: &str = "provider account Git config is unavailable, invalid, or unsupported";
    const IDENTITY: &str = "guarded commit requires a valid Git identity (name and email)";
    const SIGNING: &str = "active or unverifiable Git signing prevents guarded commit";
    const REMOTE: &str = "repository remote destination is invalid or unsupported";
    const REF: &str = "repository HEAD or branch ref is invalid or unsupported";
    const HOOK: &str = "active or unverifiable Git hook prevents guarded commit";
    const OBJECTS: &str = "repository object storage is unavailable or unsupported";
    const POINTER_LIMIT: usize = 4096;
    const CONFIG_LIMIT: usize = 256 * 1024;
    const PACKED_REFS_LIMIT: usize = 8 * 1024 * 1024;
    const MAX_OBJECT_PATHS: usize = 262_144;

    struct Export {
        tree: Tree,
        mounts: Vec<MountInfo>,
    }

    impl Export {
        fn allows(&self, path: &Path) -> Result<()> {
            if !path.starts_with(self.tree.path())
                || self.mounts.iter().any(|m| m.path != self.tree.path()
                    && m.path.starts_with(self.tree.path()) && path.starts_with(&m.path))
            {
                return Err(MOUNT);
            }
            Ok(())
        }

        // Git plumbing below resolves paths on disk, outside the mount router.
        fn whole_subtree(&self, path: &Path) -> Result<()> {
            self.allows(path)?;
            if self.mounts.iter().any(|m| m.path != self.tree.path() && m.path.starts_with(path)) {
                return Err(MOUNT);
            }
            Ok(())
        }

        fn directory(&self, path: &Path, reason: &'static str) -> Result<()> {
            self.allows(path)?;
            open_dir(&self.tree, path, reason)
        }

        fn walk_dir(&self, base: &Path, path: &Path, reason: &'static str) -> Result<PathBuf> {
            let (mut at, suffix) = if path.is_absolute() {
                (self.tree.path().to_path_buf(), path.strip_prefix(self.tree.path()).map_err(|_| MOUNT)?)
            } else {
                (base.to_path_buf(), path)
            };
            for part in suffix.components() {
                match part {
                    Component::CurDir => continue,
                    Component::Normal(name) => at.push(name),
                    Component::ParentDir if at != self.tree.path() => { at.pop(); }
                    _ => return Err(MOUNT),
                }
                // Do not fold `alias/..` and silently skip the alias check.
                self.directory(&at, reason)?;
            }
            Ok(at)
        }
    }

    fn relative<'a>(tree: &Tree, path: &'a Path, reason: &'static str) -> Result<&'a str> {
        path.strip_prefix(tree.path()).ok().and_then(Path::to_str).ok_or(reason)
    }

    fn open_dir(tree: &Tree, path: &Path, reason: &'static str) -> Result<()> {
        tree.open_dir_ro(relative(tree, path, reason)?).map(|_| ()).map_err(|_| reason)
    }

    fn read_optional(tree: &Tree, path: &Path, limit: usize, reason: &'static str) -> Result<Option<Vec<u8>>> {
        let file = match tree.open_file_ro(relative(tree, path, reason)?) {
            Ok(file) => file,
            Err(err) if err.kind() == ErrorKind::NotFound => return Ok(None),
            Err(_) => return Err(reason),
        };
        let mut bytes = Vec::new();
        file.take(limit as u64 + 1).read_to_end(&mut bytes).map_err(|_| reason)?;
        if bytes.len() > limit {
            return Err(reason);
        }
        Ok(Some(bytes))
    }

    fn check_file_path(tree: &Tree, path: &Path, reason: &'static str) -> Result<()> {
        match tree.open_file_ro(relative(tree, path, reason)?) {
            Ok(_) => Ok(()),
            Err(err) if err.kind() == ErrorKind::NotFound => Ok(()),
            Err(_) => Err(reason),
        }
    }

    fn required_line<'a>(bytes: &'a [u8], reason: &'static str) -> Result<&'a str> {
        let text = std::str::from_utf8(bytes).map_err(|_| reason)?;
        let line = text.strip_suffix('\n').unwrap_or(text);
        let line = line.strip_suffix('\r').unwrap_or(line);
        if line.is_empty() || line.trim() != line || line.chars().any(char::is_control) {
            return Err(reason);
        }
        Ok(line)
    }

    fn absent(tree: &Tree, path: &Path, reason: &'static str) -> Result<()> {
        match tree.stat_rel(relative(tree, path, reason)?) {
            Err(err) if err.kind() == ErrorKind::NotFound => Ok(()),
            _ => Err(reason),
        }
    }

    fn locate(export: &Export, cwd: &Path) -> Result<(PathBuf, PathBuf, PathBuf)> {
        let tree = &export.tree;
        for root in cwd.ancestors() {
            let dot_git = root.join(".git");
            export.allows(&dot_git)?;
            let entry = match tree.stat_rel(relative(tree, &dot_git, LAYOUT)?) {
                Ok(entry) => entry,
                Err(err) if err.kind() == ErrorKind::NotFound => {
                    if root == tree.path() { break; }
                    continue;
                }
                Err(_) => return Err(LAYOUT),
            };
            export.whole_subtree(root)?;
            if entry.is_dir() {
                export.directory(&dot_git, LAYOUT)?;
                absent(tree, &dot_git.join("commondir"), LAYOUT)?;
                return Ok((root.to_path_buf(), dot_git.clone(), dot_git));
            }
            let pointer = read_optional(tree, &dot_git, POINTER_LIMIT, LAYOUT)?.ok_or(LAYOUT)?;
            let target = required_line(&pointer, LAYOUT)?.strip_prefix("gitdir: ").ok_or(LAYOUT)?;
            if target.is_empty() || target.trim() != target { return Err(LAYOUT); }
            let git_dir = export.walk_dir(root, Path::new(target), LAYOUT)?;
            export.whole_subtree(&git_dir)?;
            let pointer = read_optional(tree, &git_dir.join("commondir"), POINTER_LIMIT, LAYOUT)?.ok_or(LAYOUT)?;
            let common_dir = export.walk_dir(&git_dir, Path::new(required_line(&pointer, LAYOUT)?), LAYOUT)?;
            export.whole_subtree(&common_dir)?;
            if git_dir.parent() != Some(common_dir.join("worktrees").as_path()) {
                return Err(LAYOUT);
            }
            let pointer = read_optional(tree, &git_dir.join("gitdir"), POINTER_LIMIT, LAYOUT)?.ok_or(LAYOUT)?;
            let back = Path::new(required_line(&pointer, LAYOUT)?);
            if back.file_name().and_then(|s| s.to_str()) != Some(".git")
                || export.walk_dir(&git_dir, back.parent().ok_or(LAYOUT)?, LAYOUT)? != root
            {
                return Err(LAYOUT);
            }
            return Ok((root.to_path_buf(), git_dir, common_dir));
        }
        Err("no repository in the guarded commit directory")
    }

    pub(super) async fn resolve(workspace: &Workspace, req: &CommitRequest, account: &GitAccount) -> std::result::Result<Repo, String> {
        let initial = workspace.rel_to_abs(&req.run.cwd).map_err(|_| DIR)?;
        let mounts = workspace.backend(false).mounts();
        let dirs = req.dirs.clone();
        let account = account.clone();
        tokio::task::spawn_blocking(move || resolve_on_disk(initial, mounts, &dirs, account)).await
            .map_err(|_| LAYOUT)?.map_err(str::to_owned)
    }

    fn resolve_on_disk(initial: PathBuf, mounts: Vec<MountInfo>, dirs: &[String], account: GitAccount) -> Result<Repo> {
        let mount = mounts.iter().filter(|m| initial.starts_with(&m.path))
            .max_by_key(|m| m.path.components().count()).filter(|m| !m.read_only).ok_or(MOUNT)?;
        let export = Export { tree: Tree::open(&mount.path, true).map_err(|_| MOUNT)?, mounts };
        export.directory(&initial, DIR)?;
        let mut cwd = initial;
        for dir in dirs {
            cwd = export.walk_dir(&cwd, Path::new(dir), DIR)?;
        }
        let (root, git_dir, common_dir) = locate(&export, &cwd)?;
        let tree = &export.tree;
        let (identity, remotes) = effective_config(tree, &git_dir, &common_dir, &account)?;
        scan_hooks(tree, &common_dir)?;
        preflight_layout(tree, &git_dir, &common_dir)?;
        let (head_ref, old) = checked_head(tree, &git_dir, &common_dir)?;
        if let Some(id) = old.as_deref() {
            use gix_object::FindHeader as _;
            let odb = gix_odb::at(common_dir.join("objects")).map_err(|_| OBJECTS)?;
            let header = odb.try_header(&oid(id.as_bytes())?).map_err(|_| REF)?.ok_or(REF)?;
            // ReadRepo::head peels through objects. Confirm this is a bounded
            // commit first, not a tag chain or an arbitrarily large object.
            if header.kind != gix_object::Kind::Commit || header.size > 1024 * 1024 { return Err(REF); }
        }
        let discovered = ReadRepo::discover("guarded commit", &root, tree.path()).map_err(|_| LAYOUT)?;
        if discovered.is_bare() || discovered.root() != root.as_path() || discovered.git_dir() != git_dir.as_path() {
            return Err(LAYOUT);
        }
        let head = discovered.head().map_err(|_| REF)?;
        if head.detached != (head_ref == "HEAD") || head.oid != old
            || (!head.detached && head.branch.as_deref() != head_ref.strip_prefix("refs/heads/"))
        {
            return Err(REF);
        }
        Ok(Repo { cwd, root, git_dir, common_dir, head_ref, old, account,
            author: identity.clone(), committer: identity, remotes })
    }

    fn check_operation_state(tree: &Tree, git_dir: &Path) -> Result<()> {
        for marker in ["MERGE_HEAD", "CHERRY_PICK_HEAD", "REVERT_HEAD", "REBASE_HEAD", "rebase-merge", "rebase-apply", "sequencer", "BISECT_START"] {
            absent(tree, &git_dir.join(marker), "repository operation in progress prevents guarded commit")?;
        }
        Ok(())
    }

    fn preflight_layout(tree: &Tree, git_dir: &Path, common_dir: &Path) -> Result<()> {
        check_operation_state(tree, git_dir)?;
        for name in ["reftable", "shallow"] {
            absent(tree, &common_dir.join(name), LAYOUT)?;
        }
        // Some templates create empty legacy remote directories. A definition
        // inside either directory would not appear in the reviewed config.
        for name in ["remotes", "branches"] {
            let path = common_dir.join(name);
            let dir = match tree.open_dir_ro(relative(tree, &path, REMOTE)?) {
                Ok(dir) => dir,
                Err(err) if err.kind() == ErrorKind::NotFound => continue,
                Err(_) => return Err(REMOTE),
            };
            for entry in rustix::fs::Dir::read_from(&dir).map_err(|_| REMOTE)? {
                let entry = entry.map_err(|_| REMOTE)?;
                if !matches!(entry.file_name().to_bytes(), b"." | b"..") { return Err(REMOTE); }
            }
        }
        for path in ["index", "index.lock", "COMMIT_EDITMSG", "HEAD.lock", "logs/HEAD"] {
            check_file_path(tree, &git_dir.join(path), LAYOUT)?;
        }
        check_file_path(tree, &common_dir.join("packed-refs.lock"), REF)?;
        open_dir(tree, &common_dir.join("refs"), REF)?;
        for name in ["refs/heads", "refs/tags", "refs/remotes"] {
            let path = common_dir.join(name);
            match tree.open_dir_ro(relative(tree, &path, REF)?) {
                Ok(_) => (),
                Err(err) if err.kind() == ErrorKind::NotFound => (),
                Err(_) => return Err(REF),
            }
        }
        let objects = common_dir.join("objects");
        for name in ["info/alternates", "info/http-alternates"] {
            absent(tree, &objects.join(name), OBJECTS)?;
        }
        check_object_paths(tree, &objects, 0, &mut 0)
    }

    fn check_object_paths(tree: &Tree, at: &Path, depth: usize, seen: &mut usize) -> Result<()> {
        let dir = tree.open_dir_ro(relative(tree, at, OBJECTS)?).map_err(|_| OBJECTS)?;
        let entries = rustix::fs::Dir::read_from(&dir).map_err(|_| OBJECTS)?;
        for entry in entries {
            let entry = entry.map_err(|_| OBJECTS)?;
            let name = entry.file_name().to_str().map_err(|_| OBJECTS)?;
            if matches!(name, "." | "..") { continue; }
            *seen += 1;
            if *seen > MAX_OBJECT_PATHS { return Err(OBJECTS); }
            let path = at.join(name);
            let rel = relative(tree, &path, OBJECTS)?;
            if depth == 0 && (matches!(name, "info" | "pack") || (name.len() == 2 && name.bytes().all(|b| b.is_ascii_hexdigit()))) {
                check_object_paths(tree, &path, depth + 1, seen)?;
            } else {
                tree.open_file_ro(rel).map_err(|_| OBJECTS)?;
                if name.ends_with(".promisor") { return Err(OBJECTS); }
            }
        }
        Ok(())
    }

    fn oid(bytes: &[u8]) -> Result<ObjectId> {
        let id = ObjectId::from_hex(bytes).map_err(|_| REF)?;
        if bytes.len() != 40 || id.is_null() { return Err(REF); }
        Ok(id)
    }

    fn checked_head(tree: &Tree, git_dir: &Path, common_dir: &Path) -> Result<(String, Option<String>)> {
        let head = read_optional(tree, &git_dir.join("HEAD"), POINTER_LIMIT, REF)?.ok_or(REF)?;
        let head = required_line(&head, REF)?;
        let packed = read_optional(tree, &common_dir.join("packed-refs"), PACKED_REFS_LIMIT, REF)?;
        let Some(branch) = head.strip_prefix("ref: ") else {
            return Ok(("HEAD".into(), Some(oid(head.as_bytes())?.to_string())));
        };
        if !branch.starts_with("refs/heads/") || branch.ends_with('/') || branch.contains("//") {
            return Err(REF);
        }
        let _: &gix_ref::FullNameRef = branch.try_into().map_err(|_| REF)?;
        check_file_path(tree, &common_dir.join(format!("{branch}.lock")), REF)?;
        check_file_path(tree, &common_dir.join("logs").join(branch), REF)?;
        let tip = read_optional(tree, &common_dir.join(branch), POINTER_LIMIT, REF)?;
        let mut packed_tip = None;
        if let Some(bytes) = packed {
            let buf = gix_ref::packed::Buffer::from_bytes(&bytes, Kind::Sha1).map_err(|_| REF)?;
            for entry in buf.iter().map_err(|_| REF)? {
                let entry = entry.map_err(|_| REF)?;
                let entry_name: &[u8] = entry.name.as_bstr().as_ref();
                if entry_name == branch.as_bytes() {
                    if packed_tip.is_some() || entry.object.is_some() { return Err(REF); }
                    packed_tip = Some(oid(entry.target.as_ref())?);
                }
            }
        }
        let tip = match tip {
            Some(bytes) => Some(oid(required_line(&bytes, REF)?.as_bytes())?),
            None => packed_tip,
        };
        if tip.is_none() {
            // The pinned ref lookup can try these fallback spellings even
            // when it received a full name. They are not an unborn branch.
            for prefix in ["heads", "tags", "remotes"] {
                absent(tree, &common_dir.join(prefix).join(branch), REF)?;
            }
        }
        Ok((branch.into(), tip.map(|id| id.to_string())))
    }

    #[derive(Default)]
    struct Remote {
        urls: Vec<String>,
        push_urls: Vec<String>,
    }

    #[derive(Default)]
    struct IdentityFields {
        name: Option<Vec<u8>>,
        email: Option<Vec<u8>>,
    }

    fn open_account_dir(path: &Path) -> Result<Option<Tree>> {
        match Tree::open(path, true) {
            Ok(tree) => Ok(Some(tree)),
            Err(err) if err.kind() == ErrorKind::NotFound => Ok(None),
            Err(_) => Err(ACCOUNT_CONFIG),
        }
    }

    fn effective_config(tree: &Tree, git_dir: &Path, common: &Path, account: &GitAccount) -> Result<(Identity, String)> {
        absent(tree, &git_dir.join("config.worktree"), CONFIG)?;
        absent(tree, &common.join("config.worktree"), CONFIG)?;
        let local = read_optional(tree, &common.join("config"), CONFIG_LIMIT, CONFIG)?.ok_or(CONFIG)?;
        let home = open_account_dir(&account.home)?;
        let xdg = match &account.xdg {
            Some(path) => match open_account_dir(path)? {
                Some(tree) => read_optional(&tree, &path.join("git/config"), CONFIG_LIMIT, ACCOUNT_CONFIG)?,
                None => None,
            },
            None => match &home {
                Some(tree) => read_optional(tree, &account.home.join(".config/git/config"), CONFIG_LIMIT, ACCOUNT_CONFIG)?,
                None => None,
            },
        };
        let user = match &home {
            Some(tree) => read_optional(tree, &account.home.join(".gitconfig"), CONFIG_LIMIT, ACCOUNT_CONFIG)?,
            None => None,
        };
        let mut fields = IdentityFields::default();
        let mut remotes = BTreeMap::new();
        // Identity fields override separately, but every scope must pass the safety scan.
        for (source, bytes) in [
            (gix_config::Source::Git, xdg.as_deref()),
            (gix_config::Source::User, user.as_deref()),
            (gix_config::Source::Local, Some(local.as_slice())),
        ] {
            if let Some(bytes) = bytes {
                scan_config(bytes, source, &mut fields, &mut remotes)?;
            }
        }
        let name = String::from_utf8(fields.name.ok_or(IDENTITY)?).map_err(|_| IDENTITY)?;
        let email = String::from_utf8(fields.email.ok_or(IDENTITY)?).map_err(|_| IDENTITY)?;
        if name.trim() != name || name.chars().any(char::is_control)
            || email.len() > MAX_COMMIT_EMAIL_BYTES || !clean_atom(&email)
            || !email.split_once('@').is_some_and(|(user, host)| !user.is_empty() && host_name(host))
        {
            return Err(IDENTITY);
        }
        let identity = Identity::new(name, email).map_err(|_| IDENTITY)?;
        Ok((identity, remote_evidence(remotes)?))
    }

    fn scan_config(
        bytes: &[u8],
        source: gix_config::Source,
        fields: &mut IdentityFields,
        remotes: &mut BTreeMap<String, Remote>,
    ) -> Result<()> {
        let local = source == gix_config::Source::Local;
        let reason = if local { CONFIG } else { ACCOUNT_CONFIG };
        if bytes.contains(&0) { return Err(reason); }
        let check_escapes = bytes.windows(2).any(|pair| pair == b"\\b");
        let cfg = gix_config::File::from_bytes_no_includes(
            bytes, gix_config::file::Metadata::from(source),
            gix_config::file::init::Options { lossy: true, ..Default::default() },
        ).map_err(|_| reason)?;
        for section in cfg.sections() {
            let section_name = section.header().name().to_ascii_lowercase();
            let subsection = section.header().subsection_name();
            let section_name: &[u8] = section_name.as_ref();
            // The writer reads repository config itself. From the account it
            // gets only the identity, never aliases, helpers or other commands.
            match (section_name, subsection) {
                (b"core" | b"user" | b"commit", None) => (),
                (b"hook" | b"hooks", _) => return Err(HOOK),
                (b"remote" | b"remotes", _) if !local => return Err(REMOTE),
                (b"include" | b"includeif" | b"url" | b"extensions" | b"author" | b"committer" | b"i18n", _) => return Err(reason),
                _ if !local => continue,
                (b"log" | b"merge" | b"diff" | b"status" | b"color" | b"pull" | b"push" | b"fetch" | b"init", None) => (),
                (b"remote" | b"branch" | b"submodule", Some(_)) => (),
                (b"remote", _) => return Err(REMOTE),
                _ => return Err(reason),
            }
            let mut keys = BTreeMap::new();
            for key in section.value_names() {
                let key = key.to_ascii_lowercase();
                if !local {
                    match (section_name, key.as_str()) {
                        (b"user", "name" | "email" | "useconfigonly") | (b"commit", "cleanup" | "gpgsign")
                        | (b"core", "hookspath" | "logallrefupdates") => (),
                        (b"core", "worktree" | "repositoryformatversion" | "bare" | "sharedrepository"
                            | "attributesfile" | "sparsecheckout" | "splitindex") => return Err(reason),
                        _ => continue,
                    }
                }
                *keys.entry(key).or_insert(0) += 1;
                if keys.len() > 64 { return Err(reason); }
            }
            // The pinned parser erases the previous byte for a backspace
            // escape. Check the original spelling in sections we rely on.
            if check_escapes && !keys.is_empty() && section.to_bstring().windows(2).any(|pair| pair == b"\\b") {
                return Err(reason);
            }
            for (key, count) in keys {
                let values = section.values(&key);
                let setting = (section_name, key.as_str());
                let field = match setting {
                    (b"user", "name") => Some(&mut fields.name),
                    (b"user", "email") => Some(&mut fields.email),
                    _ => None,
                };
                if let Some(field) = field {
                    // Keep even an empty override; only a missing key inherits.
                    *field = Some(values.last().map(|v| v.to_vec()).unwrap_or_default());
                    continue;
                }
                match setting {
                    (b"core", "hookspath") => return Err(HOOK),
                    (b"commit", "gpgsign") => {
                        // gix values() returns empty bytes for a bare key,
                        // which Git treats as true. Require explicit false.
                        if values.len() != count || !values.iter().all(|v| {
                            std::str::from_utf8(v.as_ref()).is_ok_and(is_false)
                        }) {
                            return Err(SIGNING);
                        }
                        continue;
                    }
                    _ => (),
                }
                if values.len() != count { return Err(reason); }
                for value in values {
                    let value = std::str::from_utf8(value.as_ref()).map_err(|_| reason)?;
                    match setting {
                        (b"core", "repositoryformatversion") if local && matches!(value, "0" | "1") => (),
                        (b"core", "bare") if local && is_false(value) => (),
                        (b"core", "logallrefupdates") if is_true(value) || value.eq_ignore_ascii_case("always") => (),
                        (b"core", "filemode" | "symlinks" | "ignorecase" | "precomposeunicode" | "protecthfs" | "protectntfs" | "quotepath")
                            if is_true(value) || is_false(value) => (),
                        (b"core", "autocrlf") if is_true(value) || is_false(value) || value.eq_ignore_ascii_case("input") => (),
                        (b"core", "eol") if matches!(value, "lf" | "crlf" | "native") => (),
                        (b"user", "useconfigonly") if is_true(value) || is_false(value) => (),
                        (b"commit", "cleanup") if matches!(value.to_ascii_lowercase().as_str(), "default" | "whitespace") => (),
                        (b"remote", "url" | "pushurl" | "fetch" | "push" | "tagopt" | "prune" | "prunetags") => {
                            let remote = std::str::from_utf8(subsection.ok_or(REMOTE)?.as_ref()).map_err(|_| REMOTE)?;
                            if !clean_atom(remote) { return Err(REMOTE); }
                            let entry = remotes.entry(remote.into()).or_default();
                            match key.as_str() {
                                "url" if supported_destination(value) => entry.urls.push(value.into()),
                                "pushurl" if supported_destination(value) => entry.push_urls.push(value.into()),
                                "url" | "pushurl" => return Err(REMOTE),
                                _ => (),
                            }
                        }
                        (b"branch", "remote" | "merge" | "rebase" | "pushremote" | "description") => (),
                        (b"submodule", "url" | "active") => (),
                        // These command preferences do not change a staged-only commit.
                        (b"log", "date" | "decorate" | "abbrevcommit") | (b"merge", "conflictstyle" | "ff")
                        | (b"diff", "algorithm" | "renames") | (b"status", "showuntrackedfiles" | "short")
                        | (b"color", "ui") | (b"pull", "rebase" | "ff") | (b"push", "default" | "autosetupremote")
                        | (b"fetch", "prune" | "prunetags") | (b"init", "defaultbranch") => (),
                        _ => return Err(reason),
                    }
                }
            }
        }
        Ok(())
    }

    fn remote_evidence(remotes: BTreeMap<String, Remote>) -> Result<String> {
        let mut lines = Vec::new();
        let mut len = 0;
        for (remote, destinations) in remotes {
            if destinations.urls.is_empty() { return Err(REMOTE); }
            let push_urls = if destinations.push_urls.is_empty() { &destinations.urls } else { &destinations.push_urls };
            for (label, urls) in [("fetch", &destinations.urls), ("push", push_urls)] {
                for url in urls {
                    let record = format!("{remote}\t{url} ({label})");
                    len += record.len() + usize::from(!lines.is_empty());
                    if len > MAX_COMMIT_REMOTES_BYTES { return Err(REMOTE); }
                    lines.push(record);
                }
            }
        }
        Ok(lines.join("\n"))
    }

    fn is_false(value: &str) -> bool {
        matches!(value.to_ascii_lowercase().as_str(), "false" | "no" | "off" | "0")
    }

    fn is_true(value: &str) -> bool {
        matches!(value.to_ascii_lowercase().as_str(), "true" | "yes" | "on" | "1")
    }

    fn clean_atom(value: &str) -> bool {
        !value.is_empty() && !value.chars().any(|c| c.is_control() || c.is_whitespace())
    }

    fn host_name(value: &str) -> bool {
        !value.is_empty() && value.split('.').all(|label| !label.is_empty()
            && label.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-'))
    }

    fn ssh_user(value: &str) -> bool {
        !value.is_empty() && value.bytes().all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b))
    }

    fn supported_destination(value: &str) -> bool {
        if !clean_atom(value) || value.contains(['?', '#', '\\']) { return false; }
        if let Some((scheme, rest)) = value.split_once("://") {
            if !matches!(scheme, "https" | "http" | "ssh" | "git") { return false; }
            let Some((authority, path)) = rest.split_once('/') else { return false };
            if path.is_empty() { return false; }
            let host_port = match authority.split_once('@') {
                Some((user, dest)) if scheme == "ssh" && ssh_user(user) => dest,
                Some(_) => return false,
                None => authority,
            };
            return match host_port.split_once(':') {
                Some((host, port)) => host_name(host) && port.parse::<u16>().is_ok_and(|port| port != 0),
                None => host_name(host_port),
            };
        }
        // Select SCP-like syntax, not local paths or remote helpers such as ext::.
        let Some((authority, path)) = value.split_once(':') else { return false };
        if path.is_empty() || path.starts_with(':') { return false; }
        match authority.split_once('@') {
            Some((user, host)) => ssh_user(user) && host_name(host),
            None => host_name(authority),
        }
    }

    fn scan_hooks(tree: &Tree, common: &Path) -> Result<()> {
        let dir = common.join("hooks");
        match tree.open_dir_ro(relative(tree, &dir, HOOK)?) {
            Ok(_) => (),
            Err(err) if err.kind() == ErrorKind::NotFound => return Ok(()),
            Err(_) => return Err(HOOK),
        }
        for name in ["pre-commit", "prepare-commit-msg", "commit-msg", "post-commit", "reference-transaction", "post-index-change"] {
            let path = dir.join(name);
            let hook = match tree.open_file_ro(relative(tree, &path, HOOK)?) {
                Ok(file) => file,
                Err(err) if err.kind() == ErrorKind::NotFound => continue,
                Err(_) => return Err(HOOK),
            };
            if hook.metadata().map_err(|_| HOOK)?.permissions().mode() & 0o111 != 0 {
                return Err(HOOK);
            }
        }
        Ok(())
    }

    pub(super) fn check_hooks(repo: &Repo) -> Result<()> {
        // The provider mount table is immutable. Recheck the on-disk layout,
        // config, hooks, and operation state before publishing the ref.
        let scope = repo.root.ancestors().find(|p| repo.common_dir.starts_with(p) && repo.git_dir.starts_with(p)).ok_or(LAYOUT)?;
        let export = Export { tree: Tree::open(scope, true).map_err(|_| LAYOUT)?, mounts: Vec::new() };
        let (root, git_dir, common_dir) = locate(&export, &repo.root)?;
        if root != repo.root || git_dir != repo.git_dir || common_dir != repo.common_dir {
            return Err(LAYOUT);
        }
        let (identity, remotes) = effective_config(&export.tree, &git_dir, &common_dir, &repo.account)?;
        if identity != repo.author || identity != repo.committer || remotes != repo.remotes {
            return Err("Git config changed after guarded commit inspection");
        }
        scan_hooks(&export.tree, &common_dir)?;
        check_operation_state(&export.tree, &git_dir)
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use std::fs;
    use std::os::unix::fs::{PermissionsExt, symlink};

    use kaijutsu_types::kaishd::EnvVar;

    use crate::mounts::MountSpec;

    use super::super::fixtures::RepoFixture;
    use super::*;

    const MESSAGE: &str = "Record staged notes";

    fn append_config(fx: &RepoFixture, extra: &str) {
        let path = fx.root.join(".git/config");
        let initial = fs::read_to_string(&path).unwrap();
        fs::write(path, format!("{initial}\n{extra}\n")).unwrap();
    }

    async fn rejects(fx: &RepoFixture, workspace: &Workspace, req: &CommitRequest, category: &str) -> String {
        let error = resolve(workspace, req, &fx.account).await.err().expect("accepted unsupported commit");
        assert!(!error.contains(workspace.root_path().to_str().unwrap()), "refusal exposed the workspace path");
        assert!(!error.contains(fx.account.home.to_str().unwrap()), "refusal exposed the provider home");
        assert!(error.to_ascii_lowercase().contains(category), "expected {category}, got {error}");
        error
    }

    #[tokio::test]
    async fn resolves_chained_directories_identity_and_fetch_and_push_destinations() {
        let fx = RepoFixture::new();
        fs::create_dir_all(fx.root.join("notes space/drafts")).unwrap();
        append_config(&fx, "[remote \"origin\"]\n    url = https://read.example.ts.net/team/repo\n    pushurl = ssh://write.example.ts.net/team/repo\n    fetch = +refs/heads/*:refs/remotes/origin/*\n[branch \"main\"]\n    remote = origin\n    merge = refs/heads/main");
        append_config(&fx, "[log]\n    date = iso\n[merge]\n    conflictStyle = diff3");
        let mut req = fx.request(MESSAGE);
        req.run.cwd = "notes space".into();
        req.dirs = vec!["..".into(), "notes space".into(), "drafts".into()];
        let repo = resolve(&fx.workspace, &req, &fx.account).await.unwrap();
        assert_eq!(repo.cwd, fx.root.join("notes space/drafts"));
        assert_eq!(repo.root, fx.root);
        assert_eq!(repo.git_dir, fx.root.join(".git"));
        assert_eq!(repo.common_dir, repo.git_dir);
        assert_eq!(repo.head_ref, "refs/heads/main");
        assert!(repo.old.is_none());
        assert_eq!(repo.author.name(), "Fixture Writer");
        assert_eq!(repo.author.email(), "writer@example.com");
        assert_eq!(repo.committer, repo.author);
        assert_eq!(repo.remotes.lines().collect::<Vec<_>>(), [
            "origin\thttps://read.example.ts.net/team/repo (fetch)",
            "origin\tssh://write.example.ts.net/team/repo (push)",
        ]);
    }

    #[tokio::test]
    async fn resolves_linked_worktree_with_a_packed_nested_branch() {
        let fx = RepoFixture::new();
        let common = fx.root.join(".git");
        let oid = fx.seed_tip();
        let linked = fx.root.join("linked");
        let git_dir = common.join("worktrees/linked");
        fs::create_dir_all(&linked).unwrap();
        fs::create_dir_all(&git_dir).unwrap();
        fs::write(linked.join(".git"), "gitdir: ../.git/worktrees/linked\n").unwrap();
        fs::write(git_dir.join("gitdir"), "../../../linked/.git\n").unwrap();
        fs::write(git_dir.join("commondir"), "../..\n").unwrap();
        fs::write(git_dir.join("HEAD"), "ref: refs/heads/work/notes\n").unwrap();
        fs::write(common.join("packed-refs"), format!("# pack-refs with: sorted\n{oid} refs/heads/work/notes\n")).unwrap();
        let mut req = fx.request(MESSAGE);
        req.dirs = vec!["linked".into()];
        let repo = resolve(&fx.workspace, &req, &fx.account).await.unwrap();
        assert_eq!(repo.root, linked);
        assert_eq!(repo.cwd, linked);
        assert_eq!(repo.git_dir, git_dir);
        assert_eq!(repo.common_dir, common);
        assert_eq!(repo.head_ref, "refs/heads/work/notes");
        assert_eq!(repo.old.as_deref(), Some(oid.as_str()));
    }

    #[tokio::test]
    async fn resolves_detached_head_without_guessing_a_branch() {
        let fx = RepoFixture::new();
        let git_dir = fx.root.join(".git");
        let oid = fx.seed_tip();
        fs::write(git_dir.join("HEAD"), format!("{oid}\n")).unwrap();
        let repo = resolve(&fx.workspace, &fx.request(MESSAGE), &fx.account).await.unwrap();
        assert_eq!(repo.head_ref, "HEAD");
        assert_eq!(repo.old.as_deref(), Some(oid.as_str()));
    }

    #[tokio::test]
    async fn applies_account_then_local_identity_per_field() {
        let fx = RepoFixture::new();
        let local = fx.root.join(".git/config");
        let core = "[core]\n    repositoryformatversion = 0\n    bare = false\n";
        fs::write(&local, core).unwrap();
        let xdg = fx.account.home.join(".config/git");
        fs::create_dir_all(&xdg).unwrap();
        fs::write(xdg.join("config"), "[user]\n    name = XDG Writer\n    email = xdg@example.com\n").unwrap();
        let req = fx.request(MESSAGE);
        let repo = resolve(&fx.workspace, &req, &fx.account).await.unwrap();
        assert_eq!(repo.author.name(), "XDG Writer");
        assert_eq!(repo.author.email(), "xdg@example.com");

        let home = fx.account.home.join(".gitconfig");
        fs::write(home, "[user]\n    NAME = Home Writer\n[alias]\n    sample = status\n[color]\n    ui = auto\n[credential]\n    helper = fixture-helper\n[core]\n    editor = fixture-editor\n").unwrap();
        let repo = resolve(&fx.workspace, &req, &fx.account).await.unwrap();
        assert_eq!(repo.author.name(), "Home Writer");
        assert_eq!(repo.author.email(), "xdg@example.com");

        fs::write(&local, format!("{core}[user]\n    email = first@example.com\n    Email = local@example.com\n")).unwrap();
        let repo = resolve(&fx.workspace, &req, &fx.account).await.unwrap();
        assert_eq!(repo.author.name(), "Home Writer");
        assert_eq!(repo.author.email(), "local@example.com");
        assert_eq!(repo.committer, repo.author);
        check_hooks(&repo).unwrap();

        fs::write(local, format!("{core}[user]\n    email = \"\"\n")).unwrap();
        rejects(&fx, &fx.workspace, &req, "identity").await;
    }

    #[tokio::test]
    async fn uses_provider_xdg_not_request_home_or_xdg() {
        let mut fx = RepoFixture::new();
        let xdg = fx.account.home.join("xdg");
        fs::create_dir_all(xdg.join("git")).unwrap();
        fs::write(xdg.join("git/config"), "[user]\n    name = Explicit XDG\n    email = explicit@example.com\n").unwrap();
        fx.account.xdg = Some(xdg);
        fs::write(fx.root.join(".git/config"), "[core]\n    bare = false\n").unwrap();
        fs::create_dir_all(fx.root.join("git")).unwrap();
        for path in [".gitconfig", "git/config"] {
            fs::write(fx.root.join(path), "[commit]\n    gpgsign = true\n").unwrap();
        }
        let mut req = fx.request(MESSAGE);
        for name in ["HOME", "XDG_CONFIG_HOME"] {
            req.run.env.push(EnvVar { name: name.into(), value: fx.root.to_str().unwrap().into() });
        }
        let repo = resolve(&fx.workspace, &req, &fx.account).await.unwrap();
        assert_eq!(repo.author.email(), "explicit@example.com");
        check_hooks(&repo).unwrap();
    }

    #[tokio::test]
    async fn account_directory_missing_keeps_repository_identity() {
        let fx = RepoFixture::new();
        fs::remove_dir(&fx.account.home).unwrap();
        let repo = resolve(&fx.workspace, &fx.request(MESSAGE), &fx.account).await.unwrap();
        assert_eq!(repo.author.name(), "Fixture Writer");
        assert_eq!(repo.author.email(), "writer@example.com");
        assert_eq!(repo.committer, repo.author);
        check_hooks(&repo).unwrap();
    }

    #[tokio::test]
    async fn account_directory_missing_still_reads_explicit_xdg() {
        let mut fx = RepoFixture::new();
        fs::remove_dir(&fx.account.home).unwrap();
        let xdg = fx.account.home.with_file_name("xdg");
        fs::create_dir_all(xdg.join("git")).unwrap();
        fs::write(xdg.join("git/config"), "[user]\n    name = XDG Writer\n    email = xdg@example.com\n").unwrap();
        fx.account.xdg = Some(xdg);
        fs::write(fx.root.join(".git/config"), "[core]\n    bare = false\n").unwrap();
        let repo = resolve(&fx.workspace, &fx.request(MESSAGE), &fx.account).await.unwrap();
        assert_eq!(repo.author.name(), "XDG Writer");
        assert_eq!(repo.author.email(), "xdg@example.com");
        assert_eq!(repo.committer, repo.author);
        check_hooks(&repo).unwrap();
    }

    #[tokio::test]
    async fn account_directory_refuses_dangling_and_intermediate_symlinks() {
        let mut fx = RepoFixture::new();
        let req = fx.request(MESSAGE);
        let repo = resolve(&fx.workspace, &req, &fx.account).await.unwrap();
        fs::remove_dir(&fx.account.home).unwrap();
        symlink("missing-account", &fx.account.home).unwrap();
        rejects(&fx, &fx.workspace, &req, "account git config").await;
        assert!(check_hooks(&repo).is_err());

        fs::remove_file(&fx.account.home).unwrap();
        let target = fx.account.home.with_file_name("other-account");
        fs::create_dir(&target).unwrap();
        symlink(&target, &fx.account.home).unwrap();
        fx.account.home.push("missing-child");
        rejects(&fx, &fx.workspace, &req, "account git config").await;
    }

    #[tokio::test]
    async fn account_directory_refuses_non_directory() {
        let fx = RepoFixture::new();
        let req = fx.request(MESSAGE);
        let repo = resolve(&fx.workspace, &req, &fx.account).await.unwrap();
        fs::remove_dir(&fx.account.home).unwrap();
        fs::write(&fx.account.home, "not a directory").unwrap();
        rejects(&fx, &fx.workspace, &req, "account git config").await;
        assert!(check_hooks(&repo).is_err());
    }

    #[tokio::test]
    async fn account_config_does_not_import_command_preferences_into_the_writer() {
        let fx = RepoFixture::new();
        fx.use_account_identity();
        let file = fx.account.home.join(".gitconfig");
        let user = fs::read_to_string(&file).unwrap();
        let preferences = r#"
[user]
    signingKey = fixture-key
[core]
    excludesFile = /work/fixture-ignore
    fsmonitor = /work/fixture-monitor
[commit]
    template = /work/fixture-template
    gpgSign = false
[tag]
    gpgSign = true
[diff]
    tool = fixture-viewer
[merge]
    tool = fixture-merger
[log]
    showSignature = true
[branch "main"]
    description = fixture branch
[advice]
    detachedHead = false
[filter "fixture"]
    clean = fixture-clean
[safe]
    directory = /work/checkout
"#;
        fs::write(file, format!("{user}{preferences}")).unwrap();
        let req = fx.request(MESSAGE);
        let repo = resolve(&fx.workspace, &req, &fx.account).await.unwrap();
        assert_eq!(repo.author.email(), "account@example.com");
        assert!(repo.remotes.is_empty());
        check_hooks(&repo).unwrap();

        append_config(&fx, "[filter \"fixture\"]\n    clean = fixture-clean");
        rejects(&fx, &fx.workspace, &req, "repository config").await;
    }

    #[tokio::test]
    async fn account_config_ignores_escapes_in_aliases_but_not_in_identity() {
        let fx = RepoFixture::new();
        fx.use_account_identity();
        let file = fx.account.home.join(".gitconfig");
        let user = fs::read_to_string(&file).unwrap();
        fs::write(&file, format!("{user}[alias]\n    words = grep \\\\bnote\\\\b\n")).unwrap();
        let req = fx.request(MESSAGE);
        let repo = resolve(&fx.workspace, &req, &fx.account).await.unwrap();
        assert_eq!(repo.author.name(), "Account Writer");
        fs::write(file, format!("{user}[user]\n    name = EditedX\\b Writer\n")).unwrap();
        rejects(&fx, &fx.workspace, &req, "config").await;
    }

    #[tokio::test]
    async fn refuses_unsafe_account_config_even_with_local_identity() {
        for (config, category) in [
            ("[commit]\n    gpgsign", "sign"),
            ("[commit]\n    gpgsign = unknown", "sign"),
            (r"[commit] gpgsign = falsX\be", "config"),
            ("[core]\n    hooksPath = /work/fixture-hooks", "hook"),
            ("[url \"ssh://code.example.ts.net/\"]\n    pushInsteadOf = https://code.example.ts.net/", "config"),
            ("[remote \"origin\"]\n    url = https://code.example.ts.net/team/repo", "remote"),
            ("[includeIf \"onbranch:main\"]\n    path = /work/fixture-config", "config"),
            ("[include]\n    path = /work/fixture-config", "config"),
            ("[hook \"fixture\"]\n    event = pre-commit", "hook"),
            ("[core]\n    worktree = /work/fixture-tree", "config"),
            ("[i18n]\n    commitEncoding = latin1", "config"),
            ("[author]\n    email = override@example.com", "config"),
            ("[committer]\n    name = Other Writer", "config"),
            ("[commit]\n    cleanup = scissors", "config"),
        ] {
            let fx = RepoFixture::new();
            append_config(&fx, "[commit]\n    gpgSign = false");
            fs::write(fx.account.home.join(".gitconfig"), config).unwrap();
            rejects(&fx, &fx.workspace, &fx.request(MESSAGE), category).await;
        }
    }

    #[tokio::test]
    async fn refuses_invalid_or_linked_account_config() {
        let fx = RepoFixture::new();
        let path = fx.account.home.join(".gitconfig");
        let req = fx.request(MESSAGE);
        fs::write(&path, "[user\n    name = Fixture Value\n").unwrap();
        let error = rejects(&fx, &fx.workspace, &req, "account git config").await;
        assert!(!error.contains("Fixture Value"));
        fs::write(&path, vec![b'#'; 256 * 1024 + 1]).unwrap();
        rejects(&fx, &fx.workspace, &req, "account git config").await;
        fs::remove_file(&path).unwrap();
        fs::create_dir(&path).unwrap();
        rejects(&fx, &fx.workspace, &req, "account git config").await;
        fs::remove_dir(&path).unwrap();
        symlink("missing-config", path).unwrap();
        rejects(&fx, &fx.workspace, &req, "account git config").await;
    }

    #[tokio::test]
    async fn late_recheck_refuses_account_identity_changes_and_new_signing() {
        let fx = RepoFixture::new();
        fs::write(fx.root.join(".git/config"), "[core]\n    bare = false\n").unwrap();
        let home = fx.account.home.join(".gitconfig");
        let initial = "[user]\n    name = Home Writer\n    email = first@example.com\n";
        fs::write(&home, initial).unwrap();
        let repo = resolve(&fx.workspace, &fx.request(MESSAGE), &fx.account).await.unwrap();
        check_hooks(&repo).unwrap();
        fs::write(&home, initial.replace("first@example.com", "second@example.com")).unwrap();
        let error = check_hooks(&repo).unwrap_err();
        assert!(error.contains("config changed"), "{error}");
        assert!(!error.contains("second@example.com"));
        fs::write(home, format!("{initial}[commit]\n    gpgsign\n")).unwrap();
        let error = check_hooks(&repo).unwrap_err();
        assert!(error.contains("sign"), "{error}");
    }

    #[tokio::test]
    async fn refuses_active_signing() {
        let fx = RepoFixture::new();
        append_config(&fx, "[commit]\n    gpgSign = true");
        rejects(&fx, &fx.workspace, &fx.request(MESSAGE), "sign").await;
    }

    #[tokio::test]
    async fn refuses_include_worktree_config_and_url_rewrites() {
        for config in [
            "[includeIf \"gitdir:/work/team/\"]\n    path = /work/unreviewed/config",
            "[extensions]\n    worktreeConfig = true",
            "[url \"ssh://other.example.ts.net/\"]\n    insteadOf = ssh://write.example.ts.net/",
        ] {
            let fx = RepoFixture::new();
            append_config(&fx, config);
            rejects(&fx, &fx.workspace, &fx.request(MESSAGE), "config").await;
        }
    }

    #[tokio::test]
    async fn refuses_credentials_in_remote_without_echoing_them() {
        let fx = RepoFixture::new();
        append_config(&fx, "[remote \"origin\"]\n    url = https://user:fixture-token@code.example.ts.net/team/repo");
        let error = rejects(&fx, &fx.workspace, &fx.request(MESSAGE), "remote").await;
        assert!(!error.contains("fixture-token"));
        assert!(!error.contains("code.example.ts.net"));
    }

    #[tokio::test]
    async fn refuses_symbolic_branch_indirection() {
        let fx = RepoFixture::new();
        fx.seed_tip();
        let git_dir = fx.root.join(".git");
        fs::write(git_dir.join("HEAD"), "ref: refs/heads/alias\n").unwrap();
        fs::write(git_dir.join("refs/heads/alias"), "ref: refs/heads/main\n").unwrap();
        rejects(&fx, &fx.workspace, &fx.request(MESSAGE), "ref").await;
    }

    #[tokio::test]
    async fn refuses_missing_and_invalid_local_identity() {
        for user in [
            "[user]\n    name = Example Author",
            "[user]\n    name = Example Author\n    email = \" \"",
            "[user]\n    name = Example Author\n    email = Example <author@example.com>",
        ] {
            let fx = RepoFixture::new();
            fs::write(fx.root.join(".git/config"), format!("[core]\n    repositoryformatversion = 0\n    bare = false\n{user}\n")).unwrap();
            rejects(&fx, &fx.workspace, &fx.request(MESSAGE), "identit").await;
        }
    }

    #[tokio::test]
    async fn refuses_native_hooks_and_configured_hook_paths() {
        let fx = RepoFixture::new();
        let hook = fx.root.join(".git/hooks/reference-transaction");
        fs::create_dir_all(hook.parent().unwrap()).unwrap();
        fs::write(&hook, b"fixture; must not run\n").unwrap();
        fs::set_permissions(&hook, fs::Permissions::from_mode(0o755)).unwrap();
        rejects(&fx, &fx.workspace, &fx.request(MESSAGE), "hook").await;

        let fx = RepoFixture::new();
        append_config(&fx, "[core]\n    hooksPath = /work/unreviewed/hooks");
        rejects(&fx, &fx.workspace, &fx.request(MESSAGE), "hook").await;
    }

    #[test]
    fn hook_recheck_accepts_samples_but_refuses_a_newly_active_hook() {
        let fx = RepoFixture::new();
        let repo = fx.repo();
        let hooks = fx.root.join(".git/hooks");
        fs::create_dir_all(&hooks).unwrap();
        let hook = hooks.join("pre-commit");
        let sample = hook.with_extension("sample");
        fs::write(&sample, b"fixture; must not run\n").unwrap();
        fs::set_permissions(&sample, fs::Permissions::from_mode(0o755)).unwrap();
        check_hooks(&repo).unwrap();
        fs::rename(sample, hook).unwrap();
        let error = check_hooks(&repo).unwrap_err();
        assert!(error.contains("hook"), "{error}");
    }

    #[tokio::test]
    async fn hook_recheck_refuses_operations_begun_after_inspection() {
        for marker in ["MERGE_HEAD", "sequencer"] {
            let fx = RepoFixture::new();
            let tip = fx.seed_tip();
            let req = fx.request(MESSAGE);
            let repo = resolve(&fx.workspace, &req, &fx.account).await.unwrap();
            check_hooks(&repo).unwrap();
            let head = repo.git_dir.join("HEAD");
            let index = repo.git_dir.join("index");
            let original_head = fs::read(&head).unwrap();
            let original_index = fs::read(&index).unwrap();

            let path = repo.git_dir.join(marker);
            if marker == "sequencer" {
                fs::create_dir(&path).unwrap();
                fs::write(path.join("todo"), format!("pick {tip} Fixture tip\n")).unwrap();
            } else {
                fs::write(&path, format!("{tip}\n")).unwrap();
            }
            assert_eq!(fs::read(head).unwrap(), original_head);
            assert_eq!(fs::read(index).unwrap(), original_index);
            rejects(&fx, &fx.workspace, &req, "operation in progress").await;
            let error = check_hooks(&repo).expect_err("late operation state must refuse publication");
            assert!(error.contains("operation in progress"), "{marker}: {error}");
        }
    }

    #[tokio::test]
    async fn refuses_disabled_git_and_git_environment_overrides() {
        let fx = RepoFixture::new();
        let disabled = Workspace::open(&fx.root, true).unwrap();
        rejects(&fx, &disabled, &fx.request(MESSAGE), "disabled").await;

        let mut req = fx.request(MESSAGE);
        req.run.env.push(EnvVar { name: "GIT_INDEX_FILE".into(), value: "/work/unreviewed/index".into() });
        rejects(&fx, &fx.workspace, &req, "environment").await;
    }

    #[tokio::test]
    async fn refuses_additional_execution_inputs() {
        let fx = RepoFixture::new();
        let mut req = fx.request(MESSAGE);
        req.run.stdin = Some(b"unreviewed input".to_vec());
        rejects(&fx, &fx.workspace, &req, "stdin").await;
        req.run.stdin = None;
        req.run.background = true;
        rejects(&fx, &fx.workspace, &req, "background").await;
    }

    #[tokio::test]
    async fn refuses_hidden_config_and_read_only_git_dir() {
        let fx = RepoFixture::new();
        let config = MountSpec { hidden: vec![fx.root.join(".git/config")], ..MountSpec::default() };
        let workspace = Workspace::with_mounts(&fx.root, &config, false).unwrap();
        rejects(&fx, &workspace, &fx.request(MESSAGE), "mount").await;

        let git_dir = MountSpec { read_only: vec![fx.root.join(".git")], ..MountSpec::default() };
        let workspace = Workspace::with_mounts(&fx.root, &git_dir, false).unwrap();
        rejects(&fx, &workspace, &fx.request(MESSAGE), "mount").await;
    }

    #[tokio::test]
    async fn refuses_config_alias_and_symlinked_directory_hop() {
        let fx = RepoFixture::new();
        let config = fx.root.join(".git/config");
        fs::rename(&config, fx.root.join("config-copy")).unwrap();
        symlink("../config-copy", config).unwrap();
        rejects(&fx, &fx.workspace, &fx.request(MESSAGE), "config").await;

        let fx = RepoFixture::new();
        fs::create_dir(fx.root.join("notes")).unwrap();
        symlink("notes", fx.root.join("alias")).unwrap();
        let mut req = fx.request(MESSAGE);
        req.dirs = vec!["alias/..".into()];
        rejects(&fx, &fx.workspace, &req, "directory").await;
    }
}
