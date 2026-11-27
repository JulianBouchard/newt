//! What tool results say about pages: plain data the turn carries for a
//! capability to act on, such as the workspace. The turn itself never acts
//! on it.

use serde::{Deserialize, Serialize};

pub type PageKey = Vec<String>;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Page {
    pub key: PageKey,
    pub path: String,
    pub version: String,
    pub content: String,
}
