//! A session's messages: who said it, the text, tool calls and tool results.

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::image::{IMAGE_MARKER, Image, left_out};

pub const INVALID_ARGUMENTS_KEY: &str = "_newt_invalid_arguments";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Role {
    User,
    Assistant,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Message {
    pub role: Role,
    pub parts: Vec<Part>,
}

impl Message {
    pub fn user_text(text: impl Into<String>) -> Self {
        Self {
            role: Role::User,
            parts: vec![Part::text(text)],
        }
    }

    /// The message as history and logs keep it: without reasoning, and with
    /// `[image]` for each image.
    #[must_use]
    pub fn to_record(&self) -> Self {
        let mut markers = Vec::new();
        let mut parts = Vec::with_capacity(self.parts.len());
        for part in &self.parts {
            match part {
                Part::Reasoning(_) => {}
                Part::Image(_) => markers.push(IMAGE_MARKER),
                Part::Text { text } if !markers.is_empty() => {
                    if !text.is_empty() {
                        markers.push(text);
                    }
                    parts.push(Part::text(markers.join("\n")));
                    markers.clear();
                }
                Part::ToolResult(result) => parts.push(Part::ToolResult(ToolResult {
                    call_id: result.call_id.clone(),
                    content: result.content.clone(),
                    is_error: result.is_error,
                    images: Vec::new(),
                })),
                part => parts.push(part.clone()),
            }
        }
        if !markers.is_empty() {
            parts.push(Part::text(markers.join("\n")));
        }
        Self {
            role: self.role,
            parts,
        }
    }

    /// Takes the images that fit out of `room`, in bytes of base64, and
    /// replaces every other with a line saying `why`. Whether it replaced any.
    pub(crate) fn fit_images(&mut self, room: &mut usize, why: &str) -> bool {
        let mut fits = |image: &Image| match room.checked_sub(image.base64().len()) {
            Some(rest) => {
                *room = rest;
                true
            }
            None => false,
        };
        let mut replaced = false;
        for part in &mut self.parts {
            match part {
                Part::Image(image) if !fits(image) => {
                    *part = Part::text(left_out(why));
                    replaced = true;
                }
                Part::ToolResult(result) => {
                    let before = result.images.len();
                    result.images.retain(&mut fits);
                    for _ in result.images.len()..before {
                        result.content.push('\n');
                        result.content.push_str(&left_out(why));
                        replaced = true;
                    }
                }
                _ => {}
            }
        }
        replaced
    }

    pub fn tool_calls(&self) -> impl Iterator<Item = &ToolCall> {
        self.parts.iter().filter_map(|part| match part {
            Part::ToolCall(call) => Some(call),
            _ => None,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Part {
    Text {
        text: String,
    },
    /// Only in a turn's own messages, never in history.
    Image(Image),
    ToolCall(ToolCall),
    ToolResult(ToolResult),
    Reasoning(Reasoning),
}

impl Part {
    pub fn text(text: impl Into<String>) -> Self {
        Self::Text { text: text.into() }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ToolCall {
    pub id: String,
    pub name: String,
    pub arguments: Value,
}

impl ToolCall {
    pub fn invalid_arguments(&self) -> Option<&str> {
        self.arguments
            .get(INVALID_ARGUMENTS_KEY)
            .and_then(Value::as_str)
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ToolResult {
    pub call_id: String,
    pub content: String,
    pub is_error: bool,
    /// Images in the result, each an `[image]` in `content`. Never in
    /// history.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub images: Vec<Image>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "provider", rename_all = "snake_case")]
pub enum Reasoning {
    AnthropicThinking { thinking: String, signature: String },
    AnthropicRedacted { data: String },
    OpenaiReasoning { item: Value },
}

#[cfg(test)]
mod tests {
    #![expect(clippy::unwrap_used, reason = "tests fail loudly on setup errors")]

    use serde_json::json;

    use super::*;

    #[test]
    fn every_part_round_trips_through_json() {
        let message = Message {
            role: Role::Assistant,
            parts: vec![
                Part::text("hello"),
                Part::ToolCall(ToolCall {
                    id: "c1".into(),
                    name: "read_file".into(),
                    arguments: json!({ "paths": ["a.md"] }),
                }),
                Part::ToolResult(ToolResult {
                    call_id: "c1".into(),
                    content: "body".into(),
                    is_error: false,
                    images: Vec::new(),
                }),
                Part::Reasoning(Reasoning::AnthropicThinking {
                    thinking: "t".into(),
                    signature: "s".into(),
                }),
                Part::Reasoning(Reasoning::AnthropicRedacted { data: "d".into() }),
                Part::Reasoning(Reasoning::OpenaiReasoning {
                    item: json!({ "type": "reasoning", "id": "rs_1" }),
                }),
            ],
        };
        let encoded = serde_json::to_string(&message).unwrap();
        assert_eq!(serde_json::from_str::<Message>(&encoded).unwrap(), message);
    }
}
