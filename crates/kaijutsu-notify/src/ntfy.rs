//! Fixed-destination HTTP publisher targeting `ntfy` (UnifiedPush endpoint).
//!
//! Sends the UTF-8 JSON payload as `text/plain` so `ntfy` forwards the exact
//! JSON bytes verbatim through UnifiedPush rather than interpreting the body as
//! an ntfy publish-control JSON envelope.

use anyhow::{Context, Result, bail};
use reqwest::Client;

use crate::policy::UnifiedPushPayload;

/// Fixed operator-configured `ntfy` destination.
#[derive(Debug, Clone)]
pub struct NtfyPublisher {
    client: Client,
    endpoint_url: String,
    bearer_token: Option<String>,
}

impl NtfyPublisher {
    pub fn new(endpoint_url: String, bearer_token: Option<String>) -> Result<Self> {
        let trimmed = endpoint_url.trim();
        if trimmed.is_empty() {
            bail!("ntfy endpoint URL must not be empty");
        }
        let is_https = trimmed.starts_with("https://");
        let is_http = trimmed.starts_with("http://");
        if !is_https && !is_http {
            bail!("ntfy endpoint URL must use https:// or http:// (got '{trimmed}')");
        }
        if is_http && bearer_token.as_deref().is_some_and(|t| !t.is_empty()) {
            let rest = &trimmed["http://".len()..];
            let authority = rest.split('/').next().unwrap_or("");
            let is_loopback = authority.starts_with("127.0.0.1")
                || authority.starts_with("localhost")
                || authority.starts_with("[::1]");
            if !is_loopback {
                bail!("refusing to send ntfy bearer token over non-loopback http:// URL");
            }
        }
        let client = Client::builder()
            .timeout(std::time::Duration::from_secs(10))
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .context("building reqwest client")?;
        Ok(Self {
            client,
            endpoint_url: trimmed.to_string(),
            bearer_token,
        })
    }

    pub async fn publish(&self, payload: &UnifiedPushPayload) -> Result<()> {
        let body = serde_json::to_string(payload).context("serializing notify payload")?;
        let mut req = self
            .client
            .post(&self.endpoint_url)
            .header("Content-Type", "text/plain; charset=utf-8")
            .body(body);
        if let Some(token) = self.bearer_token.as_deref().filter(|t| !t.is_empty()) {
            req = req.bearer_auth(token);
        }
        let resp = req
            .send()
            .await
            .with_context(|| format!("POST {}", self.endpoint_url))?;
        let status = resp.status();
        if !status.is_success() {
            let text = resp.text().await.unwrap_or_default();
            bail!("ntfy returned HTTP {status}: {text}");
        }
        Ok(())
    }
}
