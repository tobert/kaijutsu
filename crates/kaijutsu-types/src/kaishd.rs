//! Version 1: one bounded JSON line per frame on the provider-only SSH channel.
use serde::{Deserialize, Serialize};

pub const MAX_FRAME: usize = 65536;

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Hello {
    pub version: u32,
    pub provider: String,
    pub workspace: String,
    pub generation: String,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Request {
    pub id: String,
    pub command: String,
    pub workspace: String,
    pub generation: String,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Reply {
    pub id: String,
    pub result: Result<String, String>,
}
