//! `POST /v1/responses` — stateless OpenAI Responses API ingress.
//!
//! The gateway's canonical execution pipeline is still OpenAI Chat Completions.
//! This handler accepts the common stateless Responses API shape, translates it
//! into a [`ChatCompletionRequest`], dispatches through the same chat handler as
//! `/v1/chat/completions`, then reshapes successful JSON or SSE responses into
//! the Responses object / SSE event shape.

use std::collections::HashMap;

use axum::{
    body::{Body, Bytes},
    extract::{Extension, State},
    http::{header, HeaderMap, HeaderValue},
    response::Response,
    Json,
};
use futures::stream::StreamExt;
use serde::Deserialize;
use serde_json::{json, Value};
use tt_auth::ApiKeyContext;
use tt_shared::{
    messages::{
        ImageUrl, InputAudio, ResponseFormat, ToolCallFunction, ToolChoiceFunction, ToolFunction,
    },
    ChatCompletionChunk, ChatCompletionRequest, ChatCompletionResponse, ContentPart, Message,
    MessageContent, Tool, ToolCall, ToolChoice, Usage,
};

use crate::{middleware::trace::TraceId, routes::chat, ApiError, ApiResult, AppState};

/// Handler for `POST /v1/responses`.
pub async fn handler(
    State(state): State<AppState>,
    Extension(trace): Extension<TraceId>,
    auth_ctx: Option<Extension<ApiKeyContext>>,
    headers: HeaderMap,
    body: Bytes,
) -> ApiResult<Response> {
    let inbound: ResponsesRequest =
        serde_json::from_slice(&body).map_err(|e| ApiError::InvalidRequest(e.to_string()))?;
    let chat_req = inbound.into_chat_request()?;

    let chat_resp = chat::handler(
        State(state),
        Extension(trace),
        auth_ctx,
        None,
        headers,
        Json(chat_req),
    )
    .await?;

    // Branch on the actual response content-type rather than the request's
    // `stream` flag (mirroring `/v1/messages`): the chat handler may answer a
    // streaming request with JSON (e.g. errors or sandbox short-circuits), and
    // those must transcode as JSON.
    if is_event_stream(&chat_resp) {
        Ok(transcode_sse_response(chat_resp))
    } else {
        transcode_json_response(chat_resp).await
    }
}

#[derive(Debug, Deserialize)]
struct ResponsesRequest {
    model: String,
    #[serde(default)]
    input: Option<ResponsesInput>,
    #[serde(default)]
    instructions: Option<String>,
    #[serde(default)]
    stream: bool,
    #[serde(default)]
    temperature: Option<f32>,
    #[serde(default)]
    top_p: Option<f32>,
    #[serde(default)]
    max_output_tokens: Option<u32>,
    #[serde(default)]
    tools: Vec<ResponsesTool>,
    #[serde(default)]
    tool_choice: Option<ResponsesToolChoice>,
    #[serde(default)]
    text: Option<ResponsesTextConfig>,
    #[serde(default)]
    stop: Option<ResponsesStop>,
    #[serde(default)]
    presence_penalty: Option<f32>,
    #[serde(default)]
    frequency_penalty: Option<f32>,
    #[serde(default)]
    n: Option<u32>,
    #[serde(default)]
    seed: Option<i64>,
    #[serde(default)]
    user: Option<String>,
    #[serde(default)]
    metadata: Option<Value>,
    #[serde(default)]
    parallel_tool_calls: Option<bool>,
    #[serde(default)]
    reasoning_effort: Option<String>,
    #[serde(default)]
    prompt_cache_key: Option<String>,
    #[serde(default)]
    prompt_cache_retention: Option<String>,
    #[serde(default)]
    reasoning: Option<Value>,
    #[serde(default)]
    store: Option<bool>,
    #[serde(default)]
    previous_response_id: Option<String>,
    #[serde(default)]
    conversation: Option<Value>,
    #[serde(default)]
    background: Option<bool>,
    #[serde(default)]
    include: Option<Value>,
    #[serde(flatten, default)]
    extra: HashMap<String, Value>,
}

impl ResponsesRequest {
    fn into_chat_request(self) -> ApiResult<ChatCompletionRequest> {
        self.validate_supported()?;

        let mut messages = Vec::new();
        if let Some(instructions) = self.instructions {
            messages.push(Message::System {
                content: MessageContent::Text(instructions),
            });
        }
        if let Some(input) = self.input {
            messages.extend(input.into_messages()?);
        }
        if messages.is_empty() {
            return Err(ApiError::InvalidRequest(
                "responses input is required for this stateless bridge".to_string(),
            ));
        }

        // Special-case tt_extras (TokenTrimmer panel/lever config) BEFORE the generic
        // passthrough loop, mirroring the `metadata` special-case above: move it into the
        // typed tt_extras field rather than rejecting it as an unsupported field.
        let mut self_extra = self.extra;
        let tt_extras: std::collections::HashMap<String, serde_json::Value> =
            match self_extra.remove("tt_extras") {
                Some(serde_json::Value::Object(map)) => map.into_iter().collect(),
                Some(other) if !other.is_null() => {
                    tracing::warn!("ignoring non-object tt_extras on /v1/responses");
                    std::collections::HashMap::new()
                }
                _ => std::collections::HashMap::new(),
            };

        let mut extra = HashMap::new();
        if let Some(metadata) = self.metadata {
            extra.insert("metadata".to_string(), metadata);
        }
        for (key, value) in self_extra {
            if is_chat_passthrough_field(&key) {
                extra.insert(key, value);
            } else if !value.is_null() {
                return Err(ApiError::InvalidRequest(format!(
                    "unsupported /v1/responses field for stateless bridge: {key}"
                )));
            }
        }

        Ok(ChatCompletionRequest {
            model: self.model,
            messages,
            temperature: self.temperature,
            top_p: self.top_p,
            max_tokens: self.max_output_tokens,
            max_completion_tokens: None,
            stream: self.stream,
            stream_options: self.stream.then(|| json!({ "include_usage": true })),
            tools: self
                .tools
                .into_iter()
                .map(ResponsesTool::into_chat_tool)
                .collect::<ApiResult<_>>()?,
            tool_choice: self
                .tool_choice
                .map(ResponsesToolChoice::into_chat_tool_choice)
                .transpose()?,
            response_format: self
                .text
                .map(ResponsesTextConfig::into_chat_response_format)
                .transpose()?
                .flatten(),
            stop: self.stop.map(ResponsesStop::into_vec).unwrap_or_default(),
            presence_penalty: self.presence_penalty,
            frequency_penalty: self.frequency_penalty,
            n: self.n,
            seed: self.seed,
            user: self.user,
            parallel_tool_calls: self.parallel_tool_calls,
            reasoning_effort: self
                .reasoning_effort
                .or_else(|| reasoning_effort(self.reasoning)),
            prompt_cache_key: self.prompt_cache_key,
            prompt_cache_retention: self.prompt_cache_retention,
            tt_extras,
            extra,
        })
    }

    fn validate_supported(&self) -> ApiResult<()> {
        if self.store == Some(true) {
            return Err(ApiError::InvalidRequest(
                "stateful /v1/responses store is not supported; set store=false".to_string(),
            ));
        }
        if self.previous_response_id.is_some() {
            return Err(ApiError::InvalidRequest(
                "previous_response_id is not supported by the stateless /v1/responses bridge"
                    .to_string(),
            ));
        }
        if self.conversation.as_ref().is_some_and(non_null) {
            return Err(ApiError::InvalidRequest(
                "conversation state is not supported by the stateless /v1/responses bridge"
                    .to_string(),
            ));
        }
        if self.background == Some(true) {
            return Err(ApiError::InvalidRequest(
                "background /v1/responses jobs are not supported by this gateway".to_string(),
            ));
        }
        if self.include.as_ref().is_some_and(non_empty_value) {
            return Err(ApiError::InvalidRequest(
                "include expansions are not supported by the /v1/responses bridge".to_string(),
            ));
        }
        Ok(())
    }
}

#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum ResponsesInput {
    Text(String),
    Items(Vec<ResponsesInputItem>),
}

impl ResponsesInput {
    fn into_messages(self) -> ApiResult<Vec<Message>> {
        match self {
            ResponsesInput::Text(text) => Ok(vec![Message::User {
                content: MessageContent::Text(text),
                name: None,
            }]),
            ResponsesInput::Items(items) => items
                .into_iter()
                .map(ResponsesInputItem::into_message)
                .collect(),
        }
    }
}

#[derive(Debug, Deserialize)]
struct ResponsesInputItem {
    #[serde(default)]
    role: Option<String>,
    #[serde(default)]
    content: Option<ResponsesContent>,
    #[serde(rename = "type", default)]
    item_type: Option<String>,
    #[serde(default)]
    call_id: Option<String>,
    #[serde(default)]
    id: Option<String>,
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    arguments: Option<String>,
    #[serde(default)]
    output: Option<ResponsesToolOutput>,
}

impl ResponsesInputItem {
    fn into_message(self) -> ApiResult<Message> {
        match self.item_type.as_deref() {
            Some("function_call_output") => {
                let tool_call_id = self.call_id.or(self.id).ok_or_else(|| {
                    ApiError::InvalidRequest(
                        "function_call_output input requires call_id".to_string(),
                    )
                })?;
                let content = self
                    .output
                    .map(ResponsesToolOutput::into_string)
                    .ok_or_else(|| {
                        ApiError::InvalidRequest(
                            "function_call_output input requires output".to_string(),
                        )
                    })?;
                return Ok(Message::Tool {
                    content: MessageContent::Text(content),
                    tool_call_id,
                });
            }
            Some("function_call") => {
                let id = self.call_id.or(self.id).ok_or_else(|| {
                    ApiError::InvalidRequest("function_call input requires call_id".to_string())
                })?;
                let name = self.name.ok_or_else(|| {
                    ApiError::InvalidRequest("function_call input requires name".to_string())
                })?;
                return Ok(Message::Assistant {
                    content: None,
                    tool_calls: vec![ToolCall {
                        id,
                        r#type: "function".to_string(),
                        function: ToolCallFunction {
                            name,
                            arguments: self.arguments.unwrap_or_else(|| "{}".to_string()),
                        },
                    }],
                    name: None,
                });
            }
            Some("message") | None => {}
            Some(other) => {
                return Err(ApiError::InvalidRequest(format!(
                    "unsupported /v1/responses input item type: {other}"
                )));
            }
        }

        let role = self.role.as_deref().unwrap_or("user");
        match role {
            "developer" | "system" => Ok(Message::System {
                content: required_content(self.content, role)?,
            }),
            "user" => Ok(Message::User {
                content: required_content(self.content, role)?,
                name: None,
            }),
            "assistant" => Ok(Message::Assistant {
                content: self
                    .content
                    .map(ResponsesContent::into_message_content)
                    .transpose()?,
                tool_calls: Vec::new(),
                name: None,
            }),
            "tool" => {
                let tool_call_id = self.call_id.or(self.id).ok_or_else(|| {
                    ApiError::InvalidRequest("tool input requires call_id".to_string())
                })?;
                Ok(Message::Tool {
                    content: required_content(self.content, role)?,
                    tool_call_id,
                })
            }
            other => Err(ApiError::InvalidRequest(format!(
                "unsupported /v1/responses input role: {other}"
            ))),
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum ResponsesContent {
    Text(String),
    Parts(Vec<ResponsesContentPart>),
}

impl ResponsesContent {
    fn into_message_content(self) -> ApiResult<MessageContent> {
        match self {
            ResponsesContent::Text(text) => Ok(MessageContent::Text(text)),
            ResponsesContent::Parts(parts) => {
                let parts = parts
                    .into_iter()
                    .map(ResponsesContentPart::into_chat_part)
                    .collect::<ApiResult<Vec<_>>>()?;
                Ok(MessageContent::Parts(parts))
            }
        }
    }
}

#[derive(Debug, Deserialize)]
struct ResponsesContentPart {
    #[serde(rename = "type")]
    part_type: String,
    #[serde(default)]
    text: Option<String>,
    #[serde(default)]
    image_url: Option<ResponsesImageUrl>,
    #[serde(default)]
    detail: Option<String>,
    #[serde(default)]
    input_audio: Option<InputAudio>,
    #[serde(default)]
    data: Option<String>,
    #[serde(default)]
    format: Option<String>,
}

impl ResponsesContentPart {
    fn into_chat_part(self) -> ApiResult<ContentPart> {
        match self.part_type.as_str() {
            "input_text" | "output_text" | "text" => Ok(ContentPart::Text {
                text: self.text.ok_or_else(|| {
                    ApiError::InvalidRequest(format!(
                        "{} content part requires text",
                        self.part_type
                    ))
                })?,
            }),
            "input_image" | "image_url" => {
                let image_url = self.image_url.ok_or_else(|| {
                    ApiError::InvalidRequest(format!(
                        "{} content part requires image_url",
                        self.part_type
                    ))
                })?;
                Ok(ContentPart::ImageUrl {
                    image_url: image_url.into_chat_image_url(self.detail),
                })
            }
            "input_audio" => {
                let input_audio = self
                    .input_audio
                    .or(match (self.data, self.format) {
                        (Some(data), Some(format)) => Some(InputAudio { data, format }),
                        _ => None,
                    })
                    .ok_or_else(|| {
                        ApiError::InvalidRequest(
                            "input_audio content part requires input_audio or data+format"
                                .to_string(),
                        )
                    })?;
                Ok(ContentPart::InputAudio { input_audio })
            }
            other => Err(ApiError::InvalidRequest(format!(
                "unsupported /v1/responses content part type: {other}"
            ))),
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum ResponsesImageUrl {
    Url(String),
    Object {
        url: String,
        #[serde(default)]
        detail: Option<String>,
    },
}

impl ResponsesImageUrl {
    fn into_chat_image_url(self, fallback_detail: Option<String>) -> ImageUrl {
        match self {
            ResponsesImageUrl::Url(url) => ImageUrl {
                url,
                detail: fallback_detail,
            },
            ResponsesImageUrl::Object { url, detail } => ImageUrl {
                url,
                detail: detail.or(fallback_detail),
            },
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum ResponsesToolOutput {
    Text(String),
    Json(Value),
}

impl ResponsesToolOutput {
    fn into_string(self) -> String {
        match self {
            ResponsesToolOutput::Text(text) => text,
            ResponsesToolOutput::Json(value) => value.to_string(),
        }
    }
}

#[derive(Debug, Deserialize)]
struct ResponsesTool {
    #[serde(rename = "type")]
    r#type: String,
    #[serde(default)]
    function: Option<ToolFunction>,
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    description: Option<String>,
    #[serde(default)]
    parameters: Option<Value>,
}

impl ResponsesTool {
    fn into_chat_tool(self) -> ApiResult<Tool> {
        if self.r#type != "function" {
            return Err(ApiError::InvalidRequest(format!(
                "unsupported /v1/responses tool type: {}",
                self.r#type
            )));
        }

        let function = match self.function {
            Some(function) => function,
            None => ToolFunction {
                name: self.name.ok_or_else(|| {
                    ApiError::InvalidRequest("function tool requires name".to_string())
                })?,
                description: self.description,
                parameters: self
                    .parameters
                    .unwrap_or_else(|| json!({"type": "object", "properties": {}})),
            },
        };

        Ok(Tool {
            r#type: "function".to_string(),
            function,
        })
    }
}

#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum ResponsesToolChoice {
    String(String),
    Function {
        #[serde(rename = "type")]
        r#type: String,
        #[serde(default)]
        name: Option<String>,
        #[serde(default)]
        function: Option<ToolChoiceFunction>,
    },
}

impl ResponsesToolChoice {
    fn into_chat_tool_choice(self) -> ApiResult<ToolChoice> {
        match self {
            ResponsesToolChoice::String(choice) => Ok(ToolChoice::Auto(choice)),
            ResponsesToolChoice::Function {
                r#type,
                name,
                function,
            } => {
                if r#type != "function" {
                    let ty = r#type;
                    return Err(ApiError::InvalidRequest(format!(
                        "unsupported /v1/responses tool_choice type: {ty}"
                    )));
                }
                let name = function
                    .map(|function| function.name)
                    .or(name)
                    .ok_or_else(|| {
                        ApiError::InvalidRequest("function tool_choice requires name".to_string())
                    })?;
                Ok(ToolChoice::function(name))
            }
        }
    }
}

#[derive(Debug, Deserialize)]
struct ResponsesTextConfig {
    #[serde(default)]
    format: Option<Value>,
}

impl ResponsesTextConfig {
    fn into_chat_response_format(self) -> ApiResult<Option<ResponseFormat>> {
        let Some(mut format) = self.format else {
            return Ok(None);
        };
        let Some(format_type) = format.get("type").and_then(Value::as_str) else {
            return Err(ApiError::InvalidRequest(
                "text.format requires a type".to_string(),
            ));
        };

        match format_type {
            "text" => Ok(None),
            "json_object" => Ok(Some(ResponseFormat {
                r#type: "json_object".to_string(),
                json_schema: None,
            })),
            "json_schema" => {
                let json_schema = format.get("json_schema").cloned().or_else(|| {
                    format
                        .as_object_mut()
                        .map(|obj| {
                            obj.remove("type");
                            Value::Object(obj.clone())
                        })
                        .filter(non_empty_value)
                });
                Ok(Some(ResponseFormat {
                    r#type: "json_schema".to_string(),
                    json_schema,
                }))
            }
            other => Err(ApiError::InvalidRequest(format!(
                "unsupported text.format type: {other}"
            ))),
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum ResponsesStop {
    One(String),
    Many(Vec<String>),
}

impl ResponsesStop {
    fn into_vec(self) -> Vec<String> {
        match self {
            ResponsesStop::One(stop) => vec![stop],
            ResponsesStop::Many(stop) => stop,
        }
    }
}

async fn transcode_json_response(resp: Response) -> ApiResult<Response> {
    let (parts, body) = resp.into_parts();
    let bytes = axum::body::to_bytes(body, usize::MAX)
        .await
        .map_err(|e| ApiError::Internal(format!("failed to read chat response body: {e}")))?;

    if !parts.status.is_success() || is_error_body(&bytes) {
        return Ok(Response::from_parts(parts, Body::from(bytes)));
    }

    let chat: ChatCompletionResponse = serde_json::from_slice(&bytes)
        .map_err(|e| ApiError::Internal(format!("failed to parse chat response body: {e}")))?;
    let mut responses = chat_response_to_responses_json(&chat);
    crate::routes::graft_tokentrimmer_panel(&mut responses, &bytes);
    let new_body = serde_json::to_vec(&responses)
        .map_err(|e| ApiError::Internal(format!("failed to serialize Responses body: {e}")))?;

    let mut out = Response::from_parts(parts, Body::from(new_body));
    out.headers_mut().remove(header::CONTENT_LENGTH);
    if let Ok(ct) = "application/json".parse() {
        out.headers_mut().insert(header::CONTENT_TYPE, ct);
    }
    Ok(out)
}

fn chat_response_to_responses_json(chat: &ChatCompletionResponse) -> Value {
    let response_id = response_id(&chat.id);
    let mut output = Vec::new();
    let mut output_text = String::new();
    let mut finish_reason = None;

    for choice in &chat.choices {
        finish_reason = finish_reason.or_else(|| choice.finish_reason.clone());
        if let Message::Assistant {
            content,
            tool_calls,
            ..
        } = &choice.message
        {
            let text = content
                .as_ref()
                .map(message_content_text)
                .unwrap_or_default();
            if !text.is_empty() {
                if !output_text.is_empty() {
                    output_text.push('\n');
                }
                output_text.push_str(&text);
                output.push(json!({
                    "id": format!("msg_{}_{}", chat.id, choice.index),
                    "type": "message",
                    "status": "completed",
                    "role": "assistant",
                    "content": [{
                        "type": "output_text",
                        "text": text,
                        "annotations": []
                    }]
                }));
            }

            for call in tool_calls {
                output.push(json!({
                    "id": call.id,
                    "type": "function_call",
                    "call_id": call.id,
                    "name": call.function.name,
                    "arguments": call.function.arguments,
                    "status": "completed"
                }));
            }
        }
    }

    if output.is_empty() {
        output.push(json!({
            "id": format!("msg_{}_0", chat.id),
            "type": "message",
            "status": "completed",
            "role": "assistant",
            "content": []
        }));
    }

    let status = match finish_reason.as_deref() {
        Some("length") => "incomplete",
        Some("content_filter") => "incomplete",
        _ => "completed",
    };

    json!({
        "id": response_id,
        "object": "response",
        "created_at": chat.created,
        "status": status,
        "model": chat.model,
        "output": output,
        "output_text": output_text,
        "usage": responses_usage(&chat.usage),
    })
}

fn responses_usage(usage: &Usage) -> Value {
    let cached_tokens = usage.cache_read_input_tokens.unwrap_or(usage.cached_tokens);
    json!({
        "input_tokens": usage.prompt_tokens,
        "output_tokens": usage.completion_tokens,
        "total_tokens": usage.total_tokens,
        "input_tokens_details": {
            "cached_tokens": cached_tokens,
        },
    })
}

/// Whether a response is an SSE stream (`content-type: text/event-stream`).
fn is_event_stream(resp: &Response) -> bool {
    resp.headers()
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|ct| ct.contains("text/event-stream"))
}

// ---------------------------------------------------------------------------
// Streaming: canonical ChatCompletionChunk SSE → OpenAI Responses SSE events
// ---------------------------------------------------------------------------

/// Stateful translator from canonical streaming [`ChatCompletionChunk`] frames
/// into OpenAI Responses API SSE event frames (`response.created`,
/// `response.output_item.added`, `response.content_part.added`,
/// `response.output_text.delta`, `response.function_call_arguments.delta`,
/// `response.function_call_arguments.done`, `response.output_text.done`,
/// `response.content_part.done`, `response.output_item.done`,
/// `response.completed`).
#[derive(Debug, Default)]
pub struct ResponsesSseEncoder {
    started: bool,
    finished: bool,
    errored: bool,
    sequence_number: u64,
    chat_id: String,
    model: String,
    created: i64,
    next_output_index: usize,
    open_text: Option<OpenTextItem>,
    tool_items: Vec<OpenToolItem>,
    completed_outputs: Vec<Value>,
    full_output_text: String,
    finish_reason: Option<String>,
    usage: Option<Usage>,
}

#[derive(Debug)]
struct OpenTextItem {
    item_id: String,
    output_index: usize,
    text: String,
}

#[derive(Debug)]
struct OpenToolItem {
    item_id: String,
    call_id: String,
    name: String,
    output_index: usize,
    arguments: String,
}

impl ResponsesSseEncoder {
    /// Create a new encoder with no events emitted yet.
    pub fn new() -> Self {
        Self::default()
    }

    fn next_seq(&mut self) -> u64 {
        let seq = self.sequence_number;
        self.sequence_number += 1;
        seq
    }

    fn emit_created(&mut self) -> String {
        self.started = true;
        let seq = self.next_seq();
        sse_frame(
            "response.created",
            &json!({
                "type": "response.created",
                "sequence_number": seq,
                "response": {
                    "id": response_id(&self.chat_id),
                    "object": "response",
                    "created_at": self.created,
                    "status": "in_progress",
                    "model": self.model,
                    "output": [],
                }
            }),
        )
    }

    fn close_open_text(&mut self, frames: &mut Vec<String>) {
        let Some(text_item) = self.open_text.take() else {
            return;
        };

        if !self.full_output_text.is_empty() && !text_item.text.is_empty() {
            self.full_output_text.push('\n');
        }
        self.full_output_text.push_str(&text_item.text);

        let seq_text_done = self.next_seq();
        frames.push(sse_frame(
            "response.output_text.done",
            &json!({
                "type": "response.output_text.done",
                "sequence_number": seq_text_done,
                "item_id": text_item.item_id,
                "output_index": text_item.output_index,
                "content_index": 0,
                "text": text_item.text,
                "logprobs": [],
            }),
        ));

        let part = json!({
            "type": "output_text",
            "text": text_item.text,
            "annotations": [],
        });

        let seq_part_done = self.next_seq();
        frames.push(sse_frame(
            "response.content_part.done",
            &json!({
                "type": "response.content_part.done",
                "sequence_number": seq_part_done,
                "item_id": text_item.item_id,
                "output_index": text_item.output_index,
                "content_index": 0,
                "part": part,
            }),
        ));

        let completed_item = json!({
            "id": text_item.item_id,
            "type": "message",
            "status": "completed",
            "role": "assistant",
            "content": [part],
        });

        let seq_item_done = self.next_seq();
        frames.push(sse_frame(
            "response.output_item.done",
            &json!({
                "type": "response.output_item.done",
                "sequence_number": seq_item_done,
                "output_index": text_item.output_index,
                "item": completed_item,
            }),
        ));

        self.completed_outputs.push(completed_item);
    }

    fn push_tool_call(&mut self, tc: &ToolCall, frames: &mut Vec<String>) {
        // Close any open assistant text message item before opening tool calls
        // so output items complete cleanly in sequence order.
        if self.open_text.is_some() {
            self.close_open_text(frames);
        }

        let pos = if tc.id.is_empty() {
            self.tool_items.len().checked_sub(1)
        } else {
            self.tool_items.iter().position(|t| t.call_id == tc.id)
        };

        let idx = match pos {
            Some(idx) => {
                if !tc.function.name.is_empty() && self.tool_items[idx].name.is_empty() {
                    self.tool_items[idx].name = tc.function.name.clone();
                }
                idx
            }
            None => {
                let output_index = self.next_output_index;
                self.next_output_index += 1;
                let call_id = if tc.id.is_empty() {
                    format!("call_{output_index}")
                } else {
                    tc.id.clone()
                };
                let item_id = call_id.clone();
                let seq = self.next_seq();
                frames.push(sse_frame(
                    "response.output_item.added",
                    &json!({
                        "type": "response.output_item.added",
                        "sequence_number": seq,
                        "output_index": output_index,
                        "item": {
                            "id": item_id,
                            "type": "function_call",
                            "call_id": call_id,
                            "name": tc.function.name,
                            "arguments": "",
                            "status": "in_progress",
                        }
                    }),
                ));
                self.tool_items.push(OpenToolItem {
                    item_id,
                    call_id,
                    name: tc.function.name.clone(),
                    output_index,
                    arguments: String::new(),
                });
                self.tool_items.len() - 1
            }
        };

        // Handle both cumulative argument snapshots (e.g. Anthropic adapter)
        // and incremental argument fragments (e.g. raw OpenAI deltas).
        let incoming = tc.function.arguments.as_str();
        if incoming.is_empty() {
            return;
        }
        let delta: String = {
            let item = &mut self.tool_items[idx];
            if incoming.starts_with(&item.arguments) {
                let suffix = &incoming[item.arguments.len()..];
                if suffix.is_empty() {
                    return;
                }
                let out = suffix.to_string();
                item.arguments = incoming.to_string();
                out
            } else {
                item.arguments.push_str(incoming);
                incoming.to_string()
            }
        };

        let seq = self.next_seq();
        let item = &self.tool_items[idx];
        frames.push(sse_frame(
            "response.function_call_arguments.delta",
            &json!({
                "type": "response.function_call_arguments.delta",
                "sequence_number": seq,
                "item_id": item.item_id,
                "output_index": item.output_index,
                "delta": delta,
            }),
        ));
    }

    fn merge_usage(&mut self, incoming: &Usage) {
        match &mut self.usage {
            Some(prev) => {
                if incoming.prompt_tokens > 0 {
                    prev.prompt_tokens = incoming.prompt_tokens;
                }
                if incoming.completion_tokens > 0 {
                    prev.completion_tokens = incoming.completion_tokens;
                }
                if incoming.total_tokens > 0 {
                    prev.total_tokens = incoming.total_tokens;
                } else {
                    prev.total_tokens = prev.prompt_tokens + prev.completion_tokens;
                }
                if incoming.cached_tokens > 0 {
                    prev.cached_tokens = incoming.cached_tokens;
                }
                if incoming.cache_read_input_tokens.is_some() {
                    prev.cache_read_input_tokens = incoming.cache_read_input_tokens;
                }
                if incoming.cache_creation_input_tokens.is_some() {
                    prev.cache_creation_input_tokens = incoming.cache_creation_input_tokens;
                }
                if incoming.cache_creation_5m_input_tokens.is_some() {
                    prev.cache_creation_5m_input_tokens = incoming.cache_creation_5m_input_tokens;
                }
                if incoming.cache_creation_1h_input_tokens.is_some() {
                    prev.cache_creation_1h_input_tokens = incoming.cache_creation_1h_input_tokens;
                }
            }
            None => {
                self.usage = Some(incoming.clone());
            }
        }
    }

    /// Translate one canonical [`ChatCompletionChunk`] into zero or more
    /// OpenAI Responses SSE event frames.
    pub fn push_chunk(&mut self, chunk: &ChatCompletionChunk) -> Vec<String> {
        if self.finished || self.errored {
            return Vec::new();
        }

        let mut frames = Vec::new();

        if self.chat_id.is_empty() && !chunk.id.is_empty() {
            self.chat_id = chunk.id.clone();
        }
        if self.model.is_empty() && !chunk.model.is_empty() {
            self.model = chunk.model.clone();
        }
        if self.created == 0 && chunk.created != 0 {
            self.created = chunk.created;
        }

        if !self.started {
            frames.push(self.emit_created());
        }

        if let Some(choice) = chunk.choices.first() {
            if let Some(text) = &choice.delta.content {
                if !text.is_empty() {
                    if self.open_text.is_none() {
                        let output_index = self.next_output_index;
                        self.next_output_index += 1;
                        let item_id = if self.chat_id.is_empty() {
                            format!("msg_{output_index}")
                        } else {
                            format!("msg_{}_{}", self.chat_id, output_index)
                        };

                        let seq_item = self.next_seq();
                        frames.push(sse_frame(
                            "response.output_item.added",
                            &json!({
                                "type": "response.output_item.added",
                                "sequence_number": seq_item,
                                "output_index": output_index,
                                "item": {
                                    "id": item_id,
                                    "type": "message",
                                    "status": "in_progress",
                                    "role": "assistant",
                                    "content": [],
                                }
                            }),
                        ));

                        let seq_part = self.next_seq();
                        frames.push(sse_frame(
                            "response.content_part.added",
                            &json!({
                                "type": "response.content_part.added",
                                "sequence_number": seq_part,
                                "item_id": item_id,
                                "output_index": output_index,
                                "content_index": 0,
                                "part": {
                                    "type": "output_text",
                                    "text": "",
                                    "annotations": [],
                                }
                            }),
                        ));

                        self.open_text = Some(OpenTextItem {
                            item_id,
                            output_index,
                            text: String::new(),
                        });
                    }

                    let (item_id, output_index) = {
                        let text_item = self.open_text.as_mut().expect("open_text initialized");
                        text_item.text.push_str(text);
                        (text_item.item_id.clone(), text_item.output_index)
                    };

                    let seq_delta = self.next_seq();
                    frames.push(sse_frame(
                        "response.output_text.delta",
                        &json!({
                            "type": "response.output_text.delta",
                            "sequence_number": seq_delta,
                            "item_id": item_id,
                            "output_index": output_index,
                            "content_index": 0,
                            "delta": text,
                            "logprobs": [],
                        }),
                    ));
                }
            }

            for tc in &choice.delta.tool_calls {
                self.push_tool_call(tc, &mut frames);
            }

            if let Some(reason) = &choice.finish_reason {
                self.finish_reason = Some(reason.clone());
            }
        }

        if let Some(usage) = &chunk.usage {
            self.merge_usage(usage);
        }

        frames
    }

    /// Translate an in-band upstream error payload into a Responses SSE
    /// `event: error` frame and prevent [`finish`](Self::finish) from emitting
    /// a misleading `response.completed`.
    pub fn push_error(&mut self, error_payload: &Value) -> Vec<String> {
        if self.finished {
            return Vec::new();
        }
        self.errored = true;
        let err_obj = error_payload.get("error").unwrap_or(error_payload);
        let message = err_obj
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or("upstream streaming error");
        let code = err_obj
            .get("code")
            .and_then(Value::as_str)
            .or_else(|| err_obj.get("type").and_then(Value::as_str))
            .map(Value::from)
            .unwrap_or(Value::Null);
        let param = err_obj
            .get("param")
            .and_then(Value::as_str)
            .map(Value::from)
            .unwrap_or(Value::Null);
        let seq = self.next_seq();
        vec![sse_frame(
            "error",
            &json!({
                "type": "error",
                "sequence_number": seq,
                "code": code,
                "message": message,
                "param": param,
            }),
        )]
    }

    /// Flush all closing item events and the terminal `response.completed`
    /// event once the source stream ends cleanly. Idempotent; returns empty
    /// if already finished or if an in-band error occurred.
    pub fn finish(&mut self) -> Vec<String> {
        if self.finished || self.errored {
            return Vec::new();
        }
        self.finished = true;

        let mut frames = Vec::new();
        if !self.started {
            frames.push(self.emit_created());
        }

        self.close_open_text(&mut frames);

        for tool in std::mem::take(&mut self.tool_items) {
            let seq_args_done = self.next_seq();
            frames.push(sse_frame(
                "response.function_call_arguments.done",
                &json!({
                    "type": "response.function_call_arguments.done",
                    "sequence_number": seq_args_done,
                    "item_id": tool.item_id,
                    "output_index": tool.output_index,
                    "name": tool.name,
                    "arguments": tool.arguments,
                }),
            ));

            let completed_item = json!({
                "id": tool.item_id,
                "type": "function_call",
                "call_id": tool.call_id,
                "name": tool.name,
                "arguments": tool.arguments,
                "status": "completed",
            });

            let seq_item_done = self.next_seq();
            frames.push(sse_frame(
                "response.output_item.done",
                &json!({
                    "type": "response.output_item.done",
                    "sequence_number": seq_item_done,
                    "output_index": tool.output_index,
                    "item": completed_item,
                }),
            ));

            self.completed_outputs.push(completed_item);
        }

        let status = match self.finish_reason.as_deref() {
            Some("length") | Some("content_filter") => "incomplete",
            _ => "completed",
        };
        let usage = self.usage.clone().unwrap_or_default();
        let seq_completed = self.next_seq();
        frames.push(sse_frame(
            "response.completed",
            &json!({
                "type": "response.completed",
                "sequence_number": seq_completed,
                "response": {
                    "id": response_id(&self.chat_id),
                    "object": "response",
                    "created_at": self.created,
                    "status": status,
                    "model": self.model,
                    "output": self.completed_outputs,
                    "output_text": self.full_output_text,
                    "usage": responses_usage(&usage),
                }
            }),
        ));

        frames
    }
}

/// Format a single Responses SSE frame: `event: <name>\ndata: <json>\n\n`.
fn sse_frame(event: &str, data: &Value) -> String {
    format!("event: {event}\ndata: {data}\n\n")
}

/// Wrap a streaming chat (OpenAI SSE) response in a transform that re-emits
/// OpenAI Responses typed SSE event frames, preserving status, SSE headers
/// (`content-type: text/event-stream`, `cache-control: no-cache`), and
/// TokenTrimmer metering headers.
fn transcode_sse_response(resp: Response) -> Response {
    let (mut parts, body) = resp.into_parts();
    parts.headers.remove(header::CONTENT_LENGTH);

    let upstream = body.into_data_stream();
    let responses_stream = async_stream::stream! {
        let mut encoder = ResponsesSseEncoder::new();
        let mut buffer: Vec<u8> = Vec::new();
        futures::pin_mut!(upstream);

        while let Some(item) = upstream.next().await {
            let chunk = match item {
                Ok(c) => c,
                Err(err) => {
                    let frames = encoder.push_error(&json!({
                        "error": {
                            "message": format!("upstream stream interrupted: {err}"),
                            "type": "stream_error",
                        }
                    }));
                    if !frames.is_empty() {
                        yield Ok::<Bytes, std::convert::Infallible>(Bytes::from(frames.concat()));
                    }
                    break;
                }
            };
            buffer.extend_from_slice(&chunk);

            while let Some((pos, delim_len)) = find_sse_frame_boundary(&buffer) {
                let frame: Vec<u8> = buffer.drain(..pos + delim_len).collect();
                if let Some(out) = process_openai_frame(&frame, &mut encoder) {
                    yield Ok::<Bytes, std::convert::Infallible>(Bytes::from(out));
                }
            }
        }

        // Flush any trailing partial frame (no terminating blank line).
        if !buffer.is_empty() {
            if let Some(out) = process_openai_frame(&buffer, &mut encoder) {
                yield Ok(Bytes::from(out));
            }
        }

        // Terminal Responses frames (closing items + response.completed).
        let tail = encoder.finish().concat();
        if !tail.is_empty() {
            yield Ok(Bytes::from(tail));
        }
    };

    let mut out = Response::from_parts(parts, Body::from_stream(responses_stream));
    out.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("text/event-stream"),
    );
    out.headers_mut()
        .entry(header::CACHE_CONTROL)
        .or_insert_with(|| HeaderValue::from_static("no-cache"));
    out
}

/// Parse one OpenAI SSE frame and feed any embedded `ChatCompletionChunk` or
/// in-band error to `encoder`. Forwards `event: tokentrimmer.*` frames
/// verbatim (mirroring `/v1/messages`).
fn process_openai_frame(frame: &[u8], encoder: &mut ResponsesSseEncoder) -> Option<String> {
    let text = std::str::from_utf8(frame).ok()?;

    if text.lines().any(|l| {
        l.trim_end_matches('\r')
            .strip_prefix("event:")
            .map(|s| s.trim().starts_with("tokentrimmer."))
            .unwrap_or(false)
    }) {
        let mut out = text.trim_end().to_string();
        out.push_str("\n\n");
        return Some(out);
    }

    for line in text.lines() {
        let line = line.trim_end_matches('\r');
        let Some(data) = line
            .strip_prefix("data:")
            .map(|s| s.strip_prefix(' ').unwrap_or(s))
        else {
            continue;
        };
        let data = data.trim();
        if data.is_empty() || data == "[DONE]" {
            continue;
        }
        if let Ok(chunk) = serde_json::from_str::<ChatCompletionChunk>(data) {
            let frames = encoder.push_chunk(&chunk);
            if !frames.is_empty() {
                return Some(frames.concat());
            }
        } else if let Some(err) = parse_inband_error(data) {
            let frames = encoder.push_error(&err);
            if !frames.is_empty() {
                return Some(frames.concat());
            }
        }
    }
    None
}

/// If `data` is an OpenAI-shaped in-band error payload (`{"error":{...}}`),
/// return the parsed JSON; otherwise `None`.
fn parse_inband_error(data: &str) -> Option<Value> {
    let value: Value = serde_json::from_str(data).ok()?;
    value.get("error").is_some().then_some(value)
}

/// Find the earliest SSE frame delimiter (`\n\n` or `\r\n\r\n`) in `buf`,
/// returning `(start_index, delimiter_len)`.
fn find_sse_frame_boundary(buf: &[u8]) -> Option<(usize, usize)> {
    let lf = buf.windows(2).position(|w| w == b"\n\n").map(|p| (p, 2));
    let crlf = buf
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .map(|p| (p, 4));
    match (lf, crlf) {
        (Some(a), Some(b)) => Some(if a.0 <= b.0 { a } else { b }),
        (a, b) => a.or(b),
    }
}

fn response_id(chat_id: &str) -> String {
    if chat_id.starts_with("resp_") {
        chat_id.to_string()
    } else {
        format!("resp_{chat_id}")
    }
}

fn message_content_text(content: &MessageContent) -> String {
    match content {
        MessageContent::Text(text) => text.clone(),
        MessageContent::Parts(parts) => parts
            .iter()
            .filter_map(|part| match part {
                ContentPart::Text { text } => Some(text.as_str()),
                ContentPart::ImageUrl { .. }
                | ContentPart::InputAudio { .. }
                | ContentPart::Document { .. } => None,
            })
            .collect::<Vec<_>>()
            .join("\n"),
    }
}

fn required_content(content: Option<ResponsesContent>, role: &str) -> ApiResult<MessageContent> {
    content
        .ok_or_else(|| ApiError::InvalidRequest(format!("{role} input requires content")))?
        .into_message_content()
}

fn reasoning_effort(reasoning: Option<Value>) -> Option<String> {
    reasoning?
        .get("effort")
        .and_then(Value::as_str)
        .map(str::to_string)
}

fn is_chat_passthrough_field(key: &str) -> bool {
    matches!(
        key,
        "logit_bias" | "logprobs" | "top_logprobs" | "service_tier"
    )
}

fn is_error_body(bytes: &[u8]) -> bool {
    serde_json::from_slice::<Value>(bytes)
        .ok()
        .and_then(|v| v.get("error").cloned())
        .is_some()
}

fn non_null(value: &Value) -> bool {
    !value.is_null()
}

fn non_empty_value(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Array(items) => !items.is_empty(),
        Value::Object(map) => !map.is_empty(),
        _ => true,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn string_input_maps_to_chat_messages() {
        let req: ResponsesRequest = serde_json::from_value(json!({
            "model": "gpt-4o-mini",
            "instructions": "Be terse.",
            "input": "Summarize this",
            "max_output_tokens": 128,
            "reasoning": { "effort": "low" }
        }))
        .unwrap();

        let chat = req.into_chat_request().unwrap();
        assert_eq!(chat.model, "gpt-4o-mini");
        assert_eq!(chat.max_tokens, Some(128));
        assert_eq!(chat.reasoning_effort.as_deref(), Some("low"));
        assert_eq!(chat.messages.len(), 2);
        assert!(matches!(
            &chat.messages[0],
            Message::System {
                content: MessageContent::Text(text)
            } if text == "Be terse."
        ));
        assert!(matches!(
            &chat.messages[1],
            Message::User {
                content: MessageContent::Text(text),
                name: None
            } if text == "Summarize this"
        ));
    }

    #[test]
    fn item_input_maps_text_images_and_tool_outputs() {
        let req: ResponsesRequest = serde_json::from_value(json!({
            "model": "gpt-4o",
            "input": [
                { "role": "developer", "content": "Use metric units." },
                {
                    "role": "user",
                    "content": [
                        { "type": "input_text", "text": "Describe this." },
                        { "type": "input_image", "image_url": "https://example.com/a.png", "detail": "low" }
                    ]
                },
                { "type": "function_call_output", "call_id": "call_1", "output": { "ok": true } }
            ],
            "tools": [{
                "type": "function",
                "name": "lookup",
                "description": "Lookup a value",
                "parameters": { "type": "object", "properties": {} }
            }],
            "tool_choice": { "type": "function", "name": "lookup" }
        }))
        .unwrap();

        let chat = req.into_chat_request().unwrap();
        assert_eq!(chat.messages.len(), 3);
        assert_eq!(chat.tools[0].function.name, "lookup");
        assert!(matches!(
            &chat.tool_choice,
            Some(ToolChoice::Specific { .. })
        ));
        assert!(matches!(&chat.messages[0], Message::System { .. }));
        assert!(matches!(
            &chat.messages[1],
            Message::User {
                content: MessageContent::Parts(parts),
                ..
            } if parts.len() == 2
        ));
        assert!(matches!(
            &chat.messages[2],
            Message::Tool {
                tool_call_id,
                content: MessageContent::Text(text)
            } if tool_call_id == "call_1" && text == r#"{"ok":true}"#
        ));
    }

    #[test]
    fn chat_response_maps_to_responses_json() {
        let chat = ChatCompletionResponse {
            id: "chatcmpl_123".to_string(),
            object: "chat.completion".to_string(),
            created: 1_716_598_234,
            model: "gpt-4o-mini".to_string(),
            choices: vec![tt_shared::Choice {
                index: 0,
                message: Message::Assistant {
                    content: Some(MessageContent::Text("Hello there".to_string())),
                    tool_calls: Vec::new(),
                    name: None,
                },
                finish_reason: Some("stop".to_string()),
            }],
            usage: Usage {
                prompt_tokens: 10,
                completion_tokens: 3,
                total_tokens: 13,
                ..Usage::default()
            },
        };

        let response = chat_response_to_responses_json(&chat);
        assert_eq!(response["id"], "resp_chatcmpl_123");
        assert_eq!(response["object"], "response");
        assert_eq!(response["status"], "completed");
        assert_eq!(response["output_text"], "Hello there");
        assert_eq!(response["usage"]["input_tokens"], 10);
        assert_eq!(response["usage"]["output_tokens"], 3);
        assert_eq!(response["usage"]["total_tokens"], 13);
        assert_eq!(
            response["usage"]["input_tokens_details"]["cached_tokens"],
            0
        );
    }

    #[test]
    fn stateful_fields_are_rejected() {
        let req: ResponsesRequest = serde_json::from_value(json!({
            "model": "gpt-4o-mini",
            "input": "hi",
            "previous_response_id": "resp_old"
        }))
        .unwrap();

        assert!(matches!(
            req.into_chat_request(),
            Err(ApiError::InvalidRequest(message))
                if message.contains("previous_response_id")
        ));
    }

    fn parse_sse_events(body: &str) -> Vec<(String, Value)> {
        body.split("\n\n")
            .filter(|block| !block.trim().is_empty())
            .filter_map(|block| {
                let mut event = None;
                let mut data = None;
                for line in block.lines() {
                    let line = line.trim_end_matches('\r');
                    if let Some(ev) = line.strip_prefix("event:") {
                        event = Some(ev.trim().to_string());
                    } else if let Some(d) = line.strip_prefix("data:") {
                        data = Some(d.trim().to_string());
                    }
                }
                let ev = event?;
                let payload: Value = serde_json::from_str(&data?).ok()?;
                Some((ev, payload))
            })
            .collect()
    }

    #[test]
    fn streaming_request_sets_stream_and_include_usage() {
        let stream_req: ResponsesRequest = serde_json::from_value(json!({
            "model": "gpt-4o-mini",
            "input": "Stream this",
            "stream": true
        }))
        .unwrap();
        let chat = stream_req.into_chat_request().unwrap();
        assert!(chat.stream);
        assert_eq!(chat.stream_options, Some(json!({ "include_usage": true })));

        let non_stream_req: ResponsesRequest = serde_json::from_value(json!({
            "model": "gpt-4o-mini",
            "input": "Do not stream"
        }))
        .unwrap();
        let non_stream_chat = non_stream_req.into_chat_request().unwrap();
        assert!(!non_stream_chat.stream);
        assert!(non_stream_chat.stream_options.is_none());
    }

    #[test]
    fn responses_sse_encoder_text_deltas_and_cached_usage() {
        let mut enc = ResponsesSseEncoder::new();
        let mut raw = String::new();

        let chunks = vec![
            ChatCompletionChunk {
                id: "chatcmpl_abc".into(),
                object: "chat.completion.chunk".into(),
                created: 1_716_598_234,
                model: "gpt-4o-mini".into(),
                choices: vec![tt_shared::messages::ChunkChoice {
                    index: 0,
                    delta: tt_shared::messages::ChunkDelta {
                        role: Some("assistant".into()),
                        content: None,
                        tool_calls: vec![],
                        extra: Default::default(),
                    },
                    finish_reason: None,
                    extra: Default::default(),
                }],
                usage: None,
                extra: Default::default(),
            },
            ChatCompletionChunk {
                id: "chatcmpl_abc".into(),
                object: "chat.completion.chunk".into(),
                created: 1_716_598_234,
                model: "gpt-4o-mini".into(),
                choices: vec![tt_shared::messages::ChunkChoice {
                    index: 0,
                    delta: tt_shared::messages::ChunkDelta {
                        role: None,
                        content: Some("Hello".into()),
                        tool_calls: vec![],
                        extra: Default::default(),
                    },
                    finish_reason: None,
                    extra: Default::default(),
                }],
                usage: None,
                extra: Default::default(),
            },
            ChatCompletionChunk {
                id: "chatcmpl_abc".into(),
                object: "chat.completion.chunk".into(),
                created: 1_716_598_234,
                model: "gpt-4o-mini".into(),
                choices: vec![tt_shared::messages::ChunkChoice {
                    index: 0,
                    delta: tt_shared::messages::ChunkDelta {
                        role: None,
                        content: Some(" world!".into()),
                        tool_calls: vec![],
                        extra: Default::default(),
                    },
                    finish_reason: Some("stop".into()),
                    extra: Default::default(),
                }],
                usage: None,
                extra: Default::default(),
            },
            ChatCompletionChunk {
                id: "chatcmpl_abc".into(),
                object: "chat.completion.chunk".into(),
                created: 1_716_598_234,
                model: "gpt-4o-mini".into(),
                choices: vec![],
                usage: Some(Usage {
                    prompt_tokens: 1200,
                    completion_tokens: 15,
                    total_tokens: 1215,
                    cached_tokens: 960,
                    cache_read_input_tokens: Some(960),
                    ..Usage::default()
                }),
                extra: Default::default(),
            },
        ];

        for chunk in &chunks {
            raw.push_str(&enc.push_chunk(chunk).concat());
        }
        raw.push_str(&enc.finish().concat());
        // Calling finish a second time must be a no-op.
        assert!(enc.finish().is_empty());

        let events = parse_sse_events(&raw);
        let names: Vec<&str> = events.iter().map(|(e, _)| e.as_str()).collect();
        assert_eq!(
            names,
            vec![
                "response.created",
                "response.output_item.added",
                "response.content_part.added",
                "response.output_text.delta",
                "response.output_text.delta",
                "response.output_text.done",
                "response.content_part.done",
                "response.output_item.done",
                "response.completed",
            ]
        );

        // Sequence numbers must increment monotonically from 0.
        for (idx, (_, payload)) in events.iter().enumerate() {
            assert_eq!(payload["sequence_number"], idx as u64);
        }

        assert_eq!(events[0].1["response"]["id"], "resp_chatcmpl_abc");
        assert_eq!(events[0].1["response"]["status"], "in_progress");
        assert_eq!(events[0].1["response"]["model"], "gpt-4o-mini");
        assert_eq!(events[3].1["delta"], "Hello");
        assert_eq!(events[4].1["delta"], " world!");
        assert_eq!(events[5].1["text"], "Hello world!");

        let completed = &events.last().unwrap().1["response"];
        assert_eq!(completed["id"], "resp_chatcmpl_abc");
        assert_eq!(completed["status"], "completed");
        assert_eq!(completed["output_text"], "Hello world!");
        assert_eq!(completed["output"].as_array().unwrap().len(), 1);
        assert_eq!(completed["output"][0]["type"], "message");
        assert_eq!(completed["output"][0]["content"][0]["text"], "Hello world!");
        assert_eq!(completed["usage"]["input_tokens"], 1200);
        assert_eq!(completed["usage"]["output_tokens"], 15);
        assert_eq!(completed["usage"]["total_tokens"], 1215);
        assert_eq!(
            completed["usage"]["input_tokens_details"]["cached_tokens"],
            960
        );
    }

    #[test]
    fn responses_sse_encoder_tool_call_deltas_cumulative_and_incremental() {
        // 1. Cumulative snapshots (Anthropic-style streaming tool calls).
        let mut enc = ResponsesSseEncoder::new();
        let make_tc_chunk = |id: &str, name: &str, args: &str| ChatCompletionChunk {
            id: "chatcmpl_tc".into(),
            object: "chat.completion.chunk".into(),
            created: 1_716_598_234,
            model: "gpt-4o".into(),
            choices: vec![tt_shared::messages::ChunkChoice {
                index: 0,
                delta: tt_shared::messages::ChunkDelta {
                    role: None,
                    content: None,
                    tool_calls: vec![ToolCall {
                        id: id.into(),
                        r#type: "function".into(),
                        function: ToolCallFunction {
                            name: name.into(),
                            arguments: args.into(),
                        },
                    }],
                    extra: Default::default(),
                },
                finish_reason: None,
                extra: Default::default(),
            }],
            usage: None,
            extra: Default::default(),
        };

        let mut raw = String::new();
        raw.push_str(
            &enc.push_chunk(&make_tc_chunk("call_1", "get_weather", "{\"city\""))
                .concat(),
        );
        raw.push_str(
            &enc.push_chunk(&make_tc_chunk("call_1", "get_weather", "{\"city\":\"SF\"}"))
                .concat(),
        );
        raw.push_str(&enc.finish().concat());

        let events = parse_sse_events(&raw);
        let names: Vec<&str> = events.iter().map(|(e, _)| e.as_str()).collect();
        assert_eq!(
            names,
            vec![
                "response.created",
                "response.output_item.added",
                "response.function_call_arguments.delta",
                "response.function_call_arguments.delta",
                "response.function_call_arguments.done",
                "response.output_item.done",
                "response.completed",
            ]
        );
        assert_eq!(events[1].1["item"]["type"], "function_call");
        assert_eq!(events[1].1["item"]["call_id"], "call_1");
        assert_eq!(events[1].1["item"]["name"], "get_weather");
        assert_eq!(events[2].1["delta"], "{\"city\"");
        assert_eq!(events[3].1["delta"], ":\"SF\"}");
        assert_eq!(events[4].1["arguments"], "{\"city\":\"SF\"}");
        assert_eq!(events[4].1["name"], "get_weather");
        assert_eq!(
            events[6].1["response"]["output"][0]["arguments"],
            "{\"city\":\"SF\"}"
        );

        // 2. Incremental fragments (raw OpenAI-style deltas, even with empty continuation id/name).
        let mut inc_enc = ResponsesSseEncoder::new();
        let mut inc_raw = String::new();
        inc_raw.push_str(
            &inc_enc
                .push_chunk(&make_tc_chunk("call_2", "lookup", "{\"key\":"))
                .concat(),
        );
        inc_raw.push_str(
            &inc_enc
                .push_chunk(&make_tc_chunk("", "", "\"val\"}"))
                .concat(),
        );
        inc_raw.push_str(&inc_enc.finish().concat());

        let inc_events = parse_sse_events(&inc_raw);
        let deltas: Vec<&str> = inc_events
            .iter()
            .filter(|(e, _)| e == "response.function_call_arguments.delta")
            .map(|(_, p)| p["delta"].as_str().unwrap())
            .collect();
        assert_eq!(deltas, vec!["{\"key\":", "\"val\"}"]);
        let done = inc_events
            .iter()
            .find(|(e, _)| e == "response.function_call_arguments.done")
            .unwrap();
        assert_eq!(done.1["arguments"], "{\"key\":\"val\"}");
        assert_eq!(done.1["item_id"], "call_2");
    }

    #[test]
    fn responses_sse_encoder_mixed_text_and_tool_call() {
        let mut enc = ResponsesSseEncoder::new();
        let mut raw = String::new();

        raw.push_str(
            &enc.push_chunk(&ChatCompletionChunk {
                id: "chatcmpl_mix".into(),
                object: "chat.completion.chunk".into(),
                created: 100,
                model: "gpt-4o".into(),
                choices: vec![tt_shared::messages::ChunkChoice {
                    index: 0,
                    delta: tt_shared::messages::ChunkDelta {
                        role: Some("assistant".into()),
                        content: Some("Checking...".into()),
                        tool_calls: vec![],
                        extra: Default::default(),
                    },
                    finish_reason: None,
                    extra: Default::default(),
                }],
                usage: None,
                extra: Default::default(),
            })
            .concat(),
        );
        raw.push_str(
            &enc.push_chunk(&ChatCompletionChunk {
                id: "chatcmpl_mix".into(),
                object: "chat.completion.chunk".into(),
                created: 100,
                model: "gpt-4o".into(),
                choices: vec![tt_shared::messages::ChunkChoice {
                    index: 0,
                    delta: tt_shared::messages::ChunkDelta {
                        role: None,
                        content: None,
                        tool_calls: vec![ToolCall {
                            id: "call_mix".into(),
                            r#type: "function".into(),
                            function: ToolCallFunction {
                                name: "ping".into(),
                                arguments: "{}".into(),
                            },
                        }],
                        extra: Default::default(),
                    },
                    finish_reason: Some("tool_calls".into()),
                    extra: Default::default(),
                }],
                usage: None,
                extra: Default::default(),
            })
            .concat(),
        );
        raw.push_str(&enc.finish().concat());

        let events = parse_sse_events(&raw);
        let completed = &events.last().unwrap().1["response"];
        let outputs = completed["output"].as_array().unwrap();
        assert_eq!(outputs.len(), 2);
        assert_eq!(outputs[0]["type"], "message");
        assert_eq!(outputs[0]["content"][0]["text"], "Checking...");
        assert_eq!(outputs[1]["type"], "function_call");
        assert_eq!(outputs[1]["call_id"], "call_mix");
        assert_eq!(completed["output_text"], "Checking...");
    }

    #[test]
    fn responses_sse_encoder_empty_error_and_tt_frames() {
        // Empty stream emits response.created + response.completed with zeroed usage.
        let mut empty_enc = ResponsesSseEncoder::new();
        let empty_raw = empty_enc.finish().concat();
        let empty_events = parse_sse_events(&empty_raw);
        let empty_names: Vec<&str> = empty_events.iter().map(|(e, _)| e.as_str()).collect();
        assert_eq!(empty_names, vec!["response.created", "response.completed"]);
        assert_eq!(empty_events[1].1["response"]["output"], json!([]));
        assert_eq!(
            empty_events[1].1["response"]["usage"]["input_tokens_details"]["cached_tokens"],
            0
        );

        // [DONE] and keep-alive comments produce None.
        let mut enc = ResponsesSseEncoder::new();
        assert!(process_openai_frame(b"data: [DONE]\n\n", &mut enc).is_none());
        assert!(process_openai_frame(b": keep-alive\n\n", &mut enc).is_none());

        // tokentrimmer.* SSE frames are forwarded verbatim.
        let tt_out = process_openai_frame(
            b"event: tokentrimmer.usage\ndata: {\"cost_usd\":0.002}\n\n",
            &mut enc,
        )
        .expect("tokentrimmer.usage forwarded");
        assert!(tt_out.starts_with("event: tokentrimmer.usage\n"));
        assert!(tt_out.ends_with("\n\n"));

        // In-band upstream error becomes event: error and suppresses response.completed.
        let err_frame =
            b"data: {\"error\":{\"message\":\"upstream failed\",\"type\":\"upstream_error\"}}\n\n";
        let err_out = process_openai_frame(err_frame, &mut enc).expect("error frame surfaced");
        let err_events = parse_sse_events(&err_out);
        assert_eq!(err_events.len(), 1);
        assert_eq!(err_events[0].0, "error");
        assert_eq!(err_events[0].1["type"], "error");
        assert_eq!(err_events[0].1["code"], "upstream_error");
        assert_eq!(err_events[0].1["message"], "upstream failed");
        assert!(enc.finish().is_empty());
    }

    #[tokio::test]
    async fn responses_streaming_handler_end_to_end() {
        use std::sync::{Arc, Mutex};

        use async_trait::async_trait;
        use axum::http::{Request, StatusCode};
        use futures::stream::BoxStream;
        use tower::ServiceExt;
        use tt_shared::{
            messages::{Choice, ChunkChoice, ChunkDelta},
            pricing::Capability,
            EmbeddingsRequest, EmbeddingsResponse, ModelInfo, ModelPricing, Provider,
            ProviderError, RequestContext,
        };

        use crate::{build_router, ProviderRegistry};

        struct MockStreamingProvider {
            seen: Arc<Mutex<Vec<ChatCompletionRequest>>>,
        }

        #[async_trait]
        impl Provider for MockStreamingProvider {
            fn id(&self) -> &'static str {
                "openai"
            }
            fn models(&self) -> Vec<ModelInfo> {
                vec![ModelInfo {
                    id: "gpt-4o-mini".into(),
                    provider: "openai".into(),
                    capabilities: vec![Capability::Text, Capability::Streaming],
                    max_input_tokens: 128_000,
                    max_output_tokens: 4096,
                }]
            }
            fn pricing(&self, _model: &str) -> Option<ModelPricing> {
                Some(ModelPricing {
                    input_per_million: 0.15,
                    output_per_million: 0.60,
                    cached_input_per_million: Some(0.075),
                    cache_write_per_million: None,
                    batch_input_per_million: None,
                    batch_output_per_million: None,
                    flex_input_per_million: None,
                    flex_output_per_million: None,
                    prompt_cache_min_tokens: None,
                    effective_at: chrono::Utc::now(),
                    verified_at: None,
                })
            }
            async fn chat_completion(
                &self,
                req: ChatCompletionRequest,
                _ctx: &RequestContext,
            ) -> Result<ChatCompletionResponse, ProviderError> {
                self.seen.lock().unwrap().push(req.clone());
                Ok(ChatCompletionResponse {
                    id: "chatcmpl_sync".into(),
                    object: "chat.completion".into(),
                    created: 1_716_598_234,
                    model: req.model,
                    choices: vec![Choice {
                        index: 0,
                        message: Message::Assistant {
                            content: Some(MessageContent::Text("Sync reply".into())),
                            tool_calls: vec![],
                            name: None,
                        },
                        finish_reason: Some("stop".into()),
                    }],
                    usage: Usage {
                        prompt_tokens: 500,
                        completion_tokens: 10,
                        total_tokens: 510,
                        cached_tokens: 400,
                        cache_read_input_tokens: Some(400),
                        ..Usage::default()
                    },
                })
            }
            async fn chat_completion_stream(
                &self,
                req: ChatCompletionRequest,
                _ctx: &RequestContext,
            ) -> Result<BoxStream<'static, Result<ChatCompletionChunk, ProviderError>>, ProviderError>
            {
                self.seen.lock().unwrap().push(req.clone());
                let chunks = if req.tools.is_empty() {
                    vec![
                        ChatCompletionChunk {
                            id: "chatcmpl_e2e".into(),
                            object: "chat.completion.chunk".into(),
                            created: 1_716_598_234,
                            model: req.model.clone(),
                            choices: vec![ChunkChoice {
                                index: 0,
                                delta: ChunkDelta {
                                    role: Some("assistant".into()),
                                    content: Some("Hi ".into()),
                                    tool_calls: vec![],
                                    extra: Default::default(),
                                },
                                finish_reason: None,
                                extra: Default::default(),
                            }],
                            usage: None,
                            extra: Default::default(),
                        },
                        ChatCompletionChunk {
                            id: "chatcmpl_e2e".into(),
                            object: "chat.completion.chunk".into(),
                            created: 1_716_598_234,
                            model: req.model.clone(),
                            choices: vec![ChunkChoice {
                                index: 0,
                                delta: ChunkDelta {
                                    role: None,
                                    content: Some("there".into()),
                                    tool_calls: vec![],
                                    extra: Default::default(),
                                },
                                finish_reason: Some("stop".into()),
                                extra: Default::default(),
                            }],
                            usage: None,
                            extra: Default::default(),
                        },
                        ChatCompletionChunk {
                            id: "chatcmpl_e2e".into(),
                            object: "chat.completion.chunk".into(),
                            created: 1_716_598_234,
                            model: req.model,
                            choices: vec![],
                            usage: Some(Usage {
                                prompt_tokens: 1000,
                                completion_tokens: 8,
                                total_tokens: 1008,
                                cached_tokens: 800,
                                cache_read_input_tokens: Some(800),
                                ..Usage::default()
                            }),
                            extra: Default::default(),
                        },
                    ]
                } else {
                    vec![ChatCompletionChunk {
                        id: "chatcmpl_tools".into(),
                        object: "chat.completion.chunk".into(),
                        created: 1_716_598_234,
                        model: req.model.clone(),
                        choices: vec![ChunkChoice {
                            index: 0,
                            delta: ChunkDelta {
                                role: Some("assistant".into()),
                                content: None,
                                tool_calls: vec![ToolCall {
                                    id: "call_e2e".into(),
                                    r#type: "function".into(),
                                    function: ToolCallFunction {
                                        name: "alpha".into(),
                                        arguments: "{\"x\":1}".into(),
                                    },
                                }],
                                extra: Default::default(),
                            },
                            finish_reason: Some("tool_calls".into()),
                            extra: Default::default(),
                        }],
                        usage: Some(Usage {
                            prompt_tokens: 200,
                            completion_tokens: 12,
                            total_tokens: 212,
                            cached_tokens: 100,
                            cache_read_input_tokens: Some(100),
                            ..Usage::default()
                        }),
                        extra: Default::default(),
                    }]
                };
                Ok(futures::stream::iter(chunks.into_iter().map(Ok)).boxed())
            }
            async fn embeddings(
                &self,
                _req: EmbeddingsRequest,
                _ctx: &RequestContext,
            ) -> Result<EmbeddingsResponse, ProviderError> {
                Err(ProviderError::Unsupported("not used".into()))
            }
        }

        let seen = Arc::new(Mutex::new(Vec::new()));
        let mut registry = ProviderRegistry::new();
        registry.register(Arc::new(MockStreamingProvider {
            seen: Arc::clone(&seen),
        }));
        let app = build_router(AppState::new(registry));

        // 1. Streaming text request.
        let req = Request::builder()
            .method("POST")
            .uri("/v1/responses")
            .header("content-type", "application/json")
            .header("authorization", "Bearer test")
            .body(Body::from(
                json!({
                    "model": "gpt-4o-mini",
                    "instructions": "Be brief.",
                    "input": "Say hi",
                    "stream": true
                })
                .to_string(),
            ))
            .unwrap();

        let resp = app.clone().oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        assert!(resp
            .headers()
            .get(header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .is_some_and(|ct| ct.contains("text/event-stream")));
        assert_eq!(
            resp.headers()
                .get(header::CACHE_CONTROL)
                .and_then(|v| v.to_str().ok()),
            Some("no-cache")
        );
        assert!(resp.headers().contains_key("x-tokentrimmer-trace-id"));
        assert_eq!(
            resp.headers()
                .get("x-tokentrimmer-provider")
                .and_then(|v| v.to_str().ok()),
            Some("openai")
        );

        let bytes = axum::body::to_bytes(resp.into_body(), 64 * 1024)
            .await
            .unwrap();
        let body = std::str::from_utf8(&bytes).unwrap();
        let events = parse_sse_events(body);
        assert_eq!(events[0].0, "response.created");
        let completed = events
            .iter()
            .find(|(e, _)| e == "response.completed")
            .expect("response.completed emitted");
        assert_eq!(completed.1["response"]["output_text"], "Hi there");
        assert_eq!(completed.1["response"]["usage"]["input_tokens"], 1000);
        assert_eq!(completed.1["response"]["usage"]["output_tokens"], 8);
        assert_eq!(completed.1["response"]["usage"]["total_tokens"], 1008);
        assert_eq!(
            completed.1["response"]["usage"]["input_tokens_details"]["cached_tokens"],
            800
        );

        // 2. Streaming tool call with X-TokenTrimmer-Canonicalize-Tools: 1.
        let tool_req = Request::builder()
            .method("POST")
            .uri("/v1/responses")
            .header("content-type", "application/json")
            .header("authorization", "Bearer test")
            .header("x-tokentrimmer-canonicalize-tools", "1")
            .body(Body::from(
                json!({
                    "model": "gpt-4o-mini",
                    "input": "Call alpha",
                    "stream": true,
                    "tools": [
                        { "type": "function", "name": "zebra", "parameters": { "b": 2, "a": 1 } },
                        { "type": "function", "name": "alpha", "parameters": { "type": "object" } }
                    ]
                })
                .to_string(),
            ))
            .unwrap();

        let tool_resp = app.clone().oneshot(tool_req).await.unwrap();
        assert_eq!(tool_resp.status(), StatusCode::OK);
        let tool_bytes = axum::body::to_bytes(tool_resp.into_body(), 64 * 1024)
            .await
            .unwrap();
        let tool_events = parse_sse_events(std::str::from_utf8(&tool_bytes).unwrap());
        assert!(tool_events.iter().any(
            |(e, p)| e == "response.function_call_arguments.delta" && p["delta"] == "{\"x\":1}"
        ));
        assert!(tool_events
            .iter()
            .any(|(e, p)| e == "response.function_call_arguments.done"
                && p["arguments"] == "{\"x\":1}"));

        // 3. Non-streaming behavior preserved 100% including cached token usage.
        let sync_req = Request::builder()
            .method("POST")
            .uri("/v1/responses")
            .header("content-type", "application/json")
            .header("authorization", "Bearer test")
            .body(Body::from(
                json!({
                    "model": "gpt-4o-mini",
                    "input": "Sync hi"
                })
                .to_string(),
            ))
            .unwrap();

        let sync_resp = app.oneshot(sync_req).await.unwrap();
        assert_eq!(sync_resp.status(), StatusCode::OK);
        assert!(sync_resp
            .headers()
            .get(header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .is_some_and(|ct| ct.contains("application/json")));
        let sync_bytes = axum::body::to_bytes(sync_resp.into_body(), 64 * 1024)
            .await
            .unwrap();
        let sync_json: Value = serde_json::from_slice(&sync_bytes).unwrap();
        assert_eq!(sync_json["output_text"], "Sync reply");
        assert_eq!(
            sync_json["usage"]["input_tokens_details"]["cached_tokens"],
            400
        );

        let recorded = seen.lock().unwrap();
        assert_eq!(recorded.len(), 3);
        assert!(recorded[0].stream);
        assert_eq!(
            recorded[0].stream_options,
            Some(json!({ "include_usage": true }))
        );
        assert_eq!(
            recorded[1]
                .tools
                .iter()
                .map(|t| t.function.name.as_str())
                .collect::<Vec<_>>(),
            vec!["alpha", "zebra"]
        );
        assert!(!recorded[2].stream);
    }
}
