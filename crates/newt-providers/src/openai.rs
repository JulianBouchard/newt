use std::borrow::Cow;
use std::collections::HashMap;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::sse::SseEvent;
use crate::{Decoded, Emitter, decode};
use newt_core::image::Image;
use newt_core::message::{Message, Part, Reasoning, Role, ToolCall, ToolResult};
use newt_core::prompt::{Effort, ModelRequest};
use newt_core::provider::{ProviderError, StopReason, Usage, tool_arguments};

/// The request body, borrowed from the prompt and written straight to JSON:
/// a turn sends its whole prompt again on every call.
#[derive(Serialize)]
pub(super) struct Body<'a> {
    model: &'a str,
    stream: bool,
    store: bool,
    instructions: &'a str,
    input: Vec<Item<'a>>,
    max_output_tokens: u32,
    prompt_cache_key: &'a str,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    tools: Vec<Tool<'a>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    parallel_tool_calls: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    reasoning: Option<ReasoningSettings>,
    #[serde(skip_serializing_if = "Option::is_none")]
    include: Option<[&'static str; 1]>,
}

#[derive(Serialize)]
struct Tool<'a> {
    r#type: &'static str,
    name: &'a str,
    description: &'a str,
    parameters: &'a Value,
    strict: bool,
}

#[derive(Serialize)]
struct ReasoningSettings {
    effort: Effort,
}

#[derive(Serialize)]
#[serde(untagged)]
enum Item<'a> {
    User {
        role: Role,
        content: Vec<Input<'a>>,
    },
    Assistant {
        role: Role,
        content: &'a str,
    },
    Call {
        r#type: &'static str,
        call_id: &'a str,
        name: &'a str,
        #[serde(serialize_with = "crate::json_text")]
        arguments: &'a Value,
    },
    CallOutput {
        r#type: &'static str,
        call_id: &'a str,
        output: ResultOutput<'a>,
    },
    Reasoning(&'a Value),
}

#[derive(Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum Input<'a> {
    InputText { text: Cow<'a, str> },
    InputImage { image_url: String },
}

/// A result's text, or its text and images.
#[derive(Serialize)]
#[serde(untagged)]
enum ResultOutput<'a> {
    Text(Cow<'a, str>),
    Parts(Vec<Input<'a>>),
}

fn input_image(image: &Image) -> Input<'_> {
    Input::InputImage {
        image_url: image.data_url(),
    }
}

fn result_output(result: &ToolResult) -> ResultOutput<'_> {
    let text = crate::result_text(result);
    if result.images.is_empty() {
        return ResultOutput::Text(text);
    }
    ResultOutput::Parts(
        std::iter::once(Input::InputText { text })
            .chain(result.images.iter().map(input_image))
            .collect(),
    )
}

impl<'a> Body<'a> {
    pub(super) fn of(request: &ModelRequest<'a>, replay_reasoning: bool) -> Self {
        let prompt = request.prompt;
        let mut input = Vec::new();
        for message in prompt.messages() {
            push_items(&mut input, message, replay_reasoning);
        }
        let tools: Vec<Tool<'a>> = prompt
            .tools
            .iter()
            .map(|tool| Tool {
                r#type: "function",
                name: &tool.name,
                description: &tool.description,
                parameters: &tool.input_schema,
                strict: false,
            })
            .collect();
        Self {
            model: request.model,
            stream: true,
            store: false,
            instructions: prompt.system,
            input,
            max_output_tokens: request.max_output_tokens,
            prompt_cache_key: request.cache_key,
            parallel_tool_calls: (!tools.is_empty()).then_some(true),
            tools,
            reasoning: request.effort.map(|effort| ReasoningSettings { effort }),
            include: (request.effort.is_some() && replay_reasoning)
                .then_some(["reasoning.encrypted_content"]),
        }
    }
}

fn push_items<'a>(items: &mut Vec<Item<'a>>, message: &'a Message, replay_reasoning: bool) {
    let mut content = Vec::new();
    for part in &message.parts {
        match (message.role, part) {
            (_, Part::Text { text }) if text.is_empty() => {}
            (Role::User, Part::Text { text }) => content.push(Input::InputText {
                text: Cow::Borrowed(text),
            }),
            (Role::User, Part::Image(image)) => content.push(input_image(image)),
            (Role::User, Part::ToolResult(result)) => items.push(Item::CallOutput {
                r#type: "function_call_output",
                call_id: &result.call_id,
                output: result_output(result),
            }),
            (Role::Assistant, Part::Text { text }) => items.push(Item::Assistant {
                role: Role::Assistant,
                content: text,
            }),
            (Role::Assistant, Part::ToolCall(call)) => items.push(Item::Call {
                r#type: "function_call",
                call_id: &call.id,
                name: &call.name,
                arguments: &call.arguments,
            }),
            (Role::Assistant, Part::Reasoning(Reasoning::OpenaiReasoning { item }))
                if replay_reasoning =>
            {
                items.push(Item::Reasoning(item));
            }
            _ => {}
        }
    }
    if !content.is_empty() {
        items.push(Item::User {
            role: Role::User,
            content,
        });
    }
}

#[derive(Debug, Deserialize)]
#[serde(tag = "type")]
enum Event {
    #[serde(rename = "response.output_item.added")]
    ItemAdded { item: AddedItem },
    #[serde(rename = "response.output_text.delta")]
    TextDelta { delta: String },
    #[serde(rename = "response.function_call_arguments.delta")]
    ArgumentsDelta { item_id: String, delta: String },
    #[serde(rename = "response.output_item.done")]
    ItemDone { item: Value },
    #[serde(rename = "response.completed")]
    Completed { response: Completion },
    #[serde(rename = "response.incomplete")]
    Incomplete { response: Completion },
    #[serde(rename = "response.failed")]
    Failed { response: Failure },
    #[serde(rename = "error")]
    Error {
        #[serde(default)]
        code: Option<String>,
        #[serde(default)]
        message: Option<String>,
        /// `OpenAI` nests the details: `{"type":"error","error":{"type":..,"code":..,"message":..}}`.
        #[serde(default)]
        error: Option<ErrorDetail>,
    },
    #[serde(other)]
    Other,
}

#[derive(Debug, Default, Deserialize)]
struct ErrorDetail {
    #[serde(default, rename = "type")]
    kind: Option<String>,
    #[serde(default)]
    code: Option<String>,
    #[serde(default)]
    message: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum AddedItem {
    FunctionCall {
        #[serde(default)]
        id: Option<String>,
        call_id: String,
        name: String,
    },
    #[serde(other)]
    Other,
}

#[derive(Debug, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum DoneItem {
    Message {
        content: Vec<ContentPart>,
    },
    FunctionCall {
        call_id: String,
        name: String,
        arguments: String,
    },
    Reasoning,
    #[serde(other)]
    Other,
}

#[derive(Debug, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum ContentPart {
    OutputText {
        text: String,
    },
    Refusal {
        refusal: String,
    },
    #[serde(other)]
    Other,
}

#[derive(Debug, Deserialize)]
struct Completion {
    #[serde(default)]
    id: Option<String>,
    usage: Option<ResponseUsage>,
    #[serde(default)]
    incomplete_details: Option<IncompleteDetails>,
}

#[derive(Debug, Deserialize)]
struct ResponseUsage {
    input_tokens: u64,
    #[serde(default)]
    input_tokens_details: Option<InputDetails>,
    output_tokens: u64,
    #[serde(default)]
    output_tokens_details: Option<OutputDetails>,
}

#[derive(Debug, Deserialize)]
struct InputDetails {
    #[serde(default)]
    cached_tokens: u64,
}

#[derive(Debug, Deserialize)]
struct OutputDetails {
    #[serde(default)]
    reasoning_tokens: u64,
}

#[derive(Debug, Deserialize)]
struct IncompleteDetails {
    reason: Option<String>,
}

#[derive(Debug, Deserialize)]
struct Failure {
    error: Option<FailureError>,
}

#[derive(Debug, Deserialize)]
struct FailureError {
    #[serde(default)]
    code: Option<String>,
    message: String,
}

#[derive(Debug, Default)]
pub(super) struct Decoder {
    parts: Vec<Part>,
    usage: Usage,
    stop: Option<StopReason>,
    refused: bool,
    response_id: Option<String>,
    call_ids: HashMap<String, String>,
}

impl Decoder {
    fn complete(&mut self, completion: Completion) {
        self.response_id = completion.id;
        if let Some(usage) = completion.usage {
            self.usage = Usage {
                input_tokens: usage.input_tokens,
                cache_read_tokens: usage.input_tokens_details.map_or(0, |d| d.cached_tokens),
                cache_write_tokens: 0,
                output_tokens: usage.output_tokens,
                reasoning_tokens: usage
                    .output_tokens_details
                    .map_or(0, |d| d.reasoning_tokens),
            };
        }
        if let Some(reason) = completion.incomplete_details.and_then(|d| d.reason) {
            self.stop = Some(if reason == "max_output_tokens" {
                StopReason::MaxTokens
            } else {
                StopReason::Other(reason)
            });
        }
    }

    fn collect(&mut self, event: &SseEvent, item: Value) -> Result<(), ProviderError> {
        let done = DoneItem::deserialize(&item).map_err(|source| ProviderError::Decode {
            event: event
                .event
                .clone()
                .unwrap_or_else(|| "response.output_item.done".to_owned()),
            snippet: event.data.chars().take(200).collect(),
            source,
        })?;
        match done {
            DoneItem::Message { content } => {
                let mut text = String::new();
                for part in content {
                    match part {
                        ContentPart::OutputText { text: more } => text.push_str(&more),
                        ContentPart::Refusal { refusal } => {
                            self.refused = true;
                            text.push_str(&refusal);
                        }
                        ContentPart::Other => {}
                    }
                }
                if !text.is_empty() {
                    self.parts.push(Part::text(text));
                }
            }
            DoneItem::FunctionCall {
                call_id,
                name,
                arguments,
            } => self.parts.push(Part::ToolCall(ToolCall {
                id: call_id,
                name,
                arguments: tool_arguments(&arguments),
            })),
            DoneItem::Reasoning => self
                .parts
                .push(Part::Reasoning(Reasoning::OpenaiReasoning { item })),
            DoneItem::Other => {}
        }
        Ok(())
    }
}

impl super::Decoder for Decoder {
    fn handle(&mut self, event: &SseEvent, emit: &mut Emitter<'_>) -> Result<bool, ProviderError> {
        match decode::<Event>(event)? {
            Event::ItemAdded {
                item: AddedItem::FunctionCall { id, call_id, name },
            } => {
                emit.tool_started(&call_id, &name);
                if let Some(item_id) = id {
                    self.call_ids.insert(item_id, call_id);
                }
            }
            Event::TextDelta { delta } => emit.text(&delta),
            Event::ArgumentsDelta { item_id, delta } => {
                if let Some(call_id) = self.call_ids.get(&item_id)
                    && !delta.is_empty()
                {
                    emit.tool_input_delta(call_id, &delta);
                }
            }
            Event::ItemDone { item } => {
                let before = self.parts.len();
                self.collect(event, item)?;
                if self.parts.len() > before
                    && let Some(Part::ToolCall(call)) = self.parts.last()
                {
                    emit.tool_ready(call);
                }
            }
            Event::Completed { response } | Event::Incomplete { response } => {
                self.complete(response);
                return Ok(true);
            }
            Event::Failed { response } => {
                let (kind, message) = response.error.map_or_else(
                    || ("response_failed".to_owned(), "response failed".to_owned()),
                    |error| {
                        (
                            error.code.unwrap_or_else(|| "response_failed".to_owned()),
                            error.message,
                        )
                    },
                );
                return Err(ProviderError::Api { kind, message });
            }
            Event::Error {
                code,
                message,
                error,
            } => {
                let detail = error.unwrap_or_default();
                return Err(ProviderError::Api {
                    kind: detail
                        .kind
                        .or(detail.code)
                        .or(code)
                        .unwrap_or_else(|| "error".to_owned()),
                    message: detail
                        .message
                        .or(message)
                        .unwrap_or_else(|| "the provider sent an error".to_owned()),
                });
            }
            Event::ItemAdded { .. } | Event::Other => {}
        }
        Ok(false)
    }

    fn finish(self) -> Result<Decoded, ProviderError> {
        let has_tool_call = self
            .parts
            .iter()
            .any(|part| matches!(part, Part::ToolCall(_)));
        let stop = self.stop.unwrap_or(if self.refused {
            StopReason::Refusal
        } else if has_tool_call {
            StopReason::ToolUse
        } else {
            StopReason::EndTurn
        });
        Ok(Decoded {
            parts: self.parts,
            usage: self.usage,
            stop,
            response_id: self.response_id,
        })
    }
}
