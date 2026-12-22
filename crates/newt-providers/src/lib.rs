//! Model provider clients for newt. Each speaks one wire protocol
//! (Anthropic Messages, `OpenAI` Responses, Chat Completions), streams the
//! answer, and implements newt-core's [`Model`](newt_core::provider::Model).
//! The turn loop needs only that trait; this crate is one way to provide it.

mod anthropic;
mod capture;
mod chat;
mod client;
mod openai;
mod protocol;
pub mod sse;
mod stream;

pub use client::ProviderClient;
pub use protocol::Protocol;
use stream::{Decoded, Decoder, Emitter, decode};

use std::borrow::Cow;

use newt_core::message::ToolResult;
use newt_core::provider::ProviderError;
use serde::Serializer;
use serde_json::Value;

/// Writes a JSON value as a string of its JSON, the form the `OpenAI`
/// protocols carry a call's arguments in.
fn json_text<S: Serializer>(value: &Value, serializer: S) -> Result<S::Ok, S::Error> {
    let text = serde_json::to_string(value).map_err(serde::ser::Error::custom)?;
    serializer.serialize_str(&text)
}

/// A tool result as the text of protocols with no error flag of their own.
fn result_text(result: &ToolResult) -> Cow<'_, str> {
    if result.is_error {
        Cow::Owned(format!("Error: {}", result.content))
    } else {
        Cow::Borrowed(&result.content)
    }
}

/// A reqwest failure as a provider error: a timeout, or any other.
pub(crate) fn http(error: reqwest::Error) -> ProviderError {
    if error.is_timeout() {
        ProviderError::Timeout(Box::new(error))
    } else {
        ProviderError::Http(Box::new(error))
    }
}

impl From<sse::SseError> for ProviderError {
    fn from(error: sse::SseError) -> Self {
        Self::Sse(error.to_string())
    }
}
