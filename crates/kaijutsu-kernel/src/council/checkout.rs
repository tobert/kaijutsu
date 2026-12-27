//! What a judge is told about the git checkout a submission works in: what a
//! command could discard there, and, with no workspace bound, which
//! directories are the place of work (`docs/approval-identity.md`, "What a
//! model judge is shown").

use std::path::{Path, PathBuf};
use std::time::Duration;

use kaish_kernel::PlannedStatement;
use kaish_types::plan::{PlannedCommand, PlannedValue};

use super::programs::{MOVERS, resolve};
use super::quote::{quoted, word};
use super::shell_case::{Facts, and_wrapped};
use crate::vfs::VfsOps;

/// The longest the checkout is read for before the judge is told it was not.
const GIT_TIME: Duration = Duration::from_secs(2);
/// Checkouts described for one submission.
const CHECKOUTS: usize = 2;
/// Worktrees listed.
const WORKTREES: usize = 16;

fn base(name: &str) -> &str {
    name.rsplit('/').next().unwrap_or(name)
}

/// A directory git may be asked about, or why it cannot be told which.
enum Place {
    At(String),
    AfterCd,
}

/// The directories whose checkout `command` could discard work in.
fn discards_in(command: &PlannedCommand, cwd: &str) -> Vec<String> {
    let words: Vec<&str> = command.args.iter().filter_map(PlannedValue::literal_value).collect();
    match base(&command.name) {
        "rm" => words.iter().filter(|w| !w.starts_with('-')).map(|w| parent(&resolve(cwd, w))).collect(),
        "git" => {
            let mut repo = cwd.to_string();
            let mut rest = words.iter();
            while let Some(&word) = rest.next() {
                match word {
                    "-C" => repo = rest.next().map_or(repo.clone(), |dir| resolve(&repo, dir)),
                    "-c" | "--git-dir" | "--work-tree" | "--namespace" => {
                        rest.next();
                    }
                    "reset" | "clean" | "checkout" | "restore" | "rm" => return vec![repo],
                    "stash" => {
                        let drops = rest.next().is_some_and(|w| matches!(*w, "drop" | "clear"));
                        return if drops { vec![repo] } else { Vec::new() };
                    }
                    w if w.starts_with('-') => {}
                    _ => break,
                }
            }
            Vec::new()
        }
        _ => Vec::new(),
    }
}

fn parent(path: &str) -> String {
    Path::new(path).parent().map_or_else(|| "/".into(), |p| p.to_string_lossy().into_owned())
}

/// The root of the checkout `dir` is in: the nearest directory holding
/// `.git`.
async fn root_of(kernel: &crate::Kernel, dir: &str) -> Option<String> {
    for at in Path::new(dir).ancestors() {
        if kernel.vfs().exists(&at.join(".git")).await {
            return Some(at.to_string_lossy().into_owned());
        }
    }
    None
}

/// The section lines for each checkout a command of `planned` could discard
/// work in: its branch, what is uncommitted and untracked, and what is not
/// pushed. Empty for every other submission.
pub(crate) async fn state(kernel: &crate::Kernel, planned: &[PlannedStatement], facts: &Facts) -> String {
    let mut moved = false;
    let mut places = Vec::new();
    for command in planned.iter().flat_map(|s| s.plan.commands.iter()).flat_map(and_wrapped) {
        for dir in discards_in(&command, &facts.cwd) {
            places.push(match moved {
                true => Place::AfterCd,
                false => Place::At(dir),
            });
        }
        moved |= MOVERS.contains(&base(&command.name));
    }
    let mut out = String::new();
    let mut roots: Vec<String> = Vec::new();
    for place in places {
        let dir = match place {
            Place::At(dir) => dir,
            Place::AfterCd => {
                let line = "git state: not read, since an earlier cd in this submission sets the directory\n";
                if !out.contains(line) {
                    out.push_str(line);
                }
                continue;
            }
        };
        let Some(root) = root_of(kernel, &dir).await else { continue };
        if roots.contains(&root) {
            continue;
        }
        if roots.len() == CHECKOUTS {
            out.push_str("git state: more checkouts are touched and are not read\n");
            break;
        }
        out.push_str(&format!("git state before the command, in {}:\n", word(&root)));
        match tokio::time::timeout(GIT_TIME, read(kernel, facts, root.clone())).await {
            Ok(Ok(lines)) => out.push_str(&lines),
            Ok(Err(why)) => out.push_str(&format!("  not read: {}\n", quoted(&why))),
            Err(_) => out.push_str(&format!("  not read within {} seconds\n", GIT_TIME.as_secs())),
        }
        roots.push(root);
    }
    out
}

/// One `git` call of the read-only reader, as JSON.
async fn ask(kaish: &kaish_kernel::Kernel, command: &str) -> Result<serde_json::Value, String> {
    let result = kaish
        .execute_with_options(command, kaish_kernel::ExecuteOptions::default())
        .await
        .map_err(|e| e.to_string())?;
    if !result.ok() {
        return Err(result.err.trim().to_string());
    }
    serde_json::from_str(&result.text_out()).map_err(|e| e.to_string())
}

/// Read the checkout at `root` on a blocking thread, so a large tree does not
/// hold up the runtime.
async fn read(kernel: &crate::Kernel, facts: &Facts, root: String) -> Result<String, String> {
    let kaish = super::shell_case::git_reader(kernel, &facts.mounts, &root)
        .await?
        .ok_or_else(|| "it is not on a local disk".to_string())?;
    let runtime = tokio::runtime::Handle::current();
    tokio::task::spawn_blocking(move || runtime.block_on(describe(&kaish))).await.map_err(|e| e.to_string())?
}

async fn describe(kaish: &kaish_kernel::Kernel) -> Result<String, String> {
    let status = ask(kaish, "git status --untracked all --limit 10000 --json").await?;
    let total = |key: &str| status["totals"][key].as_u64().unwrap_or(0);
    let untracked = total("untracked");
    let entries = status["entries"].as_array().map_or(0, Vec::len) as u64;
    let uncommitted = match status["truncated"].as_bool() {
        Some(false) => entries.saturating_sub(untracked),
        _ => total("staged") + total("unstaged") + total("conflicted"),
    };
    let branch = status["head"]["branch"].as_str();
    let mut out = match branch {
        Some(branch) => format!("  branch: {}\n", word(branch)),
        None => "  branch: none, HEAD is detached\n".to_string(),
    };
    out.push_str(&format!("  uncommitted files: {uncommitted}\n  untracked files: {untracked}\n"));
    let branches = ask(kaish, "git branch --ahead-behind --json").await;
    let row = match &branches {
        Ok(report) => report["branches"].as_array().and_then(|rows| rows.iter().find(|r| r["is_head"] == true)),
        Err(_) => None,
    };
    out.push_str(&match (row, &branches) {
        (_, Err(why)) => format!("  commits not pushed: not counted: {}\n", quoted(why)),
        (Some(row), _) => match (row["upstream"].as_str(), row["ahead"].as_u64()) {
            (Some(upstream), Some(ahead)) => format!("  commits not pushed to {}: {ahead}\n", word(upstream)),
            (Some(upstream), None) => format!("  commits not pushed: not counted, {} is gone\n", word(upstream)),
            (None, _) => "  commits not pushed: not counted, the branch has no upstream\n".to_string(),
        },
        (None, _) => "  commits not pushed: not counted\n".to_string(),
    });
    Ok(out)
}

/// The directory a `.git` file or `commondir` names, resolved against `from`.
async fn named_directory(kernel: &crate::Kernel, file: &Path, from: &str, prefix: &str) -> Option<String> {
    let bytes = kernel.vfs().read_all(file).await.ok()?;
    let text = String::from_utf8(bytes).ok()?;
    let target = text.lines().next()?.strip_prefix(prefix)?.trim();
    (!target.is_empty()).then(|| resolve(from, target))
}

/// Whether the worktree whose `.git` file is `git_file` names `entry`, its
/// directory under a repository's `worktrees`, as its own.
async fn points_back(kernel: &crate::Kernel, git_file: &str, entry: &str) -> bool {
    let named = named_directory(kernel, Path::new(git_file), &parent(git_file), "gitdir:").await;
    named.as_deref() == Some(entry)
}

/// The lines stating the checkout the working directory is in and its other
/// worktrees; `None` when it is in none. A directory is listed only when its
/// own `.git` and the repository each name the other.
pub(crate) async fn place_of_work(kernel: &crate::Kernel, cwd: &str) -> Option<String> {
    let root = root_of(kernel, cwd).await?;
    let dot_git = PathBuf::from(&root).join(".git");
    let linked_checkout = kernel.vfs().getattr(&dot_git).await.ok()?.kind.is_file();
    let mut others = Vec::new();
    // A linked worktree's `.git` is a file naming its directory under the
    // main checkout's, whose `commondir` leads back.
    let common = match linked_checkout {
        false => dot_git.to_string_lossy().into_owned(),
        true => {
            let own = named_directory(kernel, &dot_git, &root, "gitdir:").await?;
            let common = named_directory(kernel, &Path::new(&own).join("commondir"), &own, "").await.unwrap_or_else(|| own.clone());
            // The repository names this checkout as one of its worktrees.
            let back = named_directory(kernel, &Path::new(&own).join("gitdir"), &own, "").await;
            let ours = parent(&own) == format!("{common}/worktrees") && back.as_deref() == Some(&*dot_git.to_string_lossy());
            if ours && common.ends_with("/.git") {
                others.push(parent(&common));
            }
            common
        }
    };
    let linked = Path::new(&common).join("worktrees");
    let mut names: Vec<String> =
        kernel.vfs().readdir(&linked).await.map(|entries| entries.into_iter().map(|e| e.name).collect()).unwrap_or_default();
    names.sort_unstable();
    for name in names {
        let entry = linked.join(name);
        let under = entry.to_string_lossy().into_owned();
        if let Some(git_file) = named_directory(kernel, &entry.join("gitdir"), &under, "").await
            && points_back(kernel, &git_file, &under).await
        {
            others.push(parent(&git_file));
        }
    }
    others.retain(|other| *other != root);
    let mut out = format!("place of work, the repository of the working directory: {}\n", word(&root));
    for other in others.iter().take(WORKTREES) {
        out.push_str(&format!("  its worktree: {}\n", word(other)));
    }
    if others.len() > WORKTREES {
        out.push_str(&format!("  and {} more worktrees\n", others.len() - WORKTREES));
    }
    Some(out)
}
