//! Outgoing MCP bridge for curated kernel skills (SEP-2640).
//!
//! The bridge may publish only what an authorized connected typed client returns;
//! it never reads bridge-local files, runs shell commands, or consults an
//! external/remote registry. Tests live here so they can use the crate-private
//! typed-client seam.

use std::collections::HashSet;
use std::future::Future;
use std::pin::Pin;

use kaijutsu_client::{ActorHandle, CallError, SkillMetadata};
use rmcp::ErrorData as McpError;
use rmcp::model::{
    GetSkillResult, ListSkillsResult, Resource, Skill, SkillFrontmatter, SkillResources,
};

const SKILL_URI_PREFIX: &str = "kj://skills/";
const SKILL_MD_SUFFIX: &str = "/SKILL.md";
const MARKDOWN_MIME_TYPE: &str = "text/markdown";
const MAX_DESCRIPTION_CHARS: usize = 1024;

/// One curated kernel skill as reported by the connected typed client.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct SkillEntry {
    pub name: String,
    pub description: String,
    pub uri: String,
}

/// Boxed future returned by [`SkillsClient`] methods.
pub(crate) type SkillsFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Crate-private seam over the connected typed kernel client's skills API.
///
/// Production implements this for `ActorHandle`; tests substitute a synthetic
/// client. Kept crate-private so no public constructor can publish bridge-local
/// files or bypass the authorized typed connection.
pub(crate) trait SkillsClient: Send + Sync + 'static {
    fn list_skills(&self) -> SkillsFuture<'_, Result<Vec<SkillEntry>, CallError>>;
    fn read_skill<'a>(&'a self, key: &'a str) -> SkillsFuture<'a, Result<String, CallError>>;
}

impl SkillsClient for ActorHandle {
    fn list_skills(&self) -> SkillsFuture<'_, Result<Vec<SkillEntry>, CallError>> {
        let actor = self.clone();
        Box::pin(async move {
            ActorHandle::list_skills(&actor).await.map(|skills| {
                skills
                    .into_iter()
                    .map(|SkillMetadata { name, description, uri }| SkillEntry {
                        name,
                        description,
                        uri,
                    })
                    .collect()
            })
        })
    }

    fn read_skill<'a>(&'a self, key: &'a str) -> SkillsFuture<'a, Result<String, CallError>> {
        let actor = self.clone();
        let key = key.to_string();
        Box::pin(async move { ActorHandle::read_skill(&actor, &key).await })
    }
}

fn valid_slug(slug: &str) -> bool {
    (1..=64).contains(&slug.len())
        && slug.split('-').all(|part| {
            !part.is_empty()
                && part
                    .bytes()
                    .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit())
        })
}

fn parse_skill_uri(uri: &str) -> Option<&str> {
    let rest = uri.strip_prefix(SKILL_URI_PREFIX)?;
    let slug = rest.strip_suffix(SKILL_MD_SUFFIX)?;
    valid_slug(slug).then_some(slug)
}

/// True for the `kj://skills` namespace, including malformed URIs that must
/// be rejected as skill URIs instead of falling through to generic resources.
pub(crate) fn is_skill_uri_namespace(uri: &str) -> bool {
    uri == "kj://skills" || uri.starts_with(SKILL_URI_PREFIX)
}

fn validate_entry(entry: &SkillEntry) -> Result<(), String> {
    let Some(slug) = parse_skill_uri(&entry.uri) else {
        return Err(format!(
            "skill URI {:?} is not canonical kj://skills/<slug>/SKILL.md",
            entry.uri
        ));
    };
    if !valid_slug(&entry.name) {
        return Err(format!("invalid skill name {:?}", entry.name));
    }
    if entry.name != slug {
        return Err(format!(
            "skill name {:?} does not match URI {:?}",
            entry.name, entry.uri
        ));
    }
    let description_len = entry.description.chars().count();
    if !(1..=MAX_DESCRIPTION_CHARS).contains(&description_len)
        || entry.description.chars().any(char::is_control)
    {
        return Err(format!(
            "skill {:?} description must be 1-{MAX_DESCRIPTION_CHARS} printable characters",
            entry.name
        ));
    }
    Ok(())
}

fn validate_catalog(entries: Vec<SkillEntry>) -> Result<Vec<SkillEntry>, String> {
    let mut seen_uris = HashSet::with_capacity(entries.len());
    let mut seen_names = HashSet::with_capacity(entries.len());
    for entry in &entries {
        validate_entry(entry)?;
        if !seen_uris.insert(entry.uri.as_str()) {
            return Err(format!("duplicate skill URI {:?}", entry.uri));
        }
        if !seen_names.insert(entry.name.as_str()) {
            return Err(format!("duplicate skill name {:?}", entry.name));
        }
    }
    Ok(entries)
}

fn manifest_for(entry: &SkillEntry) -> Skill {
    Skill::new(
        entry.uri.clone(),
        SkillFrontmatter::new(entry.name.clone(), entry.description.clone()),
        SkillResources::Dynamic,
    )
}

fn resource_for(entry: &SkillEntry) -> Resource {
    Resource::new(entry.uri.clone(), entry.name.clone())
        .with_description(entry.description.clone())
        .with_mime_type(MARKDOWN_MIME_TYPE)
}

fn is_unknown_skill_error(message: &str) -> bool {
    message.to_ascii_lowercase().contains("unknown skill")
}

fn map_skills_error(action: &str, error: CallError) -> McpError {
    let detail = error.to_string();
    match error {
        CallError::Refused(_) => McpError::internal_error(
            format!("skills {action} denied: {detail}"),
            None,
        ),
        CallError::NotReady(_)
        | CallError::PermanentlyFailed(_)
        | CallError::Timeout(_)
        | CallError::Shutdown => McpError::internal_error(
            format!("skills {action} unavailable: {detail}"),
            None,
        ),
        CallError::Rpc(_) | CallError::Vfs { .. } => McpError::internal_error(
            format!("skills {action} failed: {detail}"),
            None,
        ),
    }
}

impl crate::KaijutsuMcp {
    /// Test seam: inject a synthetic typed client without touching the network.
    #[cfg(test)]
    pub(crate) fn with_test_skills(
        mut self,
        skills: std::sync::Arc<dyn SkillsClient>,
    ) -> Self {
        self.skills = Some(skills);
        self
    }

    async fn skill_entries(&self) -> Result<Vec<SkillEntry>, McpError> {
        let Some(client) = self.skills.as_ref() else {
            return Err(McpError::internal_error(
                "skills require a connected typed kernel client",
                None,
            ));
        };
        self.bind_for_skills().await?;
        let entries = client
            .list_skills()
            .await
            .map_err(|error| map_skills_error("list", error))?;
        validate_catalog(entries).map_err(|message| {
            McpError::internal_error(format!("invalid kernel skill catalog: {message}"), None)
        })
    }

    /// Resources advertised in `resources/list`. A failing or malformed
    /// skills source omits every skill while ordinary kernel resources remain.
    pub(crate) async fn skill_resources(&self) -> Vec<Resource> {
        if self.skills.is_none() {
            return Vec::new();
        }
        match self.skill_entries().await {
            Ok(entries) => entries.iter().map(resource_for).collect(),
            Err(error) => {
                tracing::warn!(?error, "omitting kernel skills from resources/list");
                Vec::new()
            }
        }
    }

    /// SEP-2640 `skills/list`: the validated catalog as manifests.
    pub(crate) async fn list_skill_manifests(&self) -> Result<ListSkillsResult, McpError> {
        let entries = self.skill_entries().await?;
        Ok(ListSkillsResult::with_all_items(
            entries.iter().map(manifest_for).collect(),
        ))
    }

    /// SEP-2640 `skills/get`: one manifest from the validated catalog.
    pub(crate) async fn get_skill_manifest(&self, uri: &str) -> Result<GetSkillResult, McpError> {
        if parse_skill_uri(uri).is_none() {
            return Err(McpError::invalid_params(
                format!("Invalid skill URI: {uri}"),
                None,
            ));
        }
        let entries = self.skill_entries().await?;
        let entry = entries
            .into_iter()
            .find(|entry| entry.uri == uri)
            .ok_or_else(|| {
                McpError::invalid_params(format!("Unknown skill URI: {uri}"), None)
            })?;
        Ok(GetSkillResult::new(manifest_for(&entry)))
    }

    /// The kernel validates every catalog entry in the same scan that selects
    /// this document. A separate list RPC would check a different snapshot.
    pub(crate) async fn read_skill_resource(&self, uri: &str) -> Result<String, McpError> {
        if parse_skill_uri(uri).is_none() {
            return Err(McpError::invalid_params(
                format!("Invalid skill URI: {uri}"),
                None,
            ));
        }
        let Some(client) = self.skills.as_ref() else {
            return Err(McpError::invalid_params(
                format!("Unknown resource URI: {uri}"),
                None,
            ));
        };
        self.bind_for_skills().await?;
        match client.read_skill(uri).await {
            Ok(document) => Ok(document),
            Err(CallError::Rpc(message)) if is_unknown_skill_error(&message) => Err(
                McpError::invalid_params(format!("Unknown skill URI: {uri}"), None),
            ),
            Err(error) => Err(map_skills_error("read", error)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;
    use std::sync::{Arc, Mutex};

    use crate::KaijutsuMcp;
    use kaijutsu_client::{CallError, KeySource, NotReadyReason, SshConfig};
    use kaijutsu_server::{SshServer, SshServerConfig};
    use kaijutsu_types::{Refusal, RefusalKind};
    use std::net::SocketAddr;
    use std::time::Duration;
    use rmcp::model::{
        ClientConfig, GetSkillRequestParams, ProtocolVersion, ReadResourceRequestParams,
        SkillResources,
    };
    use rmcp::service::{ClientLifecycleMode, ClientServiceExt};
    use rmcp::{ServiceError, ServiceExt};

    type TestClient =
        rmcp::service::RunningService<rmcp::RoleClient, rmcp::model::ClientConfig>;

    #[derive(Clone, Copy, Debug)]
    enum Failure {
        Denied,
        Unavailable,
        Rpc(&'static str),
    }

    impl Failure {
        fn error(self) -> CallError {
            match self {
                Failure::Denied => CallError::Refused(Refusal {
                    kind: RefusalKind::Denied,
                    reason: "skills are not authorized for this principal".into(),
                    subject: "skills".into(),
                    ask: None,
                    remedy: None,
                }),
                Failure::Unavailable => CallError::NotReady(NotReadyReason::Suspended),
                Failure::Rpc(message) => CallError::Rpc(message.into()),
            }
        }
    }

    #[derive(Clone)]
    struct FakeSkills {
        list: Arc<Mutex<Result<Vec<SkillEntry>, Failure>>>,
        read: Arc<Mutex<HashMap<String, Result<String, Failure>>>>,
        calls: Arc<Mutex<Vec<String>>>,
    }

    impl FakeSkills {
        fn with_skills(skills: Vec<SkillEntry>) -> Self {
            let read: HashMap<String, Result<String, Failure>> = skills
                .iter()
                .map(|entry| {
                    (
                        entry.uri.clone(),
                        Ok(skill_doc(&entry.name, &entry.description)),
                    )
                })
                .collect();
            Self {
                list: Arc::new(Mutex::new(Ok(skills))),
                read: Arc::new(Mutex::new(read)),
                calls: Arc::new(Mutex::new(Vec::new())),
            }
        }

        fn with_list_error(failure: Failure) -> Self {
            Self {
                list: Arc::new(Mutex::new(Err(failure))),
                read: Arc::new(Mutex::new(HashMap::new())),
                calls: Arc::new(Mutex::new(Vec::new())),
            }
        }

        fn set_read(&self, uri: &str, reply: Result<String, Failure>) {
            self.read.lock().unwrap().insert(uri.to_string(), reply);
        }

        fn set_list(&self, reply: Result<Vec<SkillEntry>, Failure>) {
            *self.list.lock().unwrap() = reply;
        }

        fn calls(&self) -> Vec<String> {
            self.calls.lock().unwrap().clone()
        }
    }

    impl SkillsClient for FakeSkills {
        fn list_skills(&self) -> SkillsFuture<'_, Result<Vec<SkillEntry>, CallError>> {
            let reply = self.list.lock().unwrap().clone();
            let calls = self.calls.clone();
            Box::pin(async move {
                calls.lock().unwrap().push("list_skills".to_string());
                reply.map_err(Failure::error)
            })
        }

        fn read_skill<'a>(&'a self, key: &'a str) -> SkillsFuture<'a, Result<String, CallError>> {
            let reply = self.read.lock().unwrap().get(key).cloned();
            let calls = self.calls.clone();
            let key = key.to_string();
            Box::pin(async move {
                calls.lock().unwrap().push(format!("read_skill {key}"));
                match reply {
                    Some(Ok(document)) => Ok(document),
                    Some(Err(failure)) => Err(failure.error()),
                    None => Err(CallError::Rpc(format!("unknown skill: {key}"))),
                }
            })
        }
    }

    fn skill_entry(slug: &str, description: &str) -> SkillEntry {
        SkillEntry {
            name: slug.to_string(),
            description: description.to_string(),
            uri: format!("kj://skills/{slug}/SKILL.md"),
        }
    }

    fn skill_doc(slug: &str, description: &str) -> String {
        format!(
            "---\nname: {slug}\ndescription: {description}\n---\n\n# {slug}\n\nFull guide body with 会術.\n"
        )
    }

    async fn connect(server: KaijutsuMcp) -> (TestClient, tokio::task::JoinHandle<()>) {
        let (server_io, client_io) = tokio::io::duplex(1 << 16);
        let server_task = tokio::spawn(async move {
            let running = server.serve(server_io).await.expect("serve the MCP server");
            let _ = running.waiting().await;
        });
        let client = ClientConfig::default()
            .serve_with_lifecycle(
                client_io,
                ClientLifecycleMode::Discover {
                    preferred_versions: vec![ProtocolVersion::V_2026_07_28],
                },
            )
            .await
            .expect("initialize the MCP client");
        (client, server_task)
    }

    async fn finish(client: TestClient, server_task: tokio::task::JoinHandle<()>) {
        client.cancel().await.expect("cancel the client");
        server_task.await.expect("server task finished");
    }

    fn mcp_error(err: ServiceError) -> rmcp::ErrorData {
        match err {
            ServiceError::McpError(error) => error,
            other => panic!("expected an MCP protocol error, got {other:?}"),
        }
    }

    fn error_message(err: ServiceError) -> String {
        mcp_error(err).message.into_owned()
    }

    fn text_content(result: rmcp::model::ReadResourceResult) -> (String, Option<String>, String) {
        let contents = result.contents.into_iter().next().expect("resource contents");
        match contents {
            rmcp::model::ResourceContents::TextResourceContents {
                uri,
                mime_type,
                text,
                ..
            } => (uri, mime_type, text),
            other => panic!("expected text resource contents, got {other:?}"),
        }
    }

    async fn resource_uris(client: &TestClient) -> Vec<String> {
        client
            .list_all_resources()
            .await
            .expect("resources/list")
            .into_iter()
            .map(|resource| resource.uri)
            .collect()
    }

    #[tokio::test]
    async fn skills_are_published_from_the_typed_client_and_served_in_full() {
        let review = skill_entry("review", "Check a claim.");
        let deploy = skill_entry("deploy-guide", "Ship safely.");
        let fake = FakeSkills::with_skills(vec![review.clone(), deploy.clone()]);
        let (client, server_task) =
            connect(KaijutsuMcp::new().with_test_skills(Arc::new(fake.clone()))).await;

        let info = client.peer_info().expect("initialize result retained");
        assert!(info.capabilities.resources.is_some());
        assert!(
            info.capabilities.supports_skills(),
            "the outgoing bridge must negotiate io.modelcontextprotocol/skills"
        );
        assert!(
            !info.capabilities.supports_directory_read(),
            "only SKILL.md is served; directoryRead must not be advertised"
        );

        let listed = client.peer().list_skills(None).await.expect("skills/list");
        assert_eq!(listed.skills.len(), 2, "{listed:#?}");
        assert_eq!(listed.skills[0].uri, review.uri);
        assert_eq!(listed.skills[0].frontmatter.name, "review");
        assert_eq!(listed.skills[0].frontmatter.description, "Check a claim.");
        assert!(
            matches!(&listed.skills[0].resources, SkillResources::Dynamic),
            "kernel SKILL.md has no stable digest manifest: {:?}",
            listed.skills[0].resources
        );
        assert_eq!(listed.skills[1].uri, deploy.uri);
        assert_eq!(listed.skills[1].frontmatter.name, "deploy-guide");

        let got = client
            .peer()
            .get_skill(GetSkillRequestParams::new(review.uri.clone()))
            .await
            .expect("skills/get");
        assert_eq!(got.skill, listed.skills[0]);

        let resources = client.list_all_resources().await.expect("resources/list");
        let resource = resources
            .iter()
            .find(|resource| resource.uri == review.uri)
            .expect("the skill URI is listed as a resource");
        assert_eq!(resource.name, "review");
        assert_eq!(resource.description.as_deref(), Some("Check a claim."));
        assert_eq!(resource.mime_type.as_deref(), Some("text/markdown"));
        assert!(
            resources.iter().any(|resource| resource.uri == "kaijutsu://docs"),
            "ordinary kernel resources stay listed alongside skills"
        );
        assert!(
            !resources
                .iter()
                .any(|resource| resource.uri.starts_with("kj://skills/review/") && resource.uri != review.uri),
            "no skill sub-files or directories are published: {:?}",
            resources.iter().map(|resource| &resource.uri).collect::<Vec<_>>()
        );

        let read = client
            .read_resource(ReadResourceRequestParams::new(review.uri.clone()))
            .await
            .expect("resources/read of SKILL.md");
        let (uri, mime_type, text) = text_content(read);
        assert_eq!(uri, review.uri);
        assert_eq!(mime_type.as_deref(), Some("text/markdown"));
        assert_eq!(
            text,
            skill_doc("review", "Check a claim."),
            "resources/read returns the complete SKILL.md"
        );

        let calls = fake.calls();
        assert_eq!(
            calls.iter().filter(|call| call.as_str() == "list_skills").count(),
            3,
            "skills/list, skills/get and resources/list each list through the typed client: {calls:?}"
        );
        let reads: Vec<&String> = calls
            .iter()
            .filter(|call| call.starts_with("read_skill "))
            .collect();
        assert_eq!(reads.len(), 1, "{calls:?}");
        assert_eq!(
            reads[0],
            &format!("read_skill {}", review.uri),
            "resources/read passes the canonical URI to the typed client"
        );

        finish(client, server_task).await;
    }

    #[tokio::test]
    async fn skill_uris_reject_paths_queries_and_noncanonical_forms_before_calling_client() {
        let review = skill_entry("review", "Check a claim.");
        let fake = FakeSkills::with_skills(vec![review]);
        let (client, server_task) =
            connect(KaijutsuMcp::new().with_test_skills(Arc::new(fake.clone()))).await;

        let bad_uris = [
            "kj://skills/../secret/SKILL.md",
            "kj://skills/review/../secret/SKILL.md",
            "kj://skills/review/SKILL.md?x=1",
            "kj://skills/review/SKILL.md#frag",
            "kj://skills/%72eview/SKILL.md",
            "kj://skills/review/notes.md",
            "kj://skills/review/extra/SKILL.md",
            "file:///config/skills/review/SKILL.md",
            "review",
            "kj://skills/Review/SKILL.md",
            "kj://skills//SKILL.md",
        ];
        for uri in bad_uris {
            let read_err = mcp_error(
                client
                    .read_resource(ReadResourceRequestParams::new(uri))
                    .await
                    .expect_err("a noncanonical skill URI must fail resources/read"),
            );
            assert_eq!(read_err.code.0, -32602, "resources/read {uri}: {read_err:?}");

            let get_err = mcp_error(
                client
                    .peer()
                    .get_skill(GetSkillRequestParams::new(uri))
                    .await
                    .expect_err("a noncanonical skill URI must fail skills/get"),
            );
            assert_eq!(get_err.code.0, -32602, "skills/get {uri}: {get_err:?}");
        }

        assert!(
            fake.calls().is_empty(),
            "malformed URIs must never reach the typed client: {:?}",
            fake.calls()
        );
        finish(client, server_task).await;
    }

    #[tokio::test]
    async fn denied_typed_client_publishes_nothing_and_fails_closed() {
        let review = skill_entry("review", "Check a claim.");
        let fake = FakeSkills::with_list_error(Failure::Denied);
        fake.set_read(&review.uri, Err(Failure::Denied));
        let (client, server_task) =
            connect(KaijutsuMcp::new().with_test_skills(Arc::new(fake.clone()))).await;

        let list_err = mcp_error(
            client
                .peer()
                .list_skills(None)
                .await
                .expect_err("a denied skills client must fail skills/list"),
        );
        assert_eq!(list_err.code.0, -32603, "{list_err:?}");
        assert!(
            list_err.message.to_ascii_lowercase().contains("skill"),
            "the error should name skills, got {list_err:?}"
        );

        let uris = resource_uris(&client).await;
        assert!(uris.iter().any(|uri| uri == "kaijutsu://docs"), "{uris:?}");
        assert!(
            !uris.iter().any(|uri| uri.starts_with("kj://skills/")),
            "a denied catalog publishes nothing: {uris:?}"
        );

        let get_err = mcp_error(
            client
                .peer()
                .get_skill(GetSkillRequestParams::new(review.uri.clone()))
                .await
                .expect_err("a denied skills client must fail skills/get"),
        );
        assert_eq!(get_err.code.0, -32603, "{get_err:?}");

        let read_err = mcp_error(
            client
                .read_resource(ReadResourceRequestParams::new(review.uri.clone()))
                .await
                .expect_err("a denied skills client must fail SKILL.md reads"),
        );
        assert_eq!(read_err.code.0, -32603, "{read_err:?}");

        let calls = fake.calls();
        assert_eq!(
            calls
                .iter()
                .filter(|call| call.as_str() == "read_skill kj://skills/review/SKILL.md")
                .count(),
            1,
            "resources/read tried the typed client only once and did not fall back: {calls:?}"
        );
        finish(client, server_task).await;
    }

    #[tokio::test]
    async fn kernel_rpc_denial_fails_closed_without_skill_resources() {
        let fake = FakeSkills::with_list_error(Failure::Rpc(
            "skills require a caller authenticated to this kernel",
        ));
        let (client, server_task) =
            connect(KaijutsuMcp::new().with_test_skills(Arc::new(fake.clone()))).await;

        let message = error_message(
            client
                .peer()
                .list_skills(None)
                .await
                .expect_err("an unauthenticated kernel refusal must fail skills/list"),
        );
        assert!(
            message.to_ascii_lowercase().contains("skill"),
            "unexpected refusal message: {message}"
        );

        let uris = resource_uris(&client).await;
        assert!(uris.iter().any(|uri| uri == "kaijutsu://docs"), "{uris:?}");
        assert!(
            !uris.iter().any(|uri| uri.starts_with("kj://skills/")),
            "an unauthenticated kernel refusal publishes nothing: {uris:?}"
        );
        finish(client, server_task).await;
    }

    #[tokio::test]
    async fn unavailable_typed_client_errors_and_recovers_without_local_fallback() {
        let review = skill_entry("review", "Check a claim.");
        let fake = FakeSkills::with_list_error(Failure::Unavailable);
        fake.set_read(&review.uri, Err(Failure::Unavailable));
        let (client, server_task) =
            connect(KaijutsuMcp::new().with_test_skills(Arc::new(fake.clone()))).await;

        let list_err = mcp_error(
            client
                .peer()
                .list_skills(None)
                .await
                .expect_err("an unavailable client must fail skills/list"),
        );
        assert_eq!(list_err.code.0, -32603, "{list_err:?}");

        let read_err = mcp_error(
            client
                .read_resource(ReadResourceRequestParams::new(review.uri.clone()))
                .await
                .expect_err("an unavailable client must fail SKILL.md reads"),
        );
        assert_eq!(read_err.code.0, -32603, "{read_err:?}");

        let uris = resource_uris(&client).await;
        assert!(uris.iter().any(|uri| uri == "kaijutsu://docs"), "{uris:?}");
        assert!(
            !uris.iter().any(|uri| uri.starts_with("kj://skills/")),
            "no bridge-local or cached skill may stand in while the client is unavailable: {uris:?}"
        );

        fake.set_list(Ok(vec![review.clone()]));
        fake.set_read(
            &review.uri,
            Ok(skill_doc(&review.name, &review.description)),
        );
        let listed = client
            .peer()
            .list_skills(None)
            .await
            .expect("skills/list recovers once the typed client is reachable");
        assert_eq!(listed.skills.len(), 1);
        let read = client
            .read_resource(ReadResourceRequestParams::new(review.uri.clone()))
            .await
            .expect("SKILL.md read recovers once the typed client is reachable");
        assert_eq!(text_content(read).2, skill_doc("review", "Check a claim."));

        finish(client, server_task).await;
    }

    #[tokio::test]
    async fn malformed_skill_metadata_is_rejected_as_a_whole_catalog() {
        let valid = skill_entry("review", "Check a claim.");
        let malformed_cases = vec![
            ("name mismatch", vec![SkillEntry {
                name: "other".into(),
                description: "Mismatched name.".into(),
                uri: "kj://skills/review/SKILL.md".into(),
            }]),
            ("uppercase slug", vec![SkillEntry {
                name: "Review".into(),
                description: "Bad slug.".into(),
                uri: "kj://skills/Review/SKILL.md".into(),
            }]),
            ("path traversal", vec![SkillEntry {
                name: "review".into(),
                description: "Path in URI.".into(),
                uri: "kj://skills/review/../SKILL.md".into(),
            }]),
            ("wrong scheme", vec![SkillEntry {
                name: "review".into(),
                description: "Filesystem scheme.".into(),
                uri: "file:///config/skills/review/SKILL.md".into(),
            }]),
            ("query string", vec![SkillEntry {
                name: "review".into(),
                description: "Query in URI.".into(),
                uri: "kj://skills/review/SKILL.md?x=1".into(),
            }]),
            ("empty description", vec![SkillEntry {
                name: "review".into(),
                description: String::new(),
                uri: "kj://skills/review/SKILL.md".into(),
            }]),
            ("control in description", vec![SkillEntry {
                name: "review".into(),
                description: "line\nbreak".into(),
                uri: "kj://skills/review/SKILL.md".into(),
            }]),
            ("oversized description", vec![SkillEntry {
                name: "review".into(),
                description: "x".repeat(1025),
                uri: "kj://skills/review/SKILL.md".into(),
            }]),
            ("duplicate skill", vec![valid.clone(), valid.clone()]),
            ("malformed sibling", vec![
                valid.clone(),
                SkillEntry {
                    name: "other".into(),
                    description: "Mismatched name.".into(),
                    uri: "kj://skills/review/SKILL.md".into(),
                },
            ]),
        ];

        for (label, entries) in malformed_cases {
            let fake = FakeSkills::with_skills(entries.clone());
            let (client, server_task) =
                connect(KaijutsuMcp::new().with_test_skills(Arc::new(fake))).await;

            let list_err = mcp_error(
                client
                    .peer()
                    .list_skills(None)
                    .await
                    .expect_err("a malformed catalog must fail skills/list"),
            );
            assert_eq!(list_err.code.0, -32603, "{label}: {list_err:?}");

            let uris = resource_uris(&client).await;
            assert!(uris.iter().any(|uri| uri == "kaijutsu://docs"), "{label}: {uris:?}");
            assert!(
                !uris.iter().any(|uri| uri.starts_with("kj://skills/")),
                "{label}: an invalid catalog must publish no skill, valid or malformed: {uris:?}"
            );

            let get_err = mcp_error(
                client
                    .peer()
                    .get_skill(GetSkillRequestParams::new(valid.uri.clone()))
                    .await
                    .expect_err("a malformed catalog must also fail skills/get"),
            );
            assert_eq!(get_err.code.0, -32603, "{label}: {get_err:?}");

            finish(client, server_task).await;
        }
    }

    #[tokio::test]
    async fn without_a_typed_client_no_skill_extension_or_resources_are_served() {
        let (client, server_task) = connect(KaijutsuMcp::new()).await;

        let info = client.peer_info().expect("initialize result retained");
        assert!(
            !info.capabilities.supports_skills(),
            "a server with no typed client must not advertise skills"
        );

        let list_err = mcp_error(
            client
                .peer()
                .list_skills(None)
                .await
                .expect_err("skills/list must not be available without a typed client"),
        );
        assert_eq!(list_err.code.0, -32601, "{list_err:?}");

        let uris = resource_uris(&client).await;
        assert!(uris.iter().any(|uri| uri == "kaijutsu://docs"), "{uris:?}");
        assert!(
            !uris.iter().any(|uri| uri.starts_with("kj://skills/")),
            "there is no bridge-local skill fallback: {uris:?}"
        );

        let read_err = mcp_error(
            client
                .read_resource(ReadResourceRequestParams::new("kj://skills/review/SKILL.md"))
                .await
                .expect_err("reading a skill without a typed client must fail"),
        );
        assert_eq!(read_err.code.0, -32602, "{read_err:?}");
        finish(client, server_task).await;
    }

    #[tokio::test]
    async fn read_resource_returns_the_entire_skill_markdown_unchanged() {
        let review = skill_entry("review", "Check a claim.");
        let full = format!(
            "---\nname: review\ndescription: Check a claim.\n---\n\n{}\n",
            "会術 line with trailing spaces  \n".repeat(500)
        );
        assert!(full.len() > 16_000 && full.len() <= 64 * 1024);

        let fake = FakeSkills::with_skills(vec![review.clone()]);
        fake.set_read(&review.uri, Ok(full.clone()));
        let (client, server_task) =
            connect(KaijutsuMcp::new().with_test_skills(Arc::new(fake.clone()))).await;

        let read = client
            .read_resource(ReadResourceRequestParams::new(review.uri.clone()))
            .await
            .expect("resources/read of SKILL.md");
        let (uri, mime_type, text) = text_content(read);
        assert_eq!(uri, review.uri);
        assert_eq!(mime_type.as_deref(), Some("text/markdown"));
        assert_eq!(
            text, full,
            "the full SKILL.md must be returned unchanged, not trimmed or truncated"
        );
        assert_eq!(
            fake.calls(),
            vec![format!("read_skill {}", review.uri)],
            "a skill read uses the typed client directly"
        );
        finish(client, server_task).await;
    }

    const TEST_SKILL_URI: &str = "kj://skills/test-guide/SKILL.md";
    const TEST_SKILL_DOC: &str = "---\nname: test-guide\ndescription: Guide the test.\n---\n\n# Test guide\n\nRead carefully.\n";

    fn run_remote<F: Future<Output = ()>>(future: F) {
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        rt.block_on(async {
            let local = tokio::task::LocalSet::new();
            local.run_until(future).await;
        });
    }

    fn seed_test_skill(config: &SshServerConfig) {
        let dir = config.config_mounts.root().join("skills").join("test-guide");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("SKILL.md"), TEST_SKILL_DOC).unwrap();
    }

    async fn spawn_skill_server(
        listener: tokio::net::TcpListener,
        config: SshServerConfig,
    ) -> tokio::task::JoinHandle<()> {
        tokio::task::spawn_local(async move {
            let _ = SshServer::new(config).run_on_listener(listener).await;
        })
    }

    fn remote_of(mcp: &KaijutsuMcp) -> &crate::RemoteState {
        match mcp.backend() {
            crate::Backend::Remote(remote) => remote,
            crate::Backend::Local(_) => panic!("expected a remote backend"),
        }
    }

    fn mcp_for(addr: SocketAddr, key_source: KeySource, session: Option<&str>) -> KaijutsuMcp {
        let ssh = SshConfig {
            host: addr.ip().to_string(),
            port: addr.port(),
            username: "test_user".into(),
            key_source,
            host_key_policy: kaijutsu_client::HostKeyPolicy::AcceptAny,
        };
        KaijutsuMcp::connect_with_config(ssh, session)
            .with_character(Some(SshServerConfig::EPHEMERAL_PERFORMER.into()))
    }

    async fn skill_rig(
        session: Option<&str>,
    ) -> (SocketAddr, KaijutsuMcp, tokio::task::JoinHandle<()>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let config = SshServerConfig::ephemeral(addr.port());
        seed_test_skill(&config);
        let server = spawn_skill_server(listener, config.clone()).await;
        tokio::task::yield_now().await;
        let mcp = mcp_for(addr, KeySource::InMemory(config.root_key()), session);
        (addr, mcp, server)
    }

    async fn wait_connected(mcp: &KaijutsuMcp) -> bool {
        for _ in 0..200 {
            if remote_of(mcp).actor.list_contexts().await.is_ok() {
                return true;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        false
    }

    /// Discovery and skill reads bind the process's session before any shell
    /// call, through the same normal bind shell uses. Falsified by dropping
    /// `bind_for_skills` from either catalog or read.
    #[test]
    fn discovery_before_first_tool_binds_and_reads_the_skill() {
        run_remote(async {
            let (_addr, mcp, server) = skill_rig(Some("discovery-session")).await;
            let listed = mcp
                .list_skill_manifests()
                .await
                .expect("skills/list before any tool call");
            assert!(
                listed.skills.iter().any(|skill| skill.frontmatter.name == "test-guide"),
                "{listed:#?}"
            );
            let document = mcp
                .read_skill_resource(TEST_SKILL_URI)
                .await
                .expect("resources/read before any tool call");
            assert_eq!(document, TEST_SKILL_DOC);
            let resources = mcp.skill_resources().await;
            assert!(
                resources.iter().any(|resource| resource.uri == TEST_SKILL_URI),
                "{:?}",
                resources.iter().map(|resource| &resource.uri).collect::<Vec<_>>()
            );
            let bound = remote_of(&mcp)
                .bound("claude-code", "discovery-session")
                .await
                .expect("the session bound for skills discovery");
            let joined = remote_of(&mcp)
                .joined
                .read()
                .await
                .as_ref()
                .map(|joined| joined.context_id);
            assert_eq!(joined, Some(bound.context_id), "the connection joined the bound context");
            server.abort();
        });
    }

    /// Without a session identity the bridge invents none and binds nothing;
    /// a stale joined context or cached binding is not reused either. The
    /// kernel's joined-context authorization still gates any direct RPC, and
    /// `resources/list`'s skills catalog falls back to empty on the failure.
    #[test]
    fn missing_session_descriptor_refuses_without_binding_or_reusing_a_stale_identity() {
        run_remote(async {
            let (_addr, fresh, server) = skill_rig(None).await;
            *fresh.agent_name_arc().lock().unwrap() = Some("claude-code".into());
            let error = fresh
                .list_skill_manifests()
                .await
                .expect_err("no session identity cannot list skills");
            let message = error.message.to_string();
            assert!(
                message.contains("no session id") || message.contains("descriptor"),
                "{message}"
            );
            assert!(
                remote_of(&fresh).joined.read().await.is_none(),
                "nothing was joined or bound without an identity"
            );
            assert!(
                fresh.skill_resources().await.is_empty(),
                "an unjoined catalog publishes no skills"
            );
            server.abort();

            // Bind once with an explicit identity, then drop the identity and
            // let the descriptor lookup miss: the old joined context and
            // cached binding must not answer the next call.
            let (_addr, mcp, server) = skill_rig(Some("stale-session")).await;
            mcp.list_skill_manifests()
                .await
                .expect("the explicit identity binds");
            assert!(remote_of(&mcp).joined.read().await.is_some(), "the connection joined");
            mcp.session_id_arc().lock().unwrap().take();
            let error = mcp
                .read_skill_resource(TEST_SKILL_URI)
                .await
                .expect_err("a missing descriptor must not reuse the stale binding");
            let message = error.message.to_string();
            assert!(
                message.contains("no session id") || message.contains("descriptor"),
                "{message}"
            );
            assert!(mcp.skill_resources().await.is_empty(), "stale catalog is not published");
            server.abort();
        });
    }

    /// A kernel restart drops the connection and its cached binding; the next
    /// skills discovery re-attaches the same session and reads, with no shell
    /// call in between.
    #[test]
    fn skills_discovery_and_read_survive_a_reconnect() {
        run_remote(async {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let config = SshServerConfig::ephemeral(addr.port());
            seed_test_skill(&config);
            let first_server = spawn_skill_server(listener, config.clone()).await;
            tokio::task::yield_now().await;
            let mcp = mcp_for(
                addr,
                KeySource::InMemory(config.root_key()),
                Some("reconnect-session"),
            );
            let before = mcp
                .list_skill_manifests()
                .await
                .expect("skills/list before reconnect");
            assert!(before.skills.iter().any(|skill| skill.frontmatter.name == "test-guide"));
            let bound_before = remote_of(&mcp)
                .bound("claude-code", "reconnect-session")
                .await
                .expect("bound before reconnect");
            let epoch_before = remote_of(&mcp).actor.connection_epoch();

            first_server.abort();
            let _ = first_server.await;
            let rebound = tokio::net::TcpListener::bind(addr).await.expect("rebind the kernel port");
            let second_server = spawn_skill_server(rebound, config.clone()).await;
            let mut reconnected = false;
            for _ in 0..600 {
                if remote_of(&mcp).actor.connection_epoch() != epoch_before
                    && remote_of(&mcp).actor.list_contexts().await.is_ok()
                {
                    reconnected = true;
                    break;
                }
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
            assert!(reconnected, "the actor never reconnected");
            assert!(
                remote_of(&mcp)
                    .bound("claude-code", "reconnect-session")
                    .await
                    .is_none(),
                "a reconnect drops the cached binding"
            );

            let listed = mcp
                .list_skill_manifests()
                .await
                .expect("skills/list after reconnect before any tool call");
            assert!(listed.skills.iter().any(|skill| skill.frontmatter.name == "test-guide"));
            let document = mcp
                .read_skill_resource(TEST_SKILL_URI)
                .await
                .expect("resources/read after reconnect");
            assert_eq!(document, TEST_SKILL_DOC);
            let bound_after = remote_of(&mcp)
                .bound("claude-code", "reconnect-session")
                .await
                .expect("re-attached after reconnect");
            assert_eq!(bound_after.context_id, bound_before.context_id, "the same session context");
            second_server.abort();
        });
    }

    /// Two first calls racing before any bind share the single normal bind:
    /// both succeed and create one session context, not two.
    #[test]
    fn concurrent_first_skills_calls_bind_one_session() {
        run_remote(async {
            let (_addr, mcp, server) = skill_rig(Some("concurrent-session")).await;
            assert!(wait_connected(&mcp).await, "the actor connected");
            let (listed, document) = tokio::join!(
                mcp.list_skill_manifests(),
                mcp.read_skill_resource(TEST_SKILL_URI),
            );
            let listed = listed.expect("skills/list");
            assert!(listed.skills.iter().any(|skill| skill.frontmatter.name == "test-guide"));
            assert_eq!(document.expect("resources/read"), TEST_SKILL_DOC);
            let bound = remote_of(&mcp)
                .bound("claude-code", "concurrent-session")
                .await
                .expect("the session bound once");
            let contexts = remote_of(&mcp)
                .actor
                .list_contexts()
                .await
                .expect("list contexts");
            let session_contexts: Vec<_> = contexts
                .iter()
                .filter(|context| {
                    !context.archived
                        && context.performer.as_deref()
                            == Some(SshServerConfig::EPHEMERAL_PERFORMER)
                })
                .collect();
            assert_eq!(
                session_contexts.len(),
                1,
                "one session context, not a duplicate per racing call: {contexts:#?}"
            );
            assert_eq!(session_contexts[0].id, bound.context_id);
            server.abort();
        });
    }

    #[tokio::test]
    async fn unknown_canonical_skill_goes_through_the_typed_client_and_errors() {
        let review = skill_entry("review", "Check a claim.");
        let fake = FakeSkills::with_skills(vec![review]);
        let (client, server_task) =
            connect(KaijutsuMcp::new().with_test_skills(Arc::new(fake.clone()))).await;

        let missing = "kj://skills/missing/SKILL.md";
        let err = mcp_error(
            client
                .read_resource(ReadResourceRequestParams::new(missing))
                .await
                .expect_err("an unknown skill must not resolve locally"),
        );
        assert!(
            err.message.to_ascii_lowercase().contains("skill"),
            "unexpected error for unknown skill: {err:?}"
        );
        assert_eq!(
            fake.calls(),
            vec![format!("read_skill {missing}")],
            "the typed client remains the only source consulted"
        );
        let uris = resource_uris(&client).await;
        assert!(
            !uris.iter().any(|uri| uri == missing),
            "unknown skill was not published: {uris:?}"
        );
        finish(client, server_task).await;
    }
}
