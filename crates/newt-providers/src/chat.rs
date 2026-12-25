//! The Chat Completions protocol, which most hosts besides the first-party
//! APIs speak: vLLM, Ollama, Together, Groq and others.

use std::borrow::Cow;
use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::sse::SseEvent;
use crate::{Decoded, Emitter, decode};
use newt_core::message::{Message, Part, Role, ToolCall};
use newt_core::prompt::{Effort, ModelRequest};
use newt_core::provider::{ProviderError, StopReason, Usage, tool_arguments};

const DONE: &str = "[DONE]";

/// The request body, borrowed from the prompt and written straight to JSON:
/// a turn sends its whole prompt again on every call.
#[derive(Serialize)]
pub(super) struct Body<'a> {
    model: &'a str,
    stream: bool,
    stream_options: StreamOptions,
    messages: Vec<ChatMessage<'a>>,
    max_tokens: u32,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    tools: Vec<Function<ToolSpecification<'a>>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    reasoning_effort: Option<Effort>,
}

#[derive(Serialize)]
struct StreamOptions {
    include_usage: bool,
}

#[derive(Serialize)]
#[serde(tag = "role", rename_all = "snake_case")]
enum ChatMessage<'a> {
    System {
        content: &'a str,
    },
    User {
        content: UserContent<'a>,
    },
    Assistant {
        content: Option<String>,
        #[serde(skip_serializing_if = "Vec::is_empty")]
        tool_calls: Vec<Call<'a>>,
    },
    Tool {
        tool_call_id: &'a str,
        content: Cow<'a, str>,
    },
}

/// Text alone, or text and images.
#[derive(Serialize)]
#[serde(untagged)]
enum UserContent<'a> {
    Text(String),
    Parts(Vec<UserPart<'a>>),
}

#[derive(Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum UserPart<'a> {
    Text { text: &'a str },
    ImageUrl { image_url: ImageUrl },
}

#[derive(Serialize)]
struct ImageUrl {
    url: String,
}

#[derive(Serialize)]
struct Call<'a> {
    id: &'a str,
    #[serde(flatten)]
    function: Function<CalledFunction<'a>>,
}

#[derive(Serialize)]
struct Function<T> {
    r#type: &'static str,
    function: T,
}

impl<T> Function<T> {
    fn new(function: T) -> Self {
        Self {
            r#type: "function",
            function,
        }
    }
}

#[derive(Serialize)]
struct CalledFunction<'a> {
    name: &'a str,
    #[serde(serialize_with = "crate::json_text")]
    arguments: &'a Value,
}

#[derive(Serialize)]
struct ToolSpecification<'a> {
    name: &'a str,
    description: &'a str,
    parameters: &'a Value,
}

impl<'a> Body<'a> {
    pub(super) fn of(request: &ModelRequest<'a>) -> Self {
        let prompt = request.prompt;
        let mut messages = vec![ChatMessage::System {
            content: prompt.system,
        }];
        for message in prompt.messages() {
            push_messages(&mut messages, message);
        }
        Self {
            model: request.model,
            stream: true,
            stream_options: StreamOptions {
                include_usage: true,
            },
            messages,
            max_tokens: request.max_output_tokens,
            tools: prompt
                .tools
                .iter()
                .map(|tool| {
                    Function::new(ToolSpecification {
                        name: &tool.name,
                        description: &tool.description,
                        parameters: &tool.input_schema,
                    })
                })
                .collect(),
            reasoning_effort: request.effort,
        }
    }
}

/// One newt message as chat messages: tool results become `tool` messages
/// right after the assistant message that called them, and reasoning, which
/// the protocol cannot carry back, is left out. A `tool` message holds only
/// text, so a result's images follow in a user message.
fn push_messages<'a>(messages: &mut Vec<ChatMessage<'a>>, message: &'a Message) {
    let mut texts = Vec::new();
    let mut images = Vec::new();
    let mut tool_calls = Vec::new();
    for part in &message.parts {
        match part {
            Part::Text { text } if !text.is_empty() => texts.push(text.as_str()),
            Part::ToolCall(call) => tool_calls.push(Call {
                id: &call.id,
                function: Function::new(CalledFunction {
                    name: &call.name,
                    arguments: &call.arguments,
                }),
            }),
            Part::ToolResult(result) => {
                images.extend(&result.images);
                messages.push(ChatMessage::Tool {
                    tool_call_id: &result.call_id,
                    content: crate::result_text(result),
                });
            }
            Part::Image(image) => images.push(image),
            Part::Text { .. } | Part::Reasoning(_) => {}
        }
    }
    if message.role == Role::User && !images.is_empty() {
        let texts = texts.into_iter().map(|text| UserPart::Text { text });
        let images = images.into_iter().map(|image| UserPart::ImageUrl {
            image_url: ImageUrl {
                url: image.data_url(),
            },
        });
        messages.push(ChatMessage::User {
            content: UserContent::Parts(images.chain(texts).collect()),
        });
        return;
    }
    let text = (!texts.is_empty()).then(|| texts.join("\n\n"));
    match (message.role, text) {
        (Role::User, Some(content)) => messages.push(ChatMessage::User {
            content: UserContent::Text(content),
        }),
        (Role::User, None) => {}
        (Role::Assistant, None) if tool_calls.is_empty() => {}
        (Role::Assistant, content) => messages.push(ChatMessage::Assistant {
            content,
            tool_calls,
        }),
    }
}

#[derive(Debug, Deserialize)]
struct Chunk {
    #[serde(default)]
    id: Option<String>,
    #[serde(default)]
    choices: Vec<Choice>,
    #[serde(default)]
    usage: Option<ChunkUsage>,
    #[serde(default)]
    error: Option<ChunkError>,
}

#[derive(Debug, Deserialize)]
struct Choice {
    #[serde(default)]
    delta: Delta,
    #[serde(default)]
    finish_reason: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
struct Delta {
    #[serde(default)]
    content: Option<String>,
    #[serde(default)]
    refusal: Option<String>,
    #[serde(default)]
    tool_calls: Option<Vec<CallDelta>>,
}

#[derive(Debug, Deserialize)]
struct CallDelta {
    #[serde(default)]
    index: Option<usize>,
    #[serde(default)]
    id: Option<String>,
    #[serde(default)]
    function: Option<FunctionDelta>,
}

#[derive(Debug, Deserialize)]
struct FunctionDelta {
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    arguments: Option<String>,
}

#[derive(Debug, Deserialize)]
struct ChunkUsage {
    #[serde(default)]
    prompt_tokens: u64,
    #[serde(default)]
    completion_tokens: u64,
    #[serde(default)]
    prompt_tokens_details: Option<PromptDetails>,
    #[serde(default)]
    completion_tokens_details: Option<CompletionDetails>,
}

#[derive(Debug, Deserialize)]
struct PromptDetails {
    #[serde(default)]
    cached_tokens: u64,
}

#[derive(Debug, Deserialize)]
struct CompletionDetails {
    #[serde(default)]
    reasoning_tokens: u64,
}

#[derive(Debug, Deserialize)]
struct ChunkError {
    message: String,
    #[serde(default)]
    code: Option<Value>,
    #[serde(default, rename = "type")]
    kind: Option<String>,
}

#[derive(Debug, Default)]
struct PendingCall {
    id: String,
    name: String,
    arguments: String,
    announced: bool,
    ready: bool,
}

#[derive(Debug, Default)]
pub(super) struct Decoder {
    text: String,
    refused: bool,
    calls: BTreeMap<usize, PendingCall>,
    usage: Usage,
    stop: Option<StopReason>,
    response_id: Option<String>,
}

impl Decoder {
    fn release_calls_before(&mut self, index: usize, emit: &mut Emitter<'_>) {
        for call in self.calls.range_mut(..index).map(|(_, call)| call) {
            if call.announced && !call.ready {
                call.ready = true;
                emit.tool_ready(&ToolCall {
                    id: call.id.clone(),
                    name: call.name.clone(),
                    arguments: tool_arguments(&call.arguments),
                });
            }
        }
    }
}

impl super::Decoder for Decoder {
    fn handle(&mut self, event: &SseEvent, emit: &mut Emitter<'_>) -> Result<bool, ProviderError> {
        if event.data.trim() == DONE {
            self.release_calls_before(usize::MAX, emit);
            return Ok(true);
        }
        let chunk: Chunk = decode(event)?;
        if let Some(error) = chunk.error {
            let kind = error
                .kind
                .or_else(|| {
                    error
                        .code
                        .map(|code| code.to_string().trim_matches('"').to_owned())
                })
                .unwrap_or_else(|| "error".to_owned());
            return Err(ProviderError::Api {
                kind,
                message: error.message,
            });
        }
        if self.response_id.is_none() {
            self.response_id = chunk.id;
        }
        if let Some(usage) = chunk.usage {
            self.usage = Usage {
                input_tokens: usage.prompt_tokens,
                cache_read_tokens: usage.prompt_tokens_details.map_or(0, |d| d.cached_tokens),
                cache_write_tokens: 0,
                output_tokens: usage.completion_tokens,
                reasoning_tokens: usage
                    .completion_tokens_details
                    .map_or(0, |d| d.reasoning_tokens),
            };
        }
        for choice in chunk.choices {
            if let Some(content) = choice.delta.content.filter(|content| !content.is_empty()) {
                emit.text(&content);
                self.text.push_str(&content);
            }
            if let Some(refusal) = choice.delta.refusal.filter(|refusal| !refusal.is_empty()) {
                emit.text(&refusal);
                self.refused = true;
                self.text.push_str(&refusal);
            }
            for delta in choice.delta.tool_calls.unwrap_or_default() {
                let last = self.calls.keys().next_back().copied();
                let index = match (delta.index, last) {
                    (Some(index), _) => index,
                    (None, Some(last)) if delta.id.is_none() => last,
                    (None, Some(last)) => last.saturating_add(1),
                    (None, None) => 0,
                };
                self.release_calls_before(index, emit);
                let call = self.calls.entry(index).or_default();
                if let Some(id) = delta.id {
                    call.id = id;
                }
                if let Some(function) = delta.function {
                    if let Some(name) = function.name {
                        call.name.push_str(&name);
                    }
                    if let Some(arguments) = function.arguments {
                        call.arguments.push_str(&arguments);
                        if call.announced && !arguments.is_empty() {
                            emit.tool_input_delta(&call.id, &arguments);
                        }
                    }
                }
                if !call.announced && !call.id.is_empty() && !call.name.is_empty() {
                    call.announced = true;
                    emit.tool_started(&call.id, &call.name);
                    if !call.arguments.is_empty() {
                        emit.tool_input_delta(&call.id, &call.arguments);
                    }
                }
            }
            if choice.finish_reason.is_some() {
                self.release_calls_before(usize::MAX, emit);
            }
            match choice.finish_reason.as_deref() {
                Some("length") => self.stop = Some(StopReason::MaxTokens),
                Some("content_filter") => self.refused = true,
                Some("stop" | "tool_calls" | "function_call") | None => {}
                Some(other) => self.stop = Some(StopReason::Other(other.to_owned())),
            }
        }
        Ok(false)
    }

    fn finish(self) -> Result<Decoded, ProviderError> {
        let mut parts = Vec::new();
        if !self.text.is_empty() {
            parts.push(Part::text(self.text));
        }
        if let Some((index, _)) = self.calls.iter().find(|(_, call)| !call.announced) {
            return Err(ProviderError::Protocol(format!(
                "tool call {index} ended without an id and a name"
            )));
        }
        let has_tool_call = !self.calls.is_empty();
        parts.extend(self.calls.into_values().map(|call| {
            Part::ToolCall(ToolCall {
                id: call.id,
                name: call.name,
                arguments: tool_arguments(&call.arguments),
            })
        }));
        let stop = self.stop.unwrap_or(if self.refused {
            StopReason::Refusal
        } else if has_tool_call {
            StopReason::ToolUse
        } else {
            StopReason::EndTurn
        });
        Ok(Decoded {
            parts,
            usage: self.usage,
            stop,
            response_id: self.response_id,
        })
    }
}
