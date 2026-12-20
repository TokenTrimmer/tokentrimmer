//! Cache-key derivation for [`ChatCompletionRequest`].
//!
//! The key is a lowercase SHA-256 hex digest of a canonical JSON object that
//! includes only the fields that affect model outputs.  Fields that are
//! transparent to the model (e.g. `stream`, `n`, `seed`, `user`,
//! `tt_extras`) are deliberately excluded so that requests differing only in
//! those fields share the same cache entry.
//!
//! ## Content normalization (key derivation ONLY)
//!
//! When building the canonical JSON object used for hashing, **text segments
//! in message content are normalized** so that requests that are semantically
//! identical but differ only in trivial ways (trailing whitespace, Unicode
//! encoding form) hash to the same key.  The normalization applied is:
//!
//! 1. **Unicode NFC** — converts characters to Canonical Decomposition followed
//!    by Canonical Composition (e.g. `é` as two code-points → one code-point).
//! 2. **Trailing whitespace trim** — removes `\t`, `\n`, `\r`, space from the
//!    end of each text segment.
//!
//! IMPORTANT: This normalization affects **only the bytes fed to the SHA-256
//! hash**.  The request forwarded upstream to the provider is **never
//! modified** — callers see their original content reflected back verbatim.
//!
//! ## Model-alias canonicalization (opt-in)
//!
//! Mapping dated model snapshots to floating aliases (e.g. `gpt-4o-2024-08-06`
//! → `gpt-4o`) is exposed here as an **opt-in hook** ([`ModelCanonicalizer`]),
//! not a default.  A dated snapshot and its floating alias can differ in
//! capabilities or system-prompt defaults, so collapsing them is correct ONLY
//! for pairs a registry asserts are identical.  [`cache_key`] therefore uses the
//! no-op [`IdentityCanonicalizer`] (key derivation is unchanged); a caller that
//! holds an asserted-identical alias map opts in via [`cache_key_with`] with an
//! [`AliasMapCanonicalizer`], so requests pinning an identical snapshot share
//! one cache entry instead of fragmenting (higher hit rate, no correctness
//! risk).
//!
//! [`ChatCompletionRequest`]: tt_shared::messages::ChatCompletionRequest

use std::borrow::Cow;
use std::collections::HashMap;
use std::io;

use serde::{Serialize, Serializer};
use sha2::{Digest, Sha256};
use tt_shared::messages::{
    CachePrunePolicy, ChatCompletionRequest, ContentPart, DocumentPart, DocumentSource, ImageUrl,
    InputAudio, Message, MessageContent, ResponseFormat, Tool, ToolCall, ToolCallFunction,
    ToolChoice, ToolChoiceFunction, ToolFunction,
};
use unicode_normalization::UnicodeNormalization as _;

// ---------------------------------------------------------------------------
// Model-alias canonicalization hook (COST-5)
// ---------------------------------------------------------------------------

/// Maps a (possibly dated-snapshot) model id to the canonical id used for cache
/// identity, so requests pinning a dated snapshot of a model a registry asserts
/// is identical to its floating alias (e.g. `gpt-4o-2024-08-06` → `gpt-4o`)
/// share one cache entry instead of fragmenting across snapshots.
///
/// # Correctness contract
///
/// An implementation MUST collapse two ids ONLY when a registry asserts the two
/// produce identical outputs for identical inputs. A dated snapshot and its
/// floating alias can otherwise differ in capabilities or system-prompt
/// defaults, and serving one's cached response for the other is a correctness
/// bug, not a hit-rate win. When in doubt, leave the id unchanged
/// ([`IdentityCanonicalizer`]).
pub trait ModelCanonicalizer {
    /// The canonical cache identity for `model`. Return `model` unchanged when
    /// no asserted-identical alias is known.
    fn canonicalize<'a>(&self, model: &'a str) -> Cow<'a, str>;
}

/// The no-op canonicalizer: every id is its own cache identity. This is the
/// default used by [`cache_key`], so the default key derivation is unchanged —
/// no snapshot is ever collapsed unless a caller opts in via [`cache_key_with`]
/// with a populated [`AliasMapCanonicalizer`].
#[derive(Debug, Clone, Copy, Default)]
pub struct IdentityCanonicalizer;

impl ModelCanonicalizer for IdentityCanonicalizer {
    fn canonicalize<'a>(&self, model: &'a str) -> Cow<'a, str> {
        Cow::Borrowed(model)
    }
}

/// A canonicalizer backed by an explicit `dated-snapshot → canonical-alias` map.
///
/// The map is supplied by the caller from a source that ASSERTS the pairs are
/// identical (the correctness contract on [`ModelCanonicalizer`]). An id absent
/// from the map is left unchanged.
#[derive(Debug, Clone, Default)]
pub struct AliasMapCanonicalizer {
    aliases: HashMap<String, String>,
}

impl AliasMapCanonicalizer {
    /// Build from a map of `dated-snapshot → canonical-alias` pairs the caller
    /// has asserted are identical.
    #[must_use]
    pub fn new(aliases: HashMap<String, String>) -> Self {
        Self { aliases }
    }
}

impl ModelCanonicalizer for AliasMapCanonicalizer {
    fn canonicalize<'a>(&self, model: &'a str) -> Cow<'a, str> {
        match self.aliases.get(model) {
            Some(canonical) => Cow::Owned(canonical.clone()),
            None => Cow::Borrowed(model),
        }
    }
}

/// Derive a stable, hex-encoded SHA-256 cache key from `req`.
///
/// Two requests that differ *only* in `stream`, `n`, `seed`, `user`, or
/// `tt_extras` will produce the **same** key.  All other semantic fields
/// contribute to the key.
///
/// `stop` sequences are sorted lexicographically before hashing so that
/// `["a","b"]` and `["b","a"]` produce the same key.
///
/// Floating-point fields (`temperature`, `top_p`, `presence_penalty`,
/// `frequency_penalty`) are rounded to 6 decimal places before serialization
/// to avoid hash churn from tiny floating-point representation differences.
pub fn cache_key(req: &ChatCompletionRequest) -> String {
    cache_key_with(req, &IdentityCanonicalizer)
}

/// Derive a cache key like [`cache_key`], but canonicalize the request's model
/// id through `canonicalizer` first.
///
/// With [`IdentityCanonicalizer`] this is byte-for-byte identical to
/// [`cache_key`]. With a populated [`AliasMapCanonicalizer`], a request pinning
/// a dated snapshot the caller asserts is identical to its floating alias hashes
/// to the SAME key as the alias — so the L1/L2 cache does not fragment across
/// snapshots. Every other field contributes to the key exactly as in
/// [`cache_key`].
pub fn cache_key_with(
    req: &ChatCompletionRequest,
    canonicalizer: &dyn ModelCanonicalizer,
) -> String {
    cache_key_with_policy(
        req,
        canonicalizer,
        tt_shared::messages::CachePrunePolicy::None,
    )
}

/// Derive a cache key with explicit [`ModelCanonicalizer`] and [`tt_shared::messages::CachePrunePolicy`].
///
/// When a prune policy like [`CachePrunePolicy::Whitespace`] or [`CachePrunePolicy::Tools`] is active,
/// extra non-semantic noise (multiline empty pads, volatile tool whitespace) is pruned before hashing,
/// increasing cache hit rates across equivalent conversations.
pub fn cache_key_with_policy(
    req: &ChatCompletionRequest,
    canonicalizer: &dyn ModelCanonicalizer,
    policy: CachePrunePolicy,
) -> String {
    let canonical_model = canonicalizer.canonicalize(&req.model);
    let canonical = CanonicalRequest::new(req, canonical_model.as_ref(), policy);
    let mut writer = Sha256Writer(Sha256::new());
    serde_json::to_writer(&mut writer, &canonical)
        .expect("canonical request is always serializable");
    hex::encode(writer.0.finalize())
}

/// [`io::Write`] adapter that feeds serialized JSON bytes directly into a
/// [`Sha256`] hasher without allocating an intermediate `Vec<u8>` or
/// `serde_json::Value` DOM.
struct Sha256Writer(Sha256);

impl io::Write for Sha256Writer {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0.update(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// Round an `f32` to 6 decimal places, returning it as an `f64` for JSON
/// serialization precision.
fn round6(v: f32) -> f64 {
    let factor = 1_000_000.0_f64;
    ((v as f64) * factor).round() / factor
}

/// Normalize text for cache-key hashing.
///
/// Pure-ASCII inputs are already in Unicode NFC form, so when `policy` is
/// [`CachePrunePolicy::None`] (the default hot path) this borrows the
/// trailing-whitespace-trimmed subslice directly with zero heap allocation.
fn normalize_text_for_key_with_policy(s: &str, policy: CachePrunePolicy) -> Cow<'_, str> {
    let normalized: Cow<'_, str> = if s.is_ascii() {
        Cow::Borrowed(s.trim_end_matches([' ', '\t', '\n', '\r']))
    } else {
        let mut nfc: String = s.nfc().collect();
        let trimmed_len = nfc.trim_end_matches([' ', '\t', '\n', '\r']).len();
        nfc.truncate(trimmed_len);
        Cow::Owned(nfc)
    };

    match policy {
        CachePrunePolicy::None => normalized,
        CachePrunePolicy::Auto | CachePrunePolicy::Whitespace => {
            // Standardize CRLF to LF then collapse 3+ consecutive newlines into 2.
            if !normalized.contains('\r') && !normalized.contains("\n\n\n") {
                return normalized;
            }
            let standardized = normalized.replace("\r\n", "\n").replace('\r', "\n");
            let mut out = String::with_capacity(standardized.len());
            let mut newline_count = 0;
            for c in standardized.chars() {
                if c == '\n' {
                    newline_count += 1;
                    if newline_count <= 2 {
                        out.push(c);
                    }
                } else {
                    newline_count = 0;
                    out.push(c);
                }
            }
            Cow::Owned(out)
        }
        CachePrunePolicy::Tools => {
            // Minify JSON if valid JSON payload in tool output/arguments.
            if let Ok(v) = serde_json::from_str::<serde_json::Value>(normalized.as_ref()) {
                match serde_json::to_string(&v) {
                    Ok(minified) => Cow::Owned(minified),
                    Err(_) => normalized,
                }
            } else {
                normalized
            }
        }
        _ => normalized,
    }
}

// ---------------------------------------------------------------------------
// Zero-Value borrowing canonical serializers
//
// Every struct / enum below declares its JSON object keys in strict
// alphabetical order so that `serde_json::to_writer` emits byte-for-byte
// identical JSON to the legacy `serde_json::to_value` (`BTreeMap`-backed)
// canonicalizer — preserving 100% L1 cache key continuity on deploy.
// ---------------------------------------------------------------------------

#[derive(Serialize)]
struct CanonicalRequest<'a> {
    extra: Option<CanonicalExtra<'a>>,
    frequency_penalty: Option<f64>,
    max_completion_tokens: Option<u32>,
    max_tokens: Option<u32>,
    messages: CanonicalMessages<'a>,
    model: &'a str,
    parallel_tool_calls: Option<bool>,
    presence_penalty: Option<f64>,
    reasoning_effort: Option<&'a str>,
    response_format: Option<CanonicalResponseFormat<'a>>,
    stop: CanonicalStop<'a>,
    temperature: Option<f64>,
    tool_choice: Option<CanonicalToolChoice<'a>>,
    tools: Option<CanonicalTools<'a>>,
    top_p: Option<f64>,
}

impl<'a> CanonicalRequest<'a> {
    fn new(req: &'a ChatCompletionRequest, model: &'a str, policy: CachePrunePolicy) -> Self {
        Self {
            extra: if req.extra.is_empty() {
                None
            } else {
                Some(CanonicalExtra(&req.extra))
            },
            frequency_penalty: req.frequency_penalty.map(round6),
            max_completion_tokens: req.max_completion_tokens,
            max_tokens: req.max_tokens,
            messages: CanonicalMessages {
                messages: &req.messages,
                policy,
            },
            model,
            parallel_tool_calls: req.parallel_tool_calls,
            presence_penalty: req.presence_penalty.map(round6),
            reasoning_effort: req.reasoning_effort.as_deref(),
            response_format: req
                .response_format
                .as_ref()
                .map(CanonicalResponseFormat::from_ref),
            stop: CanonicalStop(&req.stop),
            temperature: req.temperature.map(round6),
            tool_choice: req.tool_choice.as_ref().map(CanonicalToolChoice::from_ref),
            tools: if req.tools.is_empty() {
                None
            } else {
                Some(CanonicalTools(&req.tools))
            },
            top_p: req.top_p.map(round6),
        }
    }
}

struct CanonicalExtra<'a>(&'a HashMap<String, serde_json::Value>);

impl Serialize for CanonicalExtra<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut entries: Vec<(&str, &serde_json::Value)> =
            self.0.iter().map(|(k, v)| (k.as_str(), v)).collect();
        entries.sort_unstable_by(|a, b| a.0.cmp(b.0));
        serializer.collect_map(entries)
    }
}

struct CanonicalStop<'a>(&'a [String]);

impl Serialize for CanonicalStop<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        if self.0.len() <= 1 {
            return self.0.serialize(serializer);
        }
        let mut sorted: Vec<&str> = self.0.iter().map(String::as_str).collect();
        sorted.sort_unstable();
        sorted.serialize(serializer)
    }
}

struct CanonicalMessages<'a> {
    messages: &'a [Message],
    policy: CachePrunePolicy,
}

impl Serialize for CanonicalMessages<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_seq(
            self.messages
                .iter()
                .map(|msg| CanonicalMessage::from_ref(msg, self.policy)),
        )
    }
}

#[derive(Serialize)]
#[serde(untagged)]
enum CanonicalMessage<'a> {
    System {
        content: CanonicalContent<'a>,
        role: &'static str,
    },
    User {
        content: CanonicalContent<'a>,
        #[serde(skip_serializing_if = "Option::is_none")]
        name: Option<&'a str>,
        role: &'static str,
    },
    Assistant {
        #[serde(skip_serializing_if = "Option::is_none")]
        content: Option<CanonicalContent<'a>>,
        #[serde(skip_serializing_if = "Option::is_none")]
        name: Option<&'a str>,
        role: &'static str,
        #[serde(skip_serializing_if = "Option::is_none")]
        tool_calls: Option<CanonicalToolCalls<'a>>,
    },
    Tool {
        content: CanonicalContent<'a>,
        role: &'static str,
        tool_call_id: &'a str,
    },
}

impl<'a> CanonicalMessage<'a> {
    fn from_ref(msg: &'a Message, policy: CachePrunePolicy) -> Self {
        match msg {
            Message::System { content } => Self::System {
                content: CanonicalContent { content, policy },
                role: "system",
            },
            Message::User { content, name } => Self::User {
                content: CanonicalContent { content, policy },
                name: name.as_deref(),
                role: "user",
            },
            Message::Assistant {
                content,
                tool_calls,
                name,
            } => Self::Assistant {
                content: content
                    .as_ref()
                    .map(|c| CanonicalContent { content: c, policy }),
                name: name.as_deref(),
                role: "assistant",
                tool_calls: if tool_calls.is_empty() {
                    None
                } else {
                    Some(CanonicalToolCalls(tool_calls))
                },
            },
            Message::Tool {
                content,
                tool_call_id,
            } => Self::Tool {
                content: CanonicalContent { content, policy },
                role: "tool",
                tool_call_id: tool_call_id.as_str(),
            },
        }
    }
}

struct CanonicalContent<'a> {
    content: &'a MessageContent,
    policy: CachePrunePolicy,
}

impl Serialize for CanonicalContent<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self.content {
            MessageContent::Text(s) => {
                normalize_text_for_key_with_policy(s, self.policy).serialize(serializer)
            }
            MessageContent::Parts(parts) => serializer.collect_seq(
                parts
                    .iter()
                    .map(|part| CanonicalContentPart::from_ref(part, self.policy)),
            ),
        }
    }
}

#[derive(Serialize)]
#[serde(untagged)]
enum CanonicalContentPart<'a> {
    Text {
        text: Cow<'a, str>,
        #[serde(rename = "type")]
        r#type: &'static str,
    },
    ImageUrl {
        image_url: CanonicalImageUrl<'a>,
        #[serde(rename = "type")]
        r#type: &'static str,
    },
    InputAudio {
        input_audio: CanonicalInputAudio<'a>,
        #[serde(rename = "type")]
        r#type: &'static str,
    },
    Document {
        document: CanonicalDocumentPart<'a>,
        #[serde(rename = "type")]
        r#type: &'static str,
    },
}

impl<'a> CanonicalContentPart<'a> {
    fn from_ref(part: &'a ContentPart, policy: CachePrunePolicy) -> Self {
        match part {
            ContentPart::Text { text } => Self::Text {
                text: normalize_text_for_key_with_policy(text, policy),
                r#type: "text",
            },
            ContentPart::ImageUrl {
                image_url: ImageUrl { url, detail },
            } => Self::ImageUrl {
                image_url: CanonicalImageUrl {
                    detail: detail.as_deref(),
                    url: url.as_str(),
                },
                r#type: "image_url",
            },
            ContentPart::InputAudio {
                input_audio: InputAudio { data, format },
            } => Self::InputAudio {
                input_audio: CanonicalInputAudio {
                    data: data.as_str(),
                    format: format.as_str(),
                },
                r#type: "input_audio",
            },
            ContentPart::Document {
                document: DocumentPart { source, filename },
            } => Self::Document {
                document: CanonicalDocumentPart {
                    filename: filename.as_deref(),
                    source: CanonicalDocumentSource::from_ref(source),
                },
                r#type: "document",
            },
        }
    }
}

#[derive(Serialize)]
struct CanonicalImageUrl<'a> {
    #[serde(skip_serializing_if = "Option::is_none")]
    detail: Option<&'a str>,
    url: &'a str,
}

#[derive(Serialize)]
struct CanonicalInputAudio<'a> {
    data: &'a str,
    format: &'a str,
}

#[derive(Serialize)]
struct CanonicalDocumentPart<'a> {
    #[serde(skip_serializing_if = "Option::is_none")]
    filename: Option<&'a str>,
    source: CanonicalDocumentSource<'a>,
}

#[derive(Serialize)]
#[serde(untagged)]
enum CanonicalDocumentSource<'a> {
    Url {
        #[serde(rename = "type")]
        r#type: &'static str,
        url: &'a str,
    },
    Base64 {
        data: &'a str,
        media_type: &'a str,
        #[serde(rename = "type")]
        r#type: &'static str,
    },
}

impl<'a> CanonicalDocumentSource<'a> {
    fn from_ref(source: &'a DocumentSource) -> Self {
        match source {
            DocumentSource::Url { url } => Self::Url {
                r#type: "url",
                url: url.as_str(),
            },
            DocumentSource::Base64 { media_type, data } => Self::Base64 {
                data: data.as_str(),
                media_type: media_type.as_str(),
                r#type: "base64",
            },
        }
    }
}

struct CanonicalToolCalls<'a>(&'a [ToolCall]);

impl Serialize for CanonicalToolCalls<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_seq(self.0.iter().map(CanonicalToolCall::from_ref))
    }
}

#[derive(Serialize)]
struct CanonicalToolCall<'a> {
    function: CanonicalToolCallFunction<'a>,
    id: &'a str,
    #[serde(rename = "type")]
    r#type: &'a str,
}

impl<'a> CanonicalToolCall<'a> {
    fn from_ref(tc: &'a ToolCall) -> Self {
        let ToolCall {
            id,
            r#type,
            function: ToolCallFunction { name, arguments },
        } = tc;
        Self {
            function: CanonicalToolCallFunction {
                arguments: arguments.as_str(),
                name: name.as_str(),
            },
            id: id.as_str(),
            r#type: r#type.as_str(),
        }
    }
}

#[derive(Serialize)]
struct CanonicalToolCallFunction<'a> {
    arguments: &'a str,
    name: &'a str,
}

struct CanonicalTools<'a>(&'a [Tool]);

impl Serialize for CanonicalTools<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_seq(self.0.iter().map(CanonicalTool::from_ref))
    }
}

#[derive(Serialize)]
struct CanonicalTool<'a> {
    function: CanonicalToolFunction<'a>,
    #[serde(rename = "type")]
    r#type: &'a str,
}

impl<'a> CanonicalTool<'a> {
    fn from_ref(tool: &'a Tool) -> Self {
        let Tool {
            r#type,
            function:
                ToolFunction {
                    name,
                    description,
                    parameters,
                },
        } = tool;
        Self {
            function: CanonicalToolFunction {
                description: description.as_deref(),
                name: name.as_str(),
                parameters,
            },
            r#type: r#type.as_str(),
        }
    }
}

#[derive(Serialize)]
struct CanonicalToolFunction<'a> {
    #[serde(skip_serializing_if = "Option::is_none")]
    description: Option<&'a str>,
    name: &'a str,
    parameters: &'a serde_json::Value,
}

#[derive(Serialize)]
#[serde(untagged)]
enum CanonicalToolChoice<'a> {
    Auto(&'a str),
    Specific {
        function: CanonicalToolChoiceFunction<'a>,
        #[serde(rename = "type")]
        r#type: &'a str,
    },
}

impl<'a> CanonicalToolChoice<'a> {
    fn from_ref(choice: &'a ToolChoice) -> Self {
        match choice {
            ToolChoice::Auto(s) => Self::Auto(s.as_str()),
            ToolChoice::Specific {
                r#type,
                function: ToolChoiceFunction { name },
            } => Self::Specific {
                function: CanonicalToolChoiceFunction {
                    name: name.as_str(),
                },
                r#type: r#type.as_str(),
            },
        }
    }
}

#[derive(Serialize)]
struct CanonicalToolChoiceFunction<'a> {
    name: &'a str,
}

#[derive(Serialize)]
struct CanonicalResponseFormat<'a> {
    #[serde(skip_serializing_if = "Option::is_none")]
    json_schema: Option<&'a serde_json::Value>,
    #[serde(rename = "type")]
    r#type: &'a str,
}

impl<'a> CanonicalResponseFormat<'a> {
    fn from_ref(rf: &'a ResponseFormat) -> Self {
        let ResponseFormat {
            r#type,
            json_schema,
        } = rf;
        Self {
            json_schema: json_schema.as_ref(),
            r#type: r#type.as_str(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tt_shared::messages::{ChatCompletionRequest, Message, MessageContent};

    fn base_request() -> ChatCompletionRequest {
        ChatCompletionRequest {
            model: "gpt-4o".into(),
            messages: vec![Message::User {
                content: MessageContent::Text("hello".into()),
                name: None,
            }],
            temperature: Some(0.7),
            top_p: None,
            max_tokens: Some(256),
            stream: false,
            tools: vec![],
            tool_choice: None,
            response_format: None,
            stop: vec![],
            presence_penalty: None,
            frequency_penalty: None,
            n: None,
            seed: None,
            user: None,
            tt_extras: Default::default(),
            ..Default::default()
        }
    }

    #[test]
    fn stream_field_ignored() {
        let mut a = base_request();
        let mut b = base_request();
        a.stream = false;
        b.stream = true;
        assert_eq!(cache_key(&a), cache_key(&b));
    }

    #[test]
    fn user_field_ignored() {
        let mut a = base_request();
        let mut b = base_request();
        a.user = None;
        b.user = Some("alice".into());
        assert_eq!(cache_key(&a), cache_key(&b));
    }

    #[test]
    fn max_completion_tokens_affects_key() {
        // The reasoning-model spend cap changes the output ceiling, so it must
        // not collide with a request that omits it.
        let a = base_request();
        let mut b = base_request();
        b.max_completion_tokens = Some(128);
        assert_ne!(cache_key(&a), cache_key(&b));
    }

    #[test]
    fn reasoning_effort_affects_key() {
        let mut a = base_request();
        let mut b = base_request();
        a.reasoning_effort = Some("low".into());
        b.reasoning_effort = Some("high".into());
        assert_ne!(cache_key(&a), cache_key(&b));
    }

    #[test]
    fn parallel_tool_calls_affects_key() {
        let mut a = base_request();
        let mut b = base_request();
        a.parallel_tool_calls = Some(true);
        b.parallel_tool_calls = Some(false);
        assert_ne!(cache_key(&a), cache_key(&b));
    }

    #[test]
    fn passthrough_extra_affects_key() {
        // Genuinely-unknown fields may steer the model, so a request that sets
        // one must not collide with one that does not.
        let a = base_request();
        let mut b = base_request();
        b.extra
            .insert("service_tier".into(), serde_json::json!("flex"));
        assert_ne!(cache_key(&a), cache_key(&b));
    }

    #[test]
    fn stream_options_ignored() {
        // stream_options only controls SSE framing, not the model output.
        let mut a = base_request();
        let mut b = base_request();
        a.stream_options = None;
        b.stream_options = Some(serde_json::json!({ "include_usage": true }));
        assert_eq!(cache_key(&a), cache_key(&b));
    }

    #[test]
    fn different_message_produces_different_key() {
        let a = base_request();
        let mut b = base_request();
        b.messages = vec![Message::User {
            content: MessageContent::Text("goodbye".into()),
            name: None,
        }];
        assert_ne!(cache_key(&a), cache_key(&b));
    }

    // ── Model-alias canonicalization (COST-5) ───────────────────────────────

    #[test]
    fn identity_canonicalizer_matches_default_key() {
        // The default key derivation IS `cache_key_with(.., IdentityCanonicalizer)`
        // — so the public default is unchanged (no key churn).
        let req = base_request();
        assert_eq!(
            cache_key(&req),
            cache_key_with(&req, &IdentityCanonicalizer)
        );
    }

    #[test]
    fn alias_map_collapses_asserted_identical_snapshot() {
        let mut dated = base_request();
        dated.model = "gpt-4o-2024-08-06".into();
        let mut bare = base_request();
        bare.model = "gpt-4o".into();

        // Default (no canonicalization): a dated snapshot fragments the cache.
        assert_ne!(
            cache_key(&dated),
            cache_key(&bare),
            "without canonicalization a dated snapshot must NOT collide with its alias"
        );

        // With an asserted-identical alias map, the snapshot shares the alias's key.
        let mut aliases = std::collections::HashMap::new();
        aliases.insert("gpt-4o-2024-08-06".to_string(), "gpt-4o".to_string());
        let canon = AliasMapCanonicalizer::new(aliases);
        assert_eq!(
            cache_key_with(&dated, &canon),
            cache_key_with(&bare, &canon),
            "a canonicalized snapshot must share its alias's cache entry"
        );
        // The canonicalized snapshot key equals the bare model's DEFAULT key.
        assert_eq!(cache_key_with(&dated, &canon), cache_key(&bare));
    }

    #[test]
    fn alias_map_leaves_unmapped_model_unchanged() {
        let req = base_request(); // model = "gpt-4o", not in the map
        let mut aliases = std::collections::HashMap::new();
        aliases.insert("some-other-snapshot".to_string(), "some-other".to_string());
        let canon = AliasMapCanonicalizer::new(aliases);
        assert_eq!(
            cache_key_with(&req, &canon),
            cache_key(&req),
            "an unmapped model must hash identically to the default key"
        );
    }

    // ── Streaming SHA-256 vs legacy serde_json::Value equivalence ─────────────

    /// Exact legacy normalization retained in tests to prove zero L1 key drift.
    fn legacy_normalize_text_for_key_with_policy(s: &str, policy: CachePrunePolicy) -> String {
        let nfc: String = s.nfc().collect();
        let trimmed = nfc.trim_end_matches([' ', '\t', '\n', '\r']);
        match policy {
            CachePrunePolicy::None => trimmed.to_owned(),
            CachePrunePolicy::Auto | CachePrunePolicy::Whitespace => {
                let standardized = trimmed.replace("\r\n", "\n").replace('\r', "\n");
                let mut out = String::with_capacity(standardized.len());
                let mut newline_count = 0;
                for c in standardized.chars() {
                    if c == '\n' {
                        newline_count += 1;
                        if newline_count <= 2 {
                            out.push(c);
                        }
                    } else {
                        newline_count = 0;
                        out.push(c);
                    }
                }
                out
            }
            CachePrunePolicy::Tools => {
                if let Ok(v) = serde_json::from_str::<serde_json::Value>(trimmed) {
                    serde_json::to_string(&v).unwrap_or_else(|_| trimmed.to_owned())
                } else {
                    trimmed.to_owned()
                }
            }
            _ => trimmed.to_owned(),
        }
    }

    fn legacy_normalize_message_content_with_policy(
        content: &MessageContent,
        policy: CachePrunePolicy,
    ) -> MessageContent {
        match content {
            MessageContent::Text(s) => {
                MessageContent::Text(legacy_normalize_text_for_key_with_policy(s, policy))
            }
            MessageContent::Parts(parts) => MessageContent::Parts(
                parts
                    .iter()
                    .map(|p| match p {
                        ContentPart::Text { text } => ContentPart::Text {
                            text: legacy_normalize_text_for_key_with_policy(text, policy),
                        },
                        other => other.clone(),
                    })
                    .collect(),
            ),
        }
    }

    /// Exact legacy `build_canonical_with_policy` retained in tests to verify
    /// 100% byte-for-byte JSON & SHA-256 continuity.
    fn legacy_build_canonical_with_policy(
        req: &ChatCompletionRequest,
        model: &str,
        policy: CachePrunePolicy,
    ) -> serde_json::Value {
        use serde_json::{json, Value};

        let normalized_messages: Vec<Message> = req
            .messages
            .iter()
            .map(|msg| match msg {
                Message::User { content, name } => Message::User {
                    name: name.clone(),
                    content: legacy_normalize_message_content_with_policy(content, policy),
                },
                Message::System { content } => Message::System {
                    content: legacy_normalize_message_content_with_policy(content, policy),
                },
                Message::Assistant {
                    content,
                    tool_calls,
                    name,
                } => Message::Assistant {
                    name: name.clone(),
                    tool_calls: tool_calls.clone(),
                    content: content
                        .as_ref()
                        .map(|c| legacy_normalize_message_content_with_policy(c, policy)),
                },
                Message::Tool {
                    content,
                    tool_call_id,
                } => Message::Tool {
                    tool_call_id: tool_call_id.clone(),
                    content: legacy_normalize_message_content_with_policy(content, policy),
                },
            })
            .collect();
        let messages: Value =
            serde_json::to_value(&normalized_messages).expect("messages always serializable");
        let tools: Value = if req.tools.is_empty() {
            Value::Null
        } else {
            serde_json::to_value(&req.tools).expect("tools always serializable")
        };
        let tool_choice: Value =
            serde_json::to_value(&req.tool_choice).expect("tool_choice always serializable");
        let response_format: Value = serde_json::to_value(&req.response_format)
            .expect("response_format always serializable");
        let mut stop = req.stop.clone();
        stop.sort_unstable();
        let stop: Value = serde_json::to_value(&stop).expect("stop always serializable");
        let extra: Value = if req.extra.is_empty() {
            Value::Null
        } else {
            serde_json::to_value(&req.extra).expect("extra always serializable")
        };

        json!({
            "extra": extra,
            "frequency_penalty": req.frequency_penalty.map(round6),
            "max_completion_tokens": req.max_completion_tokens,
            "max_tokens": req.max_tokens,
            "messages": messages,
            "model": model,
            "parallel_tool_calls": req.parallel_tool_calls,
            "presence_penalty": req.presence_penalty.map(round6),
            "reasoning_effort": req.reasoning_effort,
            "response_format": response_format,
            "stop": stop,
            "temperature": req.temperature.map(round6),
            "tool_choice": tool_choice,
            "tools": tools,
            "top_p": req.top_p.map(round6),
        })
    }

    fn assert_matches_legacy(
        label: &str,
        req: &ChatCompletionRequest,
        canonicalizer: &dyn ModelCanonicalizer,
        policy: CachePrunePolicy,
    ) {
        let model = canonicalizer.canonicalize(&req.model);
        let legacy_val = legacy_build_canonical_with_policy(req, &model, policy);
        let legacy_bytes = serde_json::to_vec(&legacy_val).unwrap();
        let legacy_hash = hex::encode(Sha256::digest(&legacy_bytes));

        let streaming_bytes =
            serde_json::to_vec(&CanonicalRequest::new(req, &model, policy)).unwrap();
        assert_eq!(
            String::from_utf8_lossy(&streaming_bytes),
            String::from_utf8_lossy(&legacy_bytes),
            "canonical JSON bytes diverged for case={label} policy={policy:?}"
        );

        let new_hash = cache_key_with_policy(req, canonicalizer, policy);
        assert_eq!(
            new_hash, legacy_hash,
            "SHA-256 cache key diverged for case={label} policy={policy:?}"
        );
    }

    #[test]
    fn ascii_fast_path_borrows_without_allocation_for_policy_none() {
        for input in [
            "",
            "hello world",
            "hello world   \t\r\n",
            "line1\nline2\n\nline3",
            "   leading spaces preserved",
        ] {
            let out = normalize_text_for_key_with_policy(input, CachePrunePolicy::None);
            assert!(
                matches!(out, Cow::Borrowed(_)),
                "pure ASCII input {input:?} under Policy::None must borrow without allocating"
            );
            assert_eq!(
                out.as_ref(),
                legacy_normalize_text_for_key_with_policy(input, CachePrunePolicy::None)
            );
        }

        // Non-ASCII NFD normalizes to NFC (owned) and still matches legacy.
        let nfd = "cafe\u{0301}  \n";
        let out = normalize_text_for_key_with_policy(nfd, CachePrunePolicy::None);
        assert_eq!(out.as_ref(), "caf\u{00E9}");
    }

    #[test]
    fn streaming_sha256_matches_legacy_canonical_value_across_all_edge_cases() {
        let all_policies = [
            CachePrunePolicy::None,
            CachePrunePolicy::Auto,
            CachePrunePolicy::Tools,
            CachePrunePolicy::Whitespace,
            CachePrunePolicy::Superseded,
        ];

        // 1. Minimal default / empty request (null tools, null extra, empty stop).
        let empty_req = ChatCompletionRequest::default();

        // 2. Standard ASCII hot-path request with trailing whitespace and floats.
        let mut ascii_req = base_request();
        ascii_req.messages = vec![
            Message::System {
                content: MessageContent::Text("You are helpful.\r\n\r\n\r\n".into()),
            },
            Message::User {
                content: MessageContent::Text("Hello world   \t\n".into()),
                name: Some("alice".into()),
            },
        ];
        ascii_req.temperature = Some(0.1234566);
        ascii_req.top_p = Some(0.9999994);
        ascii_req.presence_penalty = Some(-0.0);
        ascii_req.frequency_penalty = Some(1.5);
        ascii_req.max_completion_tokens = Some(1024);
        ascii_req.parallel_tool_calls = Some(true);
        ascii_req.reasoning_effort = Some("medium".into());

        // 3. Unicode NFC & NFD, Hangul, CJK, emoji, multimodal ContentParts,
        //    all Message variants, tool calls, tools (with/without description),
        //    specific tool_choice, response_format with json_schema, unsorted
        //    stop array, and nested extra maps.
        let mut rich_extra = HashMap::new();
        rich_extra.insert("zeta".into(), serde_json::json!({"b": 2, "a": 1}));
        rich_extra.insert("alpha".into(), serde_json::json!([true, null, 3.25, "x"]));
        rich_extra.insert("middle".into(), serde_json::json!("flex"));

        let rich_req = ChatCompletionRequest {
            model: "gpt-4o-2024-08-06".into(),
            messages: vec![
                Message::System {
                    content: MessageContent::Text(
                        "System: cafe\u{0301} \u{1100}\u{1161}\n\n\n\nend  \t".into(),
                    ),
                },
                Message::User {
                    content: MessageContent::Parts(vec![
                        ContentPart::Text {
                            text: "Look at caf\u{00E9} 🚀\r\n\r\n\r\nmore   ".into(),
                        },
                        ContentPart::ImageUrl {
                            image_url: ImageUrl {
                                url: "https://example.com/a.png".into(),
                                detail: Some("high".into()),
                            },
                        },
                        ContentPart::ImageUrl {
                            image_url: ImageUrl {
                                url: "https://example.com/b.png".into(),
                                detail: None,
                            },
                        },
                        ContentPart::InputAudio {
                            input_audio: InputAudio {
                                data: "UklGRg==".into(),
                                format: "wav".into(),
                            },
                        },
                        ContentPart::Document {
                            document: DocumentPart {
                                source: DocumentSource::Url {
                                    url: "https://example.com/doc.pdf".into(),
                                },
                                filename: Some("doc.pdf".into()),
                            },
                        },
                        ContentPart::Document {
                            document: DocumentPart {
                                source: DocumentSource::Base64 {
                                    media_type: "application/pdf".into(),
                                    data: "JVBERi0=".into(),
                                },
                                filename: None,
                            },
                        },
                    ]),
                    name: Some("bob".into()),
                },
                Message::Assistant {
                    content: None,
                    tool_calls: vec![ToolCall {
                        id: "call_1".into(),
                        r#type: "function".into(),
                        function: ToolCallFunction {
                            name: "get_weather".into(),
                            arguments: r#"{"city":"NYC"}"#.into(),
                        },
                    }],
                    name: None,
                },
                Message::Tool {
                    content: MessageContent::Text("{\n  \"z\": 1,\n  \"a\": [2, 3]\n}  \n".into()),
                    tool_call_id: "call_1".into(),
                },
                Message::Assistant {
                    content: Some(MessageContent::Text("It is sunny.  ".into())),
                    tool_calls: vec![],
                    name: Some("assistant-1".into()),
                },
            ],
            temperature: Some(0.0),
            top_p: Some(1.0),
            max_tokens: Some(512),
            max_completion_tokens: Some(2048),
            stream: true,
            stream_options: Some(serde_json::json!({"include_usage": true})),
            tools: vec![
                Tool {
                    r#type: "function".into(),
                    function: ToolFunction {
                        name: "get_weather".into(),
                        description: Some("Fetch current weather".into()),
                        parameters: serde_json::json!({
                            "type": "object",
                            "properties": {
                                "unit": { "type": "string" },
                                "city": { "type": "string" }
                            },
                            "required": ["city"]
                        }),
                    },
                },
                Tool {
                    r#type: "function".into(),
                    function: ToolFunction {
                        name: "ping".into(),
                        description: None,
                        parameters: serde_json::json!({"type": "object"}),
                    },
                },
            ],
            tool_choice: Some(ToolChoice::function("get_weather")),
            response_format: Some(ResponseFormat {
                r#type: "json_schema".into(),
                json_schema: Some(serde_json::json!({
                    "name": "weather",
                    "strict": true,
                    "schema": {"type": "object", "additionalProperties": false}
                })),
            }),
            stop: vec!["zzz".into(), "aaa".into(), "mmm".into(), "aaa".into()],
            presence_penalty: Some(0.25),
            frequency_penalty: Some(-0.75),
            n: Some(2),
            seed: Some(42),
            user: Some("ignored-user".into()),
            parallel_tool_calls: Some(false),
            reasoning_effort: Some("high".into()),
            prompt_cache_key: Some("ignored-key".into()),
            prompt_cache_retention: Some("24h".into()),
            tt_extras: HashMap::from([("cache".into(), serde_json::json!({"mode": "normal"}))]),
            extra: rich_extra,
        };

        // 4. Single-element stop, Auto tool_choice, ResponseFormat without json_schema,
        //    non-JSON text under Tools policy.
        let mut single_stop_req = base_request();
        single_stop_req.stop = vec!["END".into()];
        single_stop_req.tool_choice = Some(ToolChoice::auto());
        single_stop_req.response_format = Some(ResponseFormat {
            r#type: "json_object".into(),
            json_schema: None,
        });
        single_stop_req.messages.push(Message::Tool {
            content: MessageContent::Text("not valid json { ".into()),
            tool_call_id: "call_2".into(),
        });

        let alias_canon = AliasMapCanonicalizer::new(HashMap::from([(
            "gpt-4o-2024-08-06".to_string(),
            "gpt-4o".to_string(),
        )]));

        let cases: [(&str, &ChatCompletionRequest); 4] = [
            ("empty", &empty_req),
            ("ascii", &ascii_req),
            ("rich", &rich_req),
            ("single_stop", &single_stop_req),
        ];

        for (label, req) in cases {
            for policy in all_policies {
                assert_matches_legacy(label, req, &IdentityCanonicalizer, policy);
                assert_matches_legacy(label, req, &alias_canon, policy);
            }
        }
    }
}
