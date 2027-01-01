use std::time::Duration;

use kaijutsu_cas::ContentHash;
use kaijutsu_client::{KernelHandle, rpc::KjExecutionResult};
use kaijutsu_types::ContextId;

pub(crate) fn artifact_slug(artifact_ref: &str) -> Option<&str> {
    let slug = artifact_ref.strip_prefix("artifact:")?;
    let (id, revision) = slug.split_once('@')?;
    if id.len() != 32 || !id.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)) {
        return None;
    }
    let number = revision.parse::<i64>().ok()?;
    (number > 0 && number.to_string() == revision).then_some(slug)
}

/// The only context and artifact revision this reader can request.
#[derive(Clone)]
pub struct Preview {
    context: ContextId,
    artifact_ref: String,
}

impl Preview {
    pub fn new(context: ContextId, artifact_ref: &str) -> Option<Self> {
        artifact_slug(artifact_ref)?;
        Some(Self { context, artifact_ref: artifact_ref.into() })
    }

    pub fn artifact_ref(&self) -> &str {
        &self.artifact_ref
    }

    /// Read the configured revision or return no preview. Never retry via a different route.
    pub async fn read(&self, kernel: &KernelHandle) -> Option<String> {
        tokio::time::timeout(Duration::from_secs(5), async {
            let mut argv = ["artifact".into(), "info".into(), self.artifact_ref.clone()];
            let info = kernel.execute_kj_quiet(self.context, &argv).await.ok()?;
            let (size, hash) = parse_info(&self.artifact_ref, &info)?;
            argv[1] = "get".into();
            let get = kernel.execute_kj_quiet(self.context, &argv).await.ok()?;
            verify_body(size, &hash, get)
        }).await.ok().flatten()
    }
}

pub(crate) const MAX_PREVIEW_BYTES: usize = 6 * 1024;

fn terminal_success(result: &KjExecutionResult) -> bool {
    result.exit_code == 0 && result.stderr.is_empty()
        && result.command_block_id.is_none() && result.latch.is_none()
}

fn parse_info(reference: &str, info: &KjExecutionResult) -> Option<(usize, ContentHash)> {
    if !terminal_success(info) {
        return None;
    }
    let data = info.data.as_ref()?;
    if data.get("ref")?.as_str()? != reference
        || !matches!(data.get("mime_type")?.as_str()?, "text/plain" | "text/markdown")
    {
        return None;
    }
    let size = usize::try_from(data.get("size_bytes")?.as_u64()?).ok()?;
    if size > MAX_PREVIEW_BYTES {
        return None;
    }
    Some((size, data.get("hash")?.as_str()?.parse().ok()?))
}

fn verify_body(size: usize, hash: &ContentHash, get: KjExecutionResult) -> Option<String> {
    if !terminal_success(&get) || get.data.is_some() || size > MAX_PREVIEW_BYTES {
        return None;
    }
    let mut body = get.stdout;
    if body.len() != size {
        // The command appends one LF only to nonempty text without a final LF.
        let original = body.strip_suffix('\n')?;
        if original.len() != size || original.is_empty() || original.ends_with('\n') {
            return None;
        }
        body.truncate(size);
    }
    (ContentHash::from_data(body.as_bytes()) == *hash).then_some(body)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const REF: &str = "artifact:0123456789abcdef0123456789abcdef@3";

    fn result(stdout: &str) -> KjExecutionResult {
        KjExecutionResult {
            exit_code: 0, stdout: stdout.into(), stderr: String::new(),
            command_block_id: None, latch: None, data: None,
        }
    }

    fn info(text: &str, mime: &str) -> KjExecutionResult {
        let mut info = result("human output is not metadata");
        info.data = Some(json!({
            "ref": REF, "mime_type": mime, "size_bytes": text.len(),
            "hash": ContentHash::from_data(text.as_bytes()),
        }));
        info
    }

    #[test]
    fn accepts_only_a_full_canonical_artifact_revision() {
        let context = ContextId::new();
        assert_eq!(Preview::new(context, REF).unwrap().artifact_ref(), REF);
        for invalid in [
            "artifact:01234567@3", "artifact:0123456789abcdef0123456789abcdef",
            "artifact:0123456789abcdef0123456789ABCDEF@3", "artifact:0123456789abcdef0123456789abcdef@0",
            "artifact:0123456789abcdef0123456789abcdef@03", "artifact:0123456789abcdef0123456789abcdef@+3",
            "artifact:0123456789abcdef0123456789abcdef@9223372036854775808", "0123456789abcdef0123456789abcdef@3",
        ] {
            assert!(Preview::new(context, invalid).is_none(), "{invalid}");
        }
    }

    #[test]
    fn info_requires_pinned_structured_text_metadata_within_the_byte_cap() {
        let limit = "é".repeat(3072);
        for mime in ["text/plain", "text/markdown"] {
            let value = info(&limit, mime);
            assert_eq!(parse_info(REF, &value), Some((6144, ContentHash::from_data(limit.as_bytes()))));
        }
        let mut value = info(&limit, "text/plain");
        value.exit_code = 1;
        assert!(parse_info(REF, &value).is_none());
        assert!(parse_info(REF, &info(&format!("{limit}x"), "text/plain")).is_none());
        assert!(parse_info(REF, &info("fixture", "text/html")).is_none());
        assert!(parse_info(REF, &result("ref:       artifact:0123456789abcdef0123456789abcdef@3")).is_none());
        let mut value = info("fixture", "text/plain");
        value.data.as_mut().unwrap()["ref"] = json!("artifact:0123456789abcdef0123456789abcdef@4");
        assert!(parse_info(REF, &value).is_none());
        let mut value = info("fixture", "text/plain");
        value.data.as_mut().unwrap()["hash"] = json!("not-a-digest");
        assert!(parse_info(REF, &value).is_none());
    }

    #[test]
    fn get_verifies_text_and_only_repairs_the_transport_newline() {
        for (stored, stdout) in [("", ""), ("Résumé\n", "Résumé\n"), ("Résumé", "Résumé\n"), ("preview\r\n\n", "preview\r\n\n")] {
            let hash = ContentHash::from_data(stored.as_bytes());
            assert_eq!(verify_body(stored.len(), &hash, result(stdout)).as_deref(), Some(stored));
        }
        let stored = "preview\n";
        let hash = ContentHash::from_data(stored.as_bytes());
        for invalid in ["previe", "previex\n", "preview\n\n", "8 bytes text/plain"] {
            assert!(verify_body(stored.len(), &hash, result(invalid)).is_none(), "{invalid:?}");
        }
        let mut refused = result(stored);
        refused.exit_code = 1;
        assert!(verify_body(stored.len(), &hash, refused).is_none());
    }
}
