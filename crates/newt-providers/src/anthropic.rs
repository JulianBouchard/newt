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
    max_tokens: u32,
    stream: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    system: Option<[ContentBlock<'a>; 1]>,
    messages: Vec<ApiMessage<'a>>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    tools: Vec<Tool<'a>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    output_config: Option<OutputConfig>,
}

#[derive(Serialize)]
struct OutputConfig {
    effort: Effort,
}

#[derive(Serialize)]
struct Tool<'a> {
    name: &'a str,
    description: &'a str,
    input_schema: &'a Value,
    #[serde(skip_serializing_if = "Option::is_none")]
    cache_control: Option<CacheControl>,
}

#[derive(Serialize)]
struct ApiMessage<'a> {
    role: Role,
    content: Vec<ContentBlock<'a>>,
}

#[derive(Serialize)]
struct ContentBlock<'a> {
    #[serde(flatten)]
    content: Content<'a>,
    #[serde(skip_serializing_if = "Option::is_none")]
    cache_control: Option<CacheControl>,
}

#[derive(Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum Content<'a> {
    Text {
        text: &'a str,
    },
    ToolUse {
        id: &'a str,
        name: &'a str,
        input: &'a Value,
    },
    ToolResult {
        tool_use_id: &'a str,
        content: ResultContent<'a>,
        is_error: bool,
    },
    Image {
        source: ImageSource<'a>,
    },
    Thinking {
        thinking: &'a str,
        signature: &'a str,
    },
    RedactedThinking {
        data: &'a str,
    },
}

/// A result's text, or its text and images.
#[derive(Serialize)]
#[serde(untagged)]
enum ResultContent<'a> {
    Text(&'a str),
    Blocks(Vec<Content<'a>>),
}

#[derive(Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum ImageSource<'a> {
    Base64 { media_type: &'a str, data: &'a str },
}

/// Marks the end of a prefix the provider should cache.
#[derive(Clone, Copy, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum CacheControl {
    Ephemeral,
}

impl<'a> Body<'a> {
    pub(super) fn of(request: &ModelRequest<'a>) -> Self {
        let prompt = request.prompt;
        let cached = [prompt.last_history_index(), prompt.last_message_index()];
        let mut tools: Vec<Tool<'a>> = prompt
            .tools
            .iter()
            .map(|tool| Tool {
                name: &tool.name,
                description: &tool.description,
                input_schema: &tool.input_schema,
                cache_control: None,
            })
            .collect();
        if let Some(last) = tools.last_mut() {
            last.cache_control = Some(CacheControl::Ephemeral);
        }
        Self {
            model: request.model,
            max_tokens: request.max_output_tokens,
            stream: true,
            system: (!prompt.system.is_empty()).then_some([ContentBlock {
                content: Content::Text {
                    text: prompt.system,
                },
                cache_control: Some(CacheControl::Ephemeral),
            }]),
            messages: prompt
                .messages()
                .enumerate()
                .filter_map(|(index, message)| api_message(message, cached.contains(&Some(index))))
                .collect(),
            tools,
            output_config: request.effort.map(|effort| OutputConfig { effort }),
        }
    }
}

fn api_message(message: &Message, cached: bool) -> Option<ApiMessage<'_>> {
    let mut content: Vec<ContentBlock<'_>> = message
        .parts
        .iter()
        .filter_map(content_of)
        .map(|content| ContentBlock {
            content,
            cache_control: None,
        })
        .collect();
    if cached
        && let Some(last) = content.iter_mut().rev().find(|block| {
            !matches!(
                block.content,
                Content::Thinking { .. } | Content::RedactedThinking { .. }
            )
        })
    {
        last.cache_control = Some(CacheControl::Ephemeral);
    }
    (!content.is_empty()).then_some(ApiMessage {
        role: message.role,
        content,
    })
}

fn content_of(part: &Part) -> Option<Content<'_>> {
    Some(match part {
        Part::Text { text } if text.is_empty() => return None,
        Part::Text { text } => Content::Text { text },
        Part::ToolCall(call) => Content::ToolUse {
            id: &call.id,
            name: &call.name,
            input: &call.arguments,
        },
        Part::ToolResult(result) => Content::ToolResult {
            tool_use_id: &result.call_id,
            content: result_content(result),
            is_error: result.is_error,
        },
        Part::Image(image) => image_content(image),
        Part::Reasoning(Reasoning::AnthropicThinking {
            thinking,
            signature,
        }) => Content::Thinking {
            thinking,
            signature,
        },
        Part::Reasoning(Reasoning::AnthropicRedacted { data }) => {
            Content::RedactedThinking { data }
        }
        Part::Reasoning(Reasoning::OpenaiReasoning { .. }) => return None,
    })
}

fn image_content(image: &Image) -> Content<'_> {
    Content::Image {
        source: ImageSource::Base64 {
            media_type: image.media_type(),
            data: image.base64(),
        },
    }
}

/// Anthropic takes only text in a result that is an error.
fn result_content(result: &ToolResult) -> ResultContent<'_> {
    if result.images.is_empty() || result.is_error {
        return ResultContent::Text(&result.content);
    }
    let text = Content::Text {
        text: &result.content,
    };
    ResultContent::Blocks(
        std::iter::once(text)
            .chain(result.images.iter().map(image_content))
            .collect(),
    )
}

#[derive(Debug, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum Event {
    MessageStart {
        message: StartMessage,
    },
    ContentBlockStart {
        index: usize,
        content_block: StartBlock,
    },
    ContentBlockDelta {
        index: usize,
        delta: Delta,
    },
    ContentBlockStop {
        index: usize,
    },
    MessageDelta {
        delta: MessageDeltaBody,
        #[serde(default)]
        usage: Option<DeltaUsage>,
    },
    MessageStop,
    Error {
        error: ApiError,
    },
    #[serde(other)]
    Other,
}

#[derive(Debug, Deserialize)]
struct StartMessage {
    #[serde(default)]
    id: Option<String>,
    usage: StartUsage,
}

#[derive(Debug, Deserialize)]
#[expect(
    clippy::struct_field_names,
    reason = "mirrors the provider wire format"
)]
struct StartUsage {
    input_tokens: u64,
    #[serde(default)]
    cache_creation_input_tokens: Option<u64>,
    #[serde(default)]
    cache_read_input_tokens: Option<u64>,
}

#[derive(Debug, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum StartBlock {
    Text,
    ToolUse {
        id: String,
        name: String,
    },
    Thinking,
    RedactedThinking {
        data: String,
    },
    #[serde(other)]
    Other,
}

#[derive(Debug, Deserialize)]
#[serde(tag = "type")]
enum Delta {
    #[serde(rename = "text_delta")]
    Text { text: String },
    #[serde(rename = "input_json_delta")]
    InputJson { partial_json: String },
    #[serde(rename = "thinking_delta")]
    Thinking { thinking: String },
    #[serde(rename = "signature_delta")]
    Signature { signature: String },
    #[serde(other)]
    Other,
}

#[derive(Debug, Deserialize)]
struct MessageDeltaBody {
    stop_reason: Option<String>,
}

#[derive(Debug, Deserialize)]
struct DeltaUsage {
    output_tokens: u64,
}

#[derive(Debug, Deserialize)]
struct ApiError {
    #[serde(rename = "type")]
    kind: String,
    message: String,
}

#[derive(Debug)]
enum Block {
    Text(String),
    Tool {
        id: String,
        name: String,
        arguments: String,
    },
    Thinking {
        thinking: String,
        signature: String,
    },
    Redacted(String),
    Ignored,
}

#[derive(Debug, Default)]
pub(super) struct Decoder {
    blocks: Vec<Block>,
    usage: Usage,
    stop: Option<StopReason>,
    response_id: Option<String>,
}

impl Decoder {
    fn block(&mut self, index: usize) -> Result<&mut Block, ProviderError> {
        self.blocks
            .get_mut(index)
            .ok_or_else(|| ProviderError::Protocol(format!("delta for unknown block {index}")))
    }

    fn start_block(&mut self, index: usize, block: Block) -> Result<(), ProviderError> {
        if index == self.blocks.len() {
            self.blocks.push(block);
            return Ok(());
        }
        match self.blocks.get_mut(index) {
            Some(slot) => {
                *slot = block;
                Ok(())
            }
            None => Err(ProviderError::Protocol(format!(
                "block {index} started before block {}",
                self.blocks.len()
            ))),
        }
    }
}

impl super::Decoder for Decoder {
    fn handle(&mut self, event: &SseEvent, emit: &mut Emitter<'_>) -> Result<bool, ProviderError> {
        match decode::<Event>(event)? {
            Event::MessageStart { message } => {
                self.response_id = message.id;
                let cache_read = message.usage.cache_read_input_tokens.unwrap_or(0);
                let cache_write = message.usage.cache_creation_input_tokens.unwrap_or(0);
                self.usage.cache_read_tokens = cache_read;
                self.usage.cache_write_tokens = cache_write;
                self.usage.input_tokens = message.usage.input_tokens + cache_read + cache_write;
            }
            Event::ContentBlockStart {
                index,
                content_block,
            } => {
                let block = match content_block {
                    StartBlock::Text => Block::Text(String::new()),
                    StartBlock::ToolUse { id, name } => {
                        emit.tool_started(&id, &name);
                        Block::Tool {
                            id,
                            name,
                            arguments: String::new(),
                        }
                    }
                    StartBlock::Thinking => Block::Thinking {
                        thinking: String::new(),
                        signature: String::new(),
                    },
                    StartBlock::RedactedThinking { data } => Block::Redacted(data),
                    StartBlock::Other => Block::Ignored,
                };
                self.start_block(index, block)?;
            }
            Event::ContentBlockDelta { index, delta } => match (self.block(index)?, delta) {
                (Block::Text(text), Delta::Text { text: more }) => {
                    emit.text(&more);
                    text.push_str(&more);
                }
                (Block::Tool { id, arguments, .. }, Delta::InputJson { partial_json }) => {
                    if !partial_json.is_empty() {
                        emit.tool_input_delta(id, &partial_json);
                    }
                    arguments.push_str(&partial_json);
                }
                (Block::Thinking { thinking, .. }, Delta::Thinking { thinking: more }) => {
                    thinking.push_str(&more);
                }
                (Block::Thinking { signature, .. }, Delta::Signature { signature: more }) => {
                    signature.push_str(&more);
                }
                (Block::Ignored, _) | (_, Delta::Other) => {}
                (block, delta) => {
                    return Err(ProviderError::Protocol(format!(
                        "delta {delta:?} does not fit block {block:?}"
                    )));
                }
            },
            Event::ContentBlockStop { index } => {
                if let Block::Tool {
                    id,
                    name,
                    arguments,
                } = self.block(index)?
                {
                    emit.tool_ready(&ToolCall {
                        id: id.clone(),
                        name: name.clone(),
                        arguments: tool_arguments(arguments),
                    });
                }
            }
            Event::MessageDelta { delta, usage } => {
                if let Some(usage) = usage {
                    self.usage.output_tokens = usage.output_tokens;
                }
                self.stop = delta.stop_reason.map(|reason| stop_reason(&reason));
            }
            Event::MessageStop => return Ok(true),
            Event::Error { error } => {
                return Err(ProviderError::Api {
                    kind: error.kind,
                    message: error.message,
                });
            }
            Event::Other => {}
        }
        Ok(false)
    }

    fn finish(self) -> Result<Decoded, ProviderError> {
        let mut parts = Vec::new();
        for block in self.blocks {
            match block {
                Block::Text(text) if !text.is_empty() => parts.push(Part::text(text)),
                Block::Tool {
                    id,
                    name,
                    arguments,
                } => parts.push(Part::ToolCall(ToolCall {
                    id,
                    name,
                    arguments: tool_arguments(&arguments),
                })),
                Block::Thinking {
                    thinking,
                    signature,
                } => parts.push(Part::Reasoning(Reasoning::AnthropicThinking {
                    thinking,
                    signature,
                })),
                Block::Redacted(data) => {
                    parts.push(Part::Reasoning(Reasoning::AnthropicRedacted { data }));
                }
                Block::Text(_) | Block::Ignored => {}
            }
        }
        let has_tool_call = parts.iter().any(|part| matches!(part, Part::ToolCall(_)));
        let stop = self.stop.unwrap_or(if has_tool_call {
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

fn stop_reason(reason: &str) -> StopReason {
    match reason {
        "end_turn" => StopReason::EndTurn,
        "tool_use" => StopReason::ToolUse,
        "max_tokens" => StopReason::MaxTokens,
        "refusal" => StopReason::Refusal,
        other => StopReason::Other(other.to_owned()),
    }
}
