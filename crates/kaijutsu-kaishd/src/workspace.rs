use std::fs::File;
use std::io::{self, Read};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail, ensure};

pub(crate) struct Workspace {
    root: File,
    path: PathBuf,
    pub(crate) deny_git: bool,
}

impl Workspace {
    pub(crate) fn open(path: &Path, deny_git: bool) -> Result<Self> {
        let path = path.canonicalize()?;
        let root = Self::directory(&path)?;
        Ok(Self { root, path, deny_git })
    }

    #[cfg(target_os = "linux")]
    fn directory(path: &Path) -> io::Result<File> {
        use rustix::fs::{CWD, Mode, OFlags, ResolveFlags, openat2};
        Ok(File::from(openat2(
            CWD, path, OFlags::DIRECTORY | OFlags::CLOEXEC | OFlags::RDONLY,
            Mode::empty(), ResolveFlags::NO_SYMLINKS,
        )?))
    }

    #[cfg(not(target_os = "linux"))]
    fn directory(_: &Path) -> io::Result<File> {
        Err(io::Error::other("workspace confinement requires Linux openat2"))
    }

    pub(crate) fn admit(&self, command: &str) -> Result<fn(&Self) -> Result<String>> {
        match command {
            "pwd" => Ok(|root| Ok(format!("{}\n", root.path.display()))),
            "cat .kaishd-sentinel" => Ok(|root| root.read(".kaishd-sentinel", 8192).context("cannot read sentinel")),
            "git rev-parse HEAD" if !self.deny_git => Ok(Self::head),
            _ => bail!("command denied by provider policy"),
        }
    }

    #[cfg(test)]
    pub(crate) fn run(&self, command: &str) -> Result<String> {
        self.admit(command)?(self)
    }

    #[cfg(target_os = "linux")]
    fn file(&self, path: &str) -> io::Result<File> {
        use rustix::fs::{Mode, OFlags, ResolveFlags, openat2};
        use std::os::unix::fs::MetadataExt;

        let file = File::from(openat2(
            &self.root, path,
            OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NONBLOCK | OFlags::NOCTTY,
            Mode::empty(),
            ResolveFlags::BENEATH | ResolveFlags::NO_SYMLINKS | ResolveFlags::NO_XDEV,
        )?);
        let meta = file.metadata()?;
        if !meta.is_file() || meta.nlink() != 1 {
            return Err(io::Error::other("expected a regular file with one link"));
        }
        Ok(file)
    }

    #[cfg(not(target_os = "linux"))]
    fn file(&self, _: &str) -> io::Result<File> {
        Err(io::Error::other("workspace confinement unavailable"))
    }

    fn read(&self, path: &str, limit: u64) -> io::Result<String> {
        let mut text = String::new();
        self.file(path)?.take(limit + 1).read_to_string(&mut text)?;
        if text.len() as u64 > limit {
            return Err(io::Error::other("file exceeds read limit"));
        }
        Ok(text)
    }

    // Read only the files-backend refs. Git discovery, config, alternates and
    // linked worktrees can all point outside the registered directory.
    fn head(&self) -> Result<String> {
        let head = self.read(".git/HEAD", 4096)?;
        let Some(name) = head.trim_end().strip_prefix("ref: ") else {
            return oid(head.trim_end());
        };
        ensure!(name.starts_with("refs/heads/") && !name.contains("..")
            && name.split('/').all(|s| !s.is_empty() && !s.starts_with('.')
                && s.bytes().all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))),
            "unsupported HEAD reference");
        match self.read(&format!(".git/{name}"), 128) {
            Ok(value) => return oid(value.trim_end()),
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(e.into()),
        }
        let packed = self.read(".git/packed-refs", 1024 * 1024)?;
        for line in packed.lines() {
            if let Some((value, reference)) = line.split_once(' ') && reference == name {
                return oid(value);
            }
        }
        bail!("HEAD reference not found")
    }
}

fn oid(value: &str) -> Result<String> {
    ensure!(matches!(value.len(), 40 | 64) && value.bytes().all(|b| b.is_ascii_hexdigit()),
        "invalid HEAD object ID");
    Ok(format!("{}\n", value.to_ascii_lowercase()))
}
