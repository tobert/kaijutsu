use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, OpenOptions};
use std::io::{ErrorKind, Read};
use std::path::Path;

use gix_index::entry::{Flags, Mode, Stage};
use gix_index::hash::{Kind as HashKind, ObjectId};
use gix_object::tree::{Entry, EntryKind};
use gix_object::{FindExt, Kind, ObjectRef, WriteTo};
use gix_odb::HeaderExt;
use kaijutsu_types::kaishd::MAX_COMMIT_ADDED_BYTES;

use super::{Repo, Staged};

const HASH: HashKind = HashKind::Sha1;
const HASH_BYTES: usize = 20;
const MAX_INDEX: usize = 8 * 1024 * 1024;
const MAX_PATH: usize = 4096;
const MAX_PATHS_BYTES: usize = 8 * 1024 * 1024;
const MAX_ENTRIES: usize = 65_536;
const MAX_DEPTH: usize = 128;
const MAX_OBJECT: usize = 8 * 1024 * 1024;
const MAX_OBJECT_WORK: usize = 64 * 1024 * 1024;
const MAX_DIFF_LINES: usize = 128 * 1024;
const MAX_DIFF_WORK: usize = 32 * 1024 * 1024;

const BAD_INDEX: &str = "The staged index is invalid.";
const UNSUPPORTED_INDEX: &str = "The staged index uses an unsupported feature.";
const INDEX_LIMIT: &str = "The staged index exceeds inspection limits.";
const BAD_OBJECT: &str = "A required Git object is missing or invalid.";
const OBJECT_LIMIT: &str = "Git objects exceed inspection limits.";
const DIFF_LIMIT: &str = "The staged text exceeds inspection limits.";

type SnapshotResult<T> = Result<T, &'static str>;
type Files = BTreeMap<Vec<u8>, FileEntry>;

#[derive(Clone, Copy, PartialEq, Eq)]
struct FileEntry {
    id: ObjectId,
    kind: EntryKind,
}

pub(super) fn capture(repo: &Repo) -> Result<Staged, String> {
    capture_inner(repo).map_err(str::to_owned)
}

fn capture_inner(repo: &Repo) -> SnapshotResult<Staged> {
    let index = index_files(&repo.git_dir.join("index"))?;
    let staged: Vec<_> = index.iter().collect();
    let tree = tree_id(&staged, 0)?.to_string();
    let mut objects = Objects::open(&repo.common_dir.join("objects"))?;
    let old_files = match &repo.old {
        Some(old) => objects.commit_files(ObjectId::from_hex(old.as_bytes()).map_err(|_| BAD_OBJECT)?)?,
        None => Files::new(),
    };
    let mut added = String::new();
    let mut diff_work = MAX_DIFF_WORK;
    let mut before = Vec::new();
    let mut after = Vec::new();
    let mut unchanged_checked = BTreeSet::new();
    for (path, entry) in &index {
        let old = old_files.get(path);
        if old == Some(entry) {
            // No text is added here, but a candidate still cannot name a missing blob.
            if unchanged_checked.insert(entry.id) && objects.odb.header(entry.id).map_err(|_| BAD_OBJECT)?.kind() != Kind::Blob {
                return Err(BAD_OBJECT);
            }
            continue;
        }
        let new_text = objects.text(entry.id, &mut after)?;
        let old_text = match old {
            Some(old) => {
                let text = objects.text(old.id, &mut before)?;
                if (old.kind == EntryKind::Link) != (entry.kind == EntryKind::Link) { "" } else { text }
            }
            None => "",
        };
        added_lines(old_text, new_text, &mut added, &mut diff_work)?;
    }
    for (path, entry) in &old_files {
        if !index.contains_key(path) {
            objects.text(entry.id, &mut before)?;
        }
    }
    Ok(Staged { tree, added })
}

fn index_files(path: &Path) -> SnapshotResult<Files> {
    let mut open = OpenOptions::new();
    open.read(true);
    #[cfg(target_os = "linux")]
    {
        use std::os::unix::fs::OpenOptionsExt;
        use rustix::fs::OFlags;
        open.custom_flags((OFlags::NOFOLLOW | OFlags::NONBLOCK).bits() as i32);
    }
    let metadata = match fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        // A missing index has no stage entries. The writer checks for an empty commit.
        Err(err) if err.kind() == ErrorKind::NotFound => return Ok(Files::new()),
        Err(_) => return Err(BAD_INDEX),
    };
    if !metadata.is_file() {
        return Err(BAD_INDEX);
    }
    let file = open.open(path).map_err(|_| BAD_INDEX)?;
    let metadata = file.metadata().map_err(|_| BAD_INDEX)?;
    if !metadata.is_file() {
        return Err(BAD_INDEX);
    }
    if metadata.len() > MAX_INDEX as u64 {
        return Err(INDEX_LIMIT);
    }
    // Git replaces the index by rename. Read this handle only, not a second path lookup.
    let mut buf = Vec::new();
    file.take(MAX_INDEX as u64 + 1).read_to_end(&mut buf).map_err(|_| BAD_INDEX)?;
    if buf.len() > MAX_INDEX {
        return Err(INDEX_LIMIT);
    }
    let has_cache_tree = validate_index_bytes(&buf)?;
    let (state, _) = gix_index::State::from_bytes(
        &buf,
        filetime::FileTime::zero(),
        HASH,
        gix_index::decode::Options {
            thread_limit: Some(1),
            alloc_limit_bytes: Some(MAX_INDEX),
            ..Default::default()
        },
    ).map_err(|_| BAD_INDEX)?;
    state.verify_entries().map_err(|_| BAD_INDEX)?;
    if has_cache_tree != state.tree().is_some() {
        return Err(BAD_INDEX);
    }
    if state.is_sparse() || state.link().is_some() {
        return Err(UNSUPPORTED_INDEX);
    }
    let mut files = Files::new();
    for entry in state.entries() {
        if entry.stage() != Stage::Unconflicted || entry.flags.intersects(Flags::SKIP_WORKTREE | Flags::INTENT_TO_ADD) {
            return Err(UNSUPPORTED_INDEX);
        }
        let kind = match entry.mode {
            Mode::FILE => EntryKind::Blob,
            Mode::FILE_EXECUTABLE => EntryKind::BlobExecutable,
            Mode::SYMLINK => EntryKind::Link,
            _ => return Err(UNSUPPORTED_INDEX),
        };
        let path: &[u8] = entry.path(&state).as_ref();
        if entry.id.is_null() || !valid_path(path) {
            return Err(BAD_INDEX);
        }
        if files.insert(path.to_vec(), FileEntry { id: entry.id, kind }).is_some() {
            return Err(BAD_INDEX);
        }
    }
    Ok(files)
}

// Preflight framing before gix's recursive extension decode. Only the normal
// cache tree is supported; the commit writer also reads the original bytes.
fn validate_index_bytes(buf: &[u8]) -> SnapshotResult<bool> {
    let end = buf.len().checked_sub(HASH_BYTES).ok_or(BAD_INDEX)?;
    let (body, checksum) = buf.split_at(end);
    if body.len() < 12 || &body[..4] != b"DIRC" {
        return Err(BAD_INDEX);
    }
    let version = big_u32(&body[4..8])?;
    if !matches!(version, 2..=4) {
        return Err(UNSUPPORTED_INDEX);
    }
    let count = big_u32(&body[8..12])? as usize;
    if count > MAX_ENTRIES {
        return Err(INDEX_LIMIT);
    }
    // Git permits all-zero trailers when index.skipHash is set.
    if checksum.iter().any(|&byte| byte != 0) {
        let mut hasher = gix_index::hash::hasher(HASH);
        hasher.update(body);
        if hasher.try_finalize().map_err(|_| BAD_INDEX)?.as_slice() != checksum {
            return Err(BAD_INDEX);
        }
    }
    let mut tail = &body[12..];
    let mut prev_len = 0usize;
    let mut path_budget = MAX_PATHS_BYTES;
    for _ in 0..count {
        let len = tail.len();
        let mode = big_u32(tail.get(24..28).ok_or(BAD_INDEX)?)?;
        if !matches!(mode, 0o100644 | 0o100755 | 0o120000) {
            return Err(UNSUPPORTED_INDEX);
        }
        let flags = u16::from_be_bytes(tail.get(60..62).ok_or(BAD_INDEX)?.try_into().map_err(|_| BAD_INDEX)?);
        let fixed = if flags & 0x4000 == 0 { 62 } else { 64 };
        tail = tail.get(fixed..).ok_or(BAD_INDEX)?;
        let name_len = if version == 4 {
            let (strip, suffix) = index_varint(tail)?;
            let (name, next) = split_at_byte(suffix, 0)?;
            tail = next;
            prev_len.checked_sub(strip).ok_or(BAD_INDEX)? + name.len()
        } else {
            let (name, _) = split_at_byte(tail, 0)?;
            let declared_len = (flags & 0xfff) as usize;
            if declared_len != name.len().min(0xfff) {
                return Err(BAD_INDEX);
            }
            let padded = (fixed + name.len() + 1).next_multiple_of(8);
            if tail.get(name.len()..padded - fixed).ok_or(BAD_INDEX)?.iter().any(|&byte| byte != 0) {
                return Err(BAD_INDEX);
            }
            tail = tail.get(padded - fixed..).ok_or(BAD_INDEX)?;
            // The pinned decoder bypasses padding for sentinel-length v2/v3 names.
            if declared_len == 0xfff && len - tail.len() != fixed + name.len() + 1 {
                return Err(UNSUPPORTED_INDEX);
            }
            name.len()
        };
        if name_len > MAX_PATH {
            return Err(INDEX_LIMIT);
        }
        path_budget = path_budget.checked_sub(name_len).ok_or(INDEX_LIMIT)?;
        prev_len = name_len;
    }
    if tail.is_empty() {
        return Ok(false);
    }
    if !tail.starts_with(b"TREE") {
        return Err(UNSUPPORTED_INDEX);
    }
    let size = big_u32(tail.get(4..8).ok_or(BAD_INDEX)?)? as usize;
    let (cache, rest) = tail[8..].split_at_checked(size).ok_or(BAD_INDEX)?;
    if !rest.is_empty() {
        return Err(UNSUPPORTED_INDEX);
    }
    validate_cache_tree(cache)?;
    Ok(true)
}

fn big_u32(bytes: &[u8]) -> SnapshotResult<u32> {
    Ok(u32::from_be_bytes(bytes.try_into().map_err(|_| BAD_INDEX)?))
}

fn split_at_byte(bytes: &[u8], delimiter: u8) -> SnapshotResult<(&[u8], &[u8])> {
    let offset = bytes.iter().position(|&byte| byte == delimiter).ok_or(BAD_INDEX)?;
    Ok((&bytes[..offset], &bytes[offset + 1..]))
}

fn index_varint(mut bytes: &[u8]) -> SnapshotResult<(usize, &[u8])> {
    let mut value = 0usize;
    loop {
        let (&byte, rest) = bytes.split_first().ok_or(BAD_INDEX)?;
        value = value * 128 + (byte & 127) as usize;
        if value > MAX_PATH {
            return Err(INDEX_LIMIT);
        }
        if byte & 128 == 0 {
            return Ok((value, rest));
        }
        value += 1;
        bytes = rest;
    }
}

fn validate_cache_tree(mut bytes: &[u8]) -> SnapshotResult<()> {
    let mut pending = vec![1usize];
    for _ in 0..MAX_ENTRIES {
        while pending.last() == Some(&0) {
            pending.pop();
        }
        let Some(parent) = pending.last_mut() else {
            return if bytes.is_empty() { Ok(()) } else { Err(BAD_INDEX) };
        };
        *parent -= 1;
        let (_, counts) = split_at_byte(bytes, 0)?;
        let (counts, rest) = split_at_byte(counts, b'\n')?;
        let (entries, children) = split_at_byte(counts, b' ')?;
        let children = std::str::from_utf8(children).map_err(|_| BAD_INDEX)?.parse::<usize>().map_err(|_| BAD_INDEX)?;
        bytes = if entries == b"-1" {
            rest
        } else {
            if !entries.iter().all(u8::is_ascii_digit)
                || std::str::from_utf8(entries).map_err(|_| BAD_INDEX)?.parse::<i32>().is_err()
            {
                return Err(BAD_INDEX);
            }
            rest.get(HASH_BYTES..).ok_or(BAD_INDEX)?
        };
        if children > MAX_ENTRIES || pending.len() > MAX_DEPTH {
            return Err(INDEX_LIMIT);
        }
        pending.push(children);
    }
    Err(INDEX_LIMIT)
}

fn valid_component(name: &[u8]) -> bool {
    !name.is_empty() && name != b"." && name != b".." && !name.eq_ignore_ascii_case(b".git")
        && !name.contains(&0) && !name.contains(&b'/')
}

fn valid_path(path: &[u8]) -> bool {
    let mut parts = path.split(|&b| b == b'/');
    path.len() <= MAX_PATH && parts.clone().count() <= MAX_DEPTH && parts.all(valid_component)
}

fn tree_id(items: &[(&Vec<u8>, &FileEntry)], prefix: usize) -> SnapshotResult<ObjectId> {
    let mut entries = Vec::new();
    let mut seen = BTreeSet::new();
    let mut i = 0;
    while i < items.len() {
        let (path, entry) = items[i];
        let rest = &path[prefix..];
        let (name, mode, id) = match rest.iter().position(|&b| b == b'/') {
            Some(end) => {
                let next = prefix + end + 1;
                let sub = &path[..next];
                let len = items[i..].partition_point(|(path, _)| path.starts_with(sub));
                let id = tree_id(&items[i..i + len], next)?;
                i += len;
                (&rest[..end], EntryKind::Tree, id)
            }
            None => {
                i += 1;
                (rest, entry.kind, entry.id)
            }
        };
        if !seen.insert(name) {
            return Err(BAD_INDEX);
        }
        entries.push(Entry { mode: mode.into(), filename: name.into(), oid: id });
    }
    // Entry ordering applies Git's virtual trailing slash to tree names.
    entries.sort_unstable();
    let mut bytes = Vec::new();
    gix_object::Tree { entries }.write_to(&mut bytes).map_err(|_| BAD_INDEX)?;
    gix_object::compute_hash(HASH, Kind::Tree, &bytes).map_err(|_| BAD_INDEX)
}

struct Objects {
    odb: gix_odb::Handle,
    bytes_left: usize,
}

impl Objects {
    fn open(dir: &Path) -> SnapshotResult<Self> {
        // Metadata authorizes these paths. Don't let the ODB discover any alternate stores.
        match fs::symlink_metadata(dir.join("info/alternates")) {
            Err(err) if err.kind() == ErrorKind::NotFound => (),
            _ => return Err("Alternate Git object stores are unsupported."),
        }
        let odb = gix_odb::at_opts(dir, [], gix_odb::store::init::Options {
            object_hash: HASH,
            current_dir: Some(dir.to_owned()),
            alloc_limit_bytes: Some(MAX_OBJECT),
            ..Default::default()
        }).map_err(|_| BAD_OBJECT)?;
        Ok(Self { odb, bytes_left: MAX_OBJECT_WORK })
    }

    fn get<'a>(&mut self, id: ObjectId, kind: Kind, buf: &'a mut Vec<u8>) -> SnapshotResult<gix_object::Data<'a>> {
        let header = self.odb.header(id).map_err(|_| BAD_OBJECT)?;
        if header.kind() != kind {
            return Err(BAD_OBJECT);
        }
        let size = usize::try_from(header.size()).map_err(|_| OBJECT_LIMIT)?;
        if size > MAX_OBJECT || header.num_deltas().is_some_and(|depth| depth > 64) {
            return Err(OBJECT_LIMIT);
        }
        self.bytes_left = self.bytes_left.checked_sub(size).ok_or(OBJECT_LIMIT)?;
        let data = self.odb.find(&id, buf).map_err(|_| BAD_OBJECT)?;
        if data.kind != kind || data.data.len() != size {
            return Err(BAD_OBJECT);
        }
        data.verify_checksum(&id).map_err(|_| BAD_OBJECT)?;
        Ok(data)
    }

    fn text<'a>(&mut self, id: ObjectId, buf: &'a mut Vec<u8>) -> SnapshotResult<&'a str> {
        let bytes = self.get(id, Kind::Blob, buf)?.data;
        if bytes.contains(&0) {
            return Err("The staged changes contain binary text.");
        }
        std::str::from_utf8(bytes).map_err(|_| "The staged changes contain non-UTF-8 text.")
    }

    fn commit_files(&mut self, head: ObjectId) -> SnapshotResult<Files> {
        let mut buf = Vec::new();
        let commit = self.get(head, Kind::Commit, &mut buf)?.decode().map_err(|_| BAD_OBJECT)?;
        let ObjectRef::Commit(commit) = commit else { return Err(BAD_OBJECT) };
        let root = commit.tree();
        let mut files = Files::new();
        let mut budget = TreeBudget { entries: MAX_ENTRIES, paths: MAX_PATHS_BYTES };
        self.walk(root, &mut Vec::new(), 0, &mut files, &mut budget)?;
        Ok(files)
    }

    fn walk(&mut self, id: ObjectId, path: &mut Vec<u8>, depth: usize, files: &mut Files, budget: &mut TreeBudget) -> SnapshotResult<()> {
        if depth >= MAX_DEPTH {
            return Err(OBJECT_LIMIT);
        }
        let mut buf = Vec::new();
        let tree = self.get(id, Kind::Tree, &mut buf)?.try_into_tree_iter().ok_or(BAD_OBJECT)?;
        let mut seen = BTreeSet::new();
        let mut prev = None;
        for entry in tree {
            let entry = entry.map_err(|_| BAD_OBJECT)?;
            let mode = entry.mode.kind();
            let name: &[u8] = entry.filename.as_ref();
            if !valid_component(name) || !seen.insert(name) || entry.oid.is_null()
                || entry.mode.value() != mode as u16 || prev.is_some_and(|prev| prev >= entry)
            {
                return Err(BAD_OBJECT);
            }
            if mode == EntryKind::Commit {
                return Err("Git submodules are unsupported for staged inspection.");
            }
            prev = Some(entry);
            let start = path.len();
            if start != 0 {
                path.push(b'/');
            }
            path.extend_from_slice(name);
            if path.len() > MAX_PATH {
                return Err(OBJECT_LIMIT);
            }
            budget.entries = budget.entries.checked_sub(1).ok_or(OBJECT_LIMIT)?;
            budget.paths = budget.paths.checked_sub(path.len()).ok_or(OBJECT_LIMIT)?;
            if mode == EntryKind::Tree {
                self.walk(entry.oid.to_owned(), path, depth + 1, files, budget)?;
            } else {
                files.insert(path.clone(), FileEntry { id: entry.oid.to_owned(), kind: mode });
            }
            path.truncate(start);
        }
        Ok(())
    }
}

struct TreeBudget {
    entries: usize,
    paths: usize,
}

fn append(added: &mut String, text: &str) -> SnapshotResult<()> {
    if text.is_empty() {
        return Ok(());
    }
    let separator = !added.is_empty() && !added.ends_with('\n');
    if added.len() + text.len() + usize::from(separator) > MAX_COMMIT_ADDED_BYTES {
        return Err(DIFF_LIMIT);
    }
    if separator {
        added.push('\n');
    }
    added.push_str(text);
    Ok(())
}

fn added_lines(before: &str, after: &str, added: &mut String, work: &mut usize) -> SnapshotResult<()> {
    use gix_imara_diff::{Algorithm, Diff, InternedInput};

    if before == after || after.is_empty() {
        return Ok(());
    }
    if before.is_empty() {
        return append(added, after);
    }
    // Trim matching ends before budgeting the worst-case edit search. Keep LF
    // in each token so CRLF and an unterminated last line aren't normalized.
    let lines = |s: &str| s.bytes().filter(|&byte| byte == b'\n').count() + usize::from(!s.ends_with('\n'));
    if lines(before) + lines(after) > MAX_DIFF_LINES {
        return Err(DIFF_LIMIT);
    }
    let input = InternedInput::new(before, after);
    let prefix = input.before.iter().zip(&input.after).take_while(|(a, b)| a == b).count();
    let suffix = input.before[prefix..].iter().rev().zip(input.after[prefix..].iter().rev())
        .take_while(|(a, b)| a == b).count();
    let matching = prefix + suffix;
    let cost = (input.before.len() - matching).saturating_mul(input.after.len() - matching);
    *work = work.checked_sub(cost).ok_or(DIFF_LIMIT)?;
    let diff = Diff::compute(Algorithm::Myers, &input);
    for hunk in diff.hunks() {
        for index in hunk.after {
            append(added, input.interner[input.after[index as usize]])?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::fs;

    use gix_index::entry::{Flags, Mode, Stage};
    use gix_index::hash::{Kind as HashKind, ObjectId};
    use gix_object::{Kind, Write};
    use kaish_tools_git::ReadRepo;

    use super::super::fixtures::{RepoFixture, write_index};
    use super::capture;

    #[test]
    fn snapshot_unborn_tree_matches_git_object_and_excludes_worktree() {
        let fixture = RepoFixture::new();
        fixture.stage(&[("note.txt", b"hello\n")]);
        fs::write(fixture.root.join("note.txt"), "unstaged\n").unwrap();
        fs::write(fixture.root.join("untracked.txt"), "untracked\n").unwrap();
        let repo = fixture.repo();
        let index = fs::read(repo.git_dir.join("index")).unwrap();

        let snapshot = capture(&repo).unwrap();

        // Git wire encoding for one regular file; use the known blob ID of `hello\n`.
        let hello = ObjectId::from_hex(b"ce013625030ba8dba906f756967f9e9ca394464a").unwrap();
        let mut tree = b"100644 note.txt\0".to_vec();
        tree.extend_from_slice(hello.as_slice());
        let expected = gix_object::compute_hash(HashKind::Sha1, Kind::Tree, &tree).unwrap();
        assert_eq!(snapshot.tree, expected.to_string());
        assert_eq!(snapshot.added, "hello\n");
        assert_eq!(fs::read(repo.git_dir.join("index")).unwrap(), index);
        assert!(!repo.git_dir.join("index.lock").exists());
        let tree_hex = expected.to_string();
        assert!(!repo.common_dir.join("objects").join(&tree_hex[..2]).join(&tree_hex[2..]).exists());
    }

    #[test]
    fn snapshot_reads_exact_old_commit_and_keeps_all_added_line_text() {
        let fixture = RepoFixture::new();
        fixture.stage(&[("note.txt", b"same\nold\n")]);
        let odb = gix_odb::at(fixture.root.join(".git/objects")).unwrap();
        let old_blob = odb.write_buf(Kind::Blob, b"same\nold\n").unwrap();
        let mut tree = b"100644 note.txt\0".to_vec();
        tree.extend_from_slice(old_blob.as_slice());
        let old = fixture.seed_tip_with_tree(&tree);
        let repo = fixture.repo();
        assert_eq!(repo.old.as_deref(), Some(old.as_str()));
        // The captured commit, not a second HEAD read, defines what was already present.
        fixture.seed_tip();
        fixture.stage(&[("note.txt", b"same\n+++literal\r\nlast"), ("second.txt", b"second\n")]);

        let snapshot = capture(&repo).unwrap();
        assert!(snapshot.added.contains("+++literal\r\n"));
        assert_eq!(snapshot.added.lines().collect::<Vec<_>>(), ["+++literal", "last", "second"]);
    }

    #[test]
    fn snapshot_nested_tree_uses_git_directory_order() {
        let fixture = RepoFixture::new();
        fixture.stage(&[("a/child", b"hello\n"), ("a0", b"hello\n"), ("a.b", b"hello\n"), ("a-b", b"hello\n")]);
        let hello = ObjectId::from_hex(b"ce013625030ba8dba906f756967f9e9ca394464a").unwrap();
        let mut child_bytes = b"100644 child\0".to_vec();
        child_bytes.extend_from_slice(hello.as_slice());
        let child = gix_object::compute_hash(HashKind::Sha1, Kind::Tree, &child_bytes).unwrap();
        let mut root_bytes = Vec::new();
        for (entry, oid) in [("100644 a-b\0", hello), ("100644 a.b\0", hello), ("40000 a\0", child), ("100644 a0\0", hello)] {
            root_bytes.extend_from_slice(entry.as_bytes());
            root_bytes.extend_from_slice(oid.as_slice());
        }
        let expected = gix_object::compute_hash(HashKind::Sha1, Kind::Tree, &root_bytes).unwrap();

        let snapshot = capture(&fixture.repo()).unwrap();
        assert_eq!(snapshot.tree, expected.to_string());
    }

    #[test]
    fn snapshot_uses_linked_detached_worktrees_index_and_shared_objects() {
        let fixture = RepoFixture::new();
        let old = fixture.seed_tip();
        fixture.stage(&[("note.txt", b"main index\n")]);
        let mut repo = fixture.repo();
        let linked_root = fixture.root.join("side");
        let admin = repo.common_dir.join("worktrees/side");
        fs::create_dir(&linked_root).unwrap();
        fs::create_dir_all(&admin).unwrap();
        fs::write(linked_root.join(".git"), "gitdir: ../.git/worktrees/side\n").unwrap();
        fs::write(admin.join("gitdir"), format!("{}\n", linked_root.join(".git").display())).unwrap();
        fs::write(admin.join("commondir"), "../..\n").unwrap();
        fs::write(admin.join("HEAD"), format!("{old}\n")).unwrap();
        let read = ReadRepo::discover("fixture", &linked_root, &fixture.root).unwrap();
        assert_eq!(read.git_dir(), admin);
        assert!(read.head().unwrap().detached);
        let odb = gix_odb::at(repo.common_dir.join("objects")).unwrap();
        let linked_blob = odb.write_buf(Kind::Blob, b"linked index\n").unwrap();
        write_index(&admin, &[("note.txt", linked_blob, Flags::empty(), Mode::FILE)]);
        repo.git_dir = admin;
        repo.root = linked_root.clone();
        repo.cwd = linked_root;
        repo.head_ref = "HEAD".into();

        let snapshot = capture(&repo).unwrap();
        assert_eq!(snapshot.added, "linked index\n");
    }

    #[test]
    fn snapshot_refuses_binary_conflict_gitlink_and_missing_blob() {
        let fixture = RepoFixture::new();
        let repo = fixture.repo();
        fixture.stage(&[("note.txt", b"text\n")]);
        assert!(capture(&repo).is_ok());

        // Binary detection must not stop at Git's prefix-based heuristic.
        let mut binary = vec![b'x'; 8193];
        binary.push(0);
        fixture.stage(&[("note.txt", &binary)]);
        assert!(capture(&repo).is_err(), "binary blob was accepted");
        fixture.stage(&[("note.txt", &[0xff])]);
        assert!(capture(&repo).is_err(), "non-UTF-8 blob was accepted");

        let odb = gix_odb::at(repo.common_dir.join("objects")).unwrap();
        let id = odb.write_buf(Kind::Blob, b"text\n").unwrap();
        write_index(&repo.git_dir, &[("note.txt", id, Flags::from_stage(Stage::Ours), Mode::FILE)]);
        assert!(capture(&repo).is_err(), "conflict stage was accepted");
        write_index(&repo.git_dir, &[("module", id, Flags::empty(), Mode::COMMIT)]);
        assert!(capture(&repo).is_err(), "gitlink was accepted");
        let missing = gix_object::compute_hash(HashKind::Sha1, Kind::Blob, b"not written").unwrap();
        write_index(&repo.git_dir, &[("note.txt", missing, Flags::empty(), Mode::FILE)]);
        assert!(capture(&repo).is_err(), "missing blob was accepted");
    }

    #[test]
    fn snapshot_refuses_index_with_excessive_cache_tree_depth() {
        let fixture = RepoFixture::new();
        fixture.stage(&[("note.txt", b"text\n")]);
        let repo = fixture.repo();
        assert!(capture(&repo).is_ok());
        let path = repo.git_dir.join("index");
        let mut bytes = fs::read(&path).unwrap();
        bytes.truncate(bytes.len() - HashKind::Sha1.len_in_bytes());

        // A checksum-valid optional TREE extension well beyond the tree walk limit.
        let mut cache = b"\0-1 1\n".to_vec();
        for _ in 0..256 {
            cache.extend_from_slice(b"nested\0-1 1\n");
        }
        cache.extend_from_slice(b"nested\0-1 0\n");
        bytes.extend_from_slice(b"TREE");
        bytes.extend_from_slice(&(cache.len() as u32).to_be_bytes());
        bytes.extend_from_slice(&cache);
        let mut hasher = gix_index::hash::hasher(HashKind::Sha1);
        hasher.update(&bytes);
        bytes.extend_from_slice(hasher.try_finalize().unwrap().as_slice());
        fs::write(path, bytes).unwrap();

        assert!(capture(&repo).is_err());
    }

    #[test]
    fn snapshot_enforces_total_added_limit_without_truncation() {
        const LIMIT: usize = 2 * 1024 * 1024;
        let fixture = RepoFixture::new();
        let repo = fixture.repo();
        let mut half = vec![b'x'; LIMIT / 2];
        half[LIMIT / 2 - 1] = b'\n';
        fixture.stage(&[("a.txt", &half), ("b.txt", &half)]);
        assert_eq!(capture(&repo).unwrap().added.len(), LIMIT);
        fixture.stage(&[("a.txt", &half), ("b.txt", &half), ("c.txt", b"\n")]);
        assert!(capture(&repo).is_err(), "oversize staged additions were accepted");
    }
}
