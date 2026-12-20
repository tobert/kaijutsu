//! Read live Markdown from the kernel's skills mount. A skill is data, never a tool.

use std::io::Read;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail, ensure};
use kaijutsu_types::PrincipalId;
use rustix::fs::{Dir, Mode, OFlags, open, openat};
use serde::Serialize;

use crate::kernel::Kernel;
use crate::mcp::CallContext;

const MOUNT: &str = "/config/skills";
const MAX_BYTES: u64 = 64 * 1024;
const MAX_SKILLS: usize = 128;

#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
pub struct SkillMetadata {
    pub name: String,
    pub description: String,
    pub uri: String,
}

impl Kernel {
    async fn skill_catalog(&self, caller: &CallContext) -> Result<SkillCatalog> {
        ensure!(caller.kernel_id == self.id() && caller.inv.principal_id != PrincipalId::system(),
            "skills require a caller authenticated to this kernel");
        let path = Path::new(MOUNT);
        let root = self.vfs().owner_of(path).await
            .filter(|(mount, _)| mount == path)
            .and_then(|(_, backend)| backend.real_root())
            .context("/config/skills needs a host directory mount")?;
        Ok(SkillCatalog::new(root))
    }

    pub async fn list_skills(&self, caller: &CallContext) -> Result<Vec<SkillMetadata>> {
        let catalog = self.skill_catalog(caller).await?;
        tokio::task::spawn_blocking(move || catalog.list()).await?
    }

    pub async fn read_skill(&self, caller: &CallContext, key: &str) -> Result<String> {
        let catalog = self.skill_catalog(caller).await?;
        let key = key.to_owned();
        tokio::task::spawn_blocking(move || catalog.read(&key)).await?
    }
}

pub struct SkillCatalog {
    root: PathBuf,
}

impl SkillCatalog {
    pub fn new(root: PathBuf) -> Self {
        Self { root }
    }

    pub fn list(&self) -> Result<Vec<SkillMetadata>> {
        self.scan(None).map(|(entries, _)| entries)
    }

    pub fn read(&self, key: &str) -> Result<String> {
        self.scan(Some(key))?.1.context("unknown skill; use an exact name or URI from `kj skill list`")
    }

    // Select from the same scan that validates the catalog. Never convert the
    // caller's key into a path or reopen a file after checking its metadata.
    fn scan(&self, key: Option<&str>) -> Result<(Vec<SkillMetadata>, Option<String>)> {
        let flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
        let root = open(&self.root, flags | OFlags::DIRECTORY, Mode::empty())
            .context("cannot open /config/skills")?;
        let mut entries = Vec::new();
        let mut selected = None;
        for entry in Dir::read_from(&root)? {
            let entry = entry?;
            let name = entry.file_name().to_str()?;
            if name.starts_with('.') || entry.file_type() == rustix::fs::FileType::RegularFile {
                continue;
            }
            ensure!(valid_slug(name), "invalid skill directory name");
            ensure!(entries.len() < MAX_SKILLS, "skill catalog exceeds {MAX_SKILLS} entries");
            let dir = openat(&root, name, flags | OFlags::DIRECTORY, Mode::empty())
                .with_context(|| format!("{name}: expected a directory, not a link"))?;
            let fd = openat(&dir, "SKILL.md", flags | OFlags::NONBLOCK, Mode::empty())
                .with_context(|| format!("{name}: cannot open SKILL.md without following links"))?;
            let file = std::fs::File::from(fd);
            ensure!(file.metadata()?.is_file(), "{name}: expected a regular SKILL.md");
            let mut text = String::new();
            file.take(MAX_BYTES + 1).read_to_string(&mut text)?;
            ensure!(text.len() as u64 <= MAX_BYTES, "{name}: SKILL.md exceeds 64 KiB");
            let metadata = parse(name, &text).with_context(|| format!("{name}: invalid SKILL.md"))?;
            if key == Some(name) || key == Some(metadata.uri.as_str()) {
                selected = Some(text);
            }
            entries.push(metadata);
        }
        entries.sort_by(|a, b| a.name.cmp(&b.name));
        ensure!(!entries.windows(2).any(|pair| pair[0].name == pair[1].name), "duplicate skill name");
        Ok((entries, selected))
    }
}

fn valid_slug(name: &str) -> bool {
    (1..=64).contains(&name.len()) && name.split('-').all(|s| {
        !s.is_empty() && s.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
    })
}

// Accept only the two single-line fields in the portable subset. Reject
// repeated or unknown fields instead of guessing which value a client sees.
fn parse(slug: &str, text: &str) -> Result<SkillMetadata> {
    let mut lines = text.lines();
    ensure!(lines.next() == Some("---"), "missing frontmatter");
    let mut name = None;
    let mut description = None;
    for _ in 0..2 {
        let (field, value) = lines.next().and_then(|s| s.split_once(": ")).context("expected name and description")?;
        match field {
            "name" => name = Some(value),
            "description" => description = Some(value.trim()),
            _ => bail!("expected name and description"),
        }
    }
    ensure!(name == Some(slug), "name must match the directory");
    let description = description.context("missing description")?;
    ensure!((1..=1024).contains(&description.chars().count()) && !description.chars().any(char::is_control),
        "description must be 1–1024 printable characters");
    ensure!(lines.next() == Some("---") && lines.any(|line| !line.trim().is_empty()), "expected Markdown after frontmatter");
    Ok(SkillMetadata {
        name: slug.to_owned(),
        description: description.to_owned(),
        uri: format!("kj://skills/{slug}/SKILL.md"),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::os::unix::fs::symlink;

    const DOC: &str = "---\nname: inspect\ndescription: Check the result.\n---\n# Inspect\n";

    #[test]
    fn exact_keys_only_and_live_validation() {
        let root = tempfile::tempdir().unwrap();
        let catalog = SkillCatalog::new(root.path().to_owned());
        let dir = root.path().join("inspect");
        fs::create_dir(&dir).unwrap();
        let file = dir.join("SKILL.md");
        fs::write(&file, DOC).unwrap();
        let uri = catalog.list().unwrap().remove(0).uri;
        assert_eq!(catalog.read(&uri).unwrap(), DOC);
        for key in ["ins", "Inspect", "../inspect", "/inspect", "inspect/SKILL.md", "kj://skills/inspect/SKILL.md?x", "kj://skills/%69nspect/SKILL.md"] {
            assert!(catalog.read(key).is_err(), "{key}");
        }
        for invalid in [DOC.replace("inspect", "other"), DOC.replace("description:", "name:"),
            DOC.replace("# Inspect", ""), DOC.replace("# Inspect", &"x".repeat(MAX_BYTES as usize))] {
            fs::write(&file, invalid).unwrap();
            assert!(catalog.list().is_err());
            assert!(catalog.read(&uri).is_err());
        }
    }

    #[test]
    fn direct_read_revalidates_siblings_without_relying_on_a_prior_listing() {
        let root = tempfile::tempdir().unwrap();
        let catalog = SkillCatalog::new(root.path().to_owned());
        for slug in ["inspect", "other"] {
            let dir = root.path().join(slug);
            fs::create_dir(&dir).unwrap();
            fs::write(dir.join("SKILL.md"), DOC).unwrap();
        }
        // The second entry claims the first entry's name.
        let uri = "kj://skills/inspect/SKILL.md";
        assert!(catalog.read(uri).is_err());
        assert!(catalog.list().is_err());
        fs::write(root.path().join("other/SKILL.md"), DOC.replace("inspect", "other")).unwrap();
        assert_eq!(catalog.read(uri).unwrap(), DOC);
    }

    #[test]
    fn neither_directory_nor_file_links_can_publish_outside_text() {
        let root = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let catalog = SkillCatalog::new(root.path().to_owned());
        let dir = root.path().join("inspect");
        let file = outside.path().join("SKILL.md");
        fs::write(&file, DOC).unwrap();
        symlink(outside.path(), &dir).unwrap();
        assert!(catalog.read("inspect").is_err());
        fs::remove_file(&dir).unwrap();
        fs::create_dir(&dir).unwrap();
        symlink(&file, dir.join("SKILL.md")).unwrap();
        assert!(catalog.list().is_err());
        assert!(catalog.read("inspect").is_err());
    }
}
