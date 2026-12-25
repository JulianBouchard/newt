//! Calls that wait for the person: a tool with `needs_approval` runs only
//! when the turn was given the approval of that very call.

use std::collections::HashSet;
use std::sync::{Mutex, PoisonError};

use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::message::ToolCall;

/// What a call's approval is known by: the same for the same session, tool
/// and arguments, and different when any of them changes.
#[must_use]
pub fn approval_id(session: &str, call: &ToolCall) -> String {
    canonical_hash(&json!([session, call.name, call.arguments]))
}

/// The approvals a turn was given that no call has used yet. The first call
/// they match uses them up. A resumed turn goes through its journaled calls
/// again in the same order, so the same call gets the approval.
#[derive(Debug)]
pub(crate) struct Approvals(Mutex<HashSet<String>>);

impl Approvals {
    pub(crate) fn new(approved: Vec<String>) -> Self {
        Self(Mutex::new(approved.into_iter().collect()))
    }

    /// Whether the call `id` stands for was approved, which it then no longer
    /// is.
    pub(crate) fn take(&self, id: &str) -> bool {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(id)
    }
}

/// A sha256 of the JSON with its object keys sorted, in hex.
#[must_use]
pub fn canonical_hash(value: &Value) -> String {
    use std::fmt::Write as _;
    let mut canonical = String::new();
    push_canonical(value, &mut canonical);
    Sha256::digest(canonical.as_bytes())
        .iter()
        .fold(String::new(), |mut hex, byte| {
            let _ = write!(hex, "{byte:02x}");
            hex
        })
}

fn push_canonical(value: &Value, out: &mut String) {
    match value {
        Value::Object(fields) => {
            let mut keys: Vec<&String> = fields.keys().collect();
            keys.sort();
            out.push('{');
            for (index, key) in keys.into_iter().enumerate() {
                if index > 0 {
                    out.push(',');
                }
                out.push_str(&Value::String(key.clone()).to_string());
                out.push(':');
                push_canonical(&fields[key], out);
            }
            out.push('}');
        }
        Value::Array(items) => {
            out.push('[');
            for (index, item) in items.iter().enumerate() {
                if index > 0 {
                    out.push(',');
                }
                push_canonical(item, out);
            }
            out.push(']');
        }
        other => out.push_str(&other.to_string()),
    }
}
