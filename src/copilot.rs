/// HTTP client for the GitHub Copilot Chat API.
use std::io::Cursor;

use base64::{engine::general_purpose::STANDARD as BASE64_STANDARD, Engine as _};
use futures_util::StreamExt;
use image::{codecs::jpeg::JpegEncoder, imageops::FilterType};
use reqwest::Client;
use serde_json::Value;

use crate::auth::{CopilotAuth, COPILOT_VERSION, VSCODE_VERSION};

const COPILOT_CHAT_URL: &str = "https://api.githubcopilot.com/chat/completions";
const COPILOT_MODELS_URL: &str = "https://api.githubcopilot.com/models";
const COPILOT_RESPONSES_URL: &str = "https://api.githubcopilot.com/responses";
const INLINE_IMAGE_MAX_DIMENSION: u32 = 1536;
const INLINE_IMAGE_REENCODE_THRESHOLD_BYTES: usize = 512 * 1024;
const INLINE_IMAGE_JPEG_QUALITY: u8 = 80;

/// Models known to be exposed via /responses, not /chat/completions.
/// Unknown models are also retried via /responses when the upstream error identifies them.
const RESPONSES_ONLY_MODELS: &[&str] = &[
    "gpt-5.4-mini",
    "gpt-5.3-codex",
    "gpt-5.2-codex",
    "goldeneye",
    "gpt-5.5",
    "gpt-5.6-luna",
    "gpt-5.6-sol",
    "gpt-5.6-sol-fast",
    "gpt-5.6-terra",
    "gpt-6-sol",
    "grok-4.5",
    "grok-4.6",
    "mai-code-1.1-flash",
    "mai-code-1-flash-picker",
];

const DEFAULT_MODELS: &[&str] = &[
    "gpt-4o",
    "gpt-4o-mini",
    "gpt-4",
    "gpt-3.5-turbo",
    "claude-3.5-sonnet",
    "claude-3.5-haiku",
    "o1-preview",
    "o1-mini",
    "o3-mini",
];

pub struct CopilotClient {
    auth: CopilotAuth,
    http: Client,
    chat_url: String,
    models_url: String,
    responses_url: String,
}

impl CopilotClient {
    pub fn new(auth: CopilotAuth) -> Self {
        let http = Client::builder()
            .timeout(std::time::Duration::from_secs(120))
            .connect_timeout(std::time::Duration::from_secs(10))
            .build()
            .unwrap();
        Self {
            auth,
            http,
            chat_url: COPILOT_CHAT_URL.into(),
            models_url: COPILOT_MODELS_URL.into(),
            responses_url: COPILOT_RESPONSES_URL.into(),
        }
    }

    /// Create a client with custom base URLs (for testing with mock servers).
    /// The responses URL is derived from chat_url by replacing `/chat/completions` with `/responses`.
    pub fn new_with_base_urls(auth: CopilotAuth, chat_url: &str, models_url: &str) -> Self {
        let http = Client::builder()
            .timeout(std::time::Duration::from_secs(10))
            .connect_timeout(std::time::Duration::from_secs(5))
            .build()
            .unwrap();
        let responses_url = chat_url
            .trim_end_matches("/chat/completions")
            .to_string()
            + "/responses";
        Self {
            auth,
            http,
            chat_url: chat_url.into(),
            models_url: models_url.into(),
            responses_url,
        }
    }

    async fn headers(&self) -> Result<Vec<(&'static str, String)>, String> {
        let token = self.auth.get_copilot_token().await?;
        Ok(vec![
            ("Authorization", format!("Bearer {token}")),
            ("Content-Type", "application/json".into()),
            ("Accept", "application/json".into()),
            ("User-Agent", format!("GitHubCopilotChat/{COPILOT_VERSION}")),
            ("Editor-Version", format!("vscode/{VSCODE_VERSION}")),
            ("Editor-Plugin-Version", format!("copilot-chat/{COPILOT_VERSION}")),
            ("Openai-Intent", "conversation-panel".into()),
            ("Copilot-Integration-Id", "vscode-chat".into()),
        ])
    }

    /// Non-streaming chat completion — returns raw JSON value.
    pub async fn chat_completions(&self, payload: &mut Value) -> Result<Value, String> {
        let compressed_images = compress_inline_images(payload);
        if compressed_images > 0 {
            tracing::info!(compressed_images, "compressed inline image payloads");
        }

        let model = payload["model"].as_str().unwrap_or("").to_string();
        if is_responses_only(&model) {
            return self.chat_completions_via_responses(payload).await;
        }
        payload["stream"] = Value::Bool(false);
        normalize_token_param(payload);
        let headers = self.headers().await?;

        let mut req = self.http.post(&self.chat_url);
        for (k, v) in &headers {
            req = req.header(*k, v);
        }

        let resp = req
            .json(payload)
            .send()
            .await
            .map_err(|e| format!("Copilot API error: {e}"))?;

        if !resp.status().is_success() {
            let status = resp.status();
            let body = resp.text().await.unwrap_or_default();
            if is_unsupported_chat_endpoint(status, &body) {
                tracing::warn!(%model, "Copilot rejected chat endpoint; retrying via /responses");
                return self.chat_completions_via_responses(payload).await;
            }
            return Err(format!("Copilot API error (HTTP {status}): {body}"));
        }

        resp.json().await.map_err(|e| format!("JSON parse error: {e}"))
    }

    /// Streaming chat completion — returns a stream of SSE `data: ...` strings.
    pub async fn chat_completions_stream(
        &self,
        mut payload: Value,
    ) -> Result<std::pin::Pin<Box<dyn futures_util::Stream<Item = String> + Send>>, String> {
        let compressed_images = compress_inline_images(&mut payload);
        if compressed_images > 0 {
            tracing::info!(compressed_images, "compressed inline image payloads");
        }

        let model = payload["model"].as_str().unwrap_or("").to_string();
        if is_responses_only(&model) {
            let s = self.chat_completions_stream_via_responses(payload).await?;
            return Ok(Box::pin(s));
        }
        payload["stream"] = Value::Bool(true);
        normalize_token_param(&mut payload);
        let mut headers = self.headers().await?;
        // Override Accept for SSE
        for h in &mut headers {
            if h.0 == "Accept" {
                h.1 = "text/event-stream".into();
            }
        }

        let mut req = self.http.post(&self.chat_url);
        for (k, v) in &headers {
            req = req.header(*k, v);
        }

        let resp = req
            .json(&payload)
            .send()
            .await
            .map_err(|e| format!("Copilot streaming error: {e}"))?;

        if !resp.status().is_success() {
            let status = resp.status();
            let body = resp.text().await.unwrap_or_default();
            if is_unsupported_chat_endpoint(status, &body) {
                tracing::warn!(%model, "Copilot rejected chat endpoint; retrying via /responses");
                let stream = self.chat_completions_stream_via_responses(payload).await?;
                return Ok(Box::pin(stream));
            }
            return Err(format!("Copilot API error (HTTP {status}): {body}"));
        }

        let byte_stream = resp.bytes_stream();
        Ok(Box::pin(async_stream(byte_stream)))
    }

    /// List available models, with fallback to defaults.
    pub async fn list_models(&self) -> Vec<Value> {
        let result: Result<Vec<Value>, _> = async {
            let headers = self.headers().await?;
            let mut req = self.http.get(&self.models_url);
            for (k, v) in &headers {
                req = req.header(*k, v);
            }
            let resp = req.send().await.map_err(|e| format!("{e}"))?;
            if resp.status().as_u16() != 200 {
                return Err("non-200".into());
            }
            let data: Value = resp.json().await.map_err(|e| format!("{e}"))?;
            if let Some(arr) = data.get("data").and_then(|d| d.as_array()) {
                return Ok(arr.clone());
            }
            if let Some(arr) = data.as_array() {
                return Ok(arr.clone());
            }
            Err("unexpected format".into())
        }
        .await;

        result.unwrap_or_else(|_: String| {
            DEFAULT_MODELS
                .iter()
                .map(|m| {
                    serde_json::json!({
                        "id": m,
                        "object": "model",
                        "created": 0,
                        "owned_by": "github-copilot",
                    })
                })
                .collect()
        })
    }
    /// Non-streaming route via /responses for models that don't support /chat/completions.
    async fn chat_completions_via_responses(&self, payload: &Value) -> Result<Value, String> {
        let model = payload["model"].as_str().unwrap_or("unknown").to_string();
        let req_payload = to_responses_payload(payload, false);
        let headers = self.headers().await?;

        let mut req = self.http.post(&self.responses_url);
        for (k, v) in &headers {
            req = req.header(*k, v);
        }

        let resp = req
            .json(&req_payload)
            .send()
            .await
            .map_err(|e| format!("Copilot responses API error: {e}"))?;

        if !resp.status().is_success() {
            let status = resp.status();
            let body = resp.text().await.unwrap_or_default();
            return Err(format!("Copilot API error (HTTP {status}): {body}"));
        }

        let body_text = resp.text().await.map_err(|e| format!("Read error: {e}"))?;
        tracing::debug!(body = %body_text, "raw /responses response");
        let raw: Value = serde_json::from_str(&body_text).map_err(|e| format!("JSON parse error: {e}: body={}", &body_text[..body_text.len().min(200)]))?;
        Ok(from_responses_response(raw, &model))
    }

    /// Streaming route via /responses.
    async fn chat_completions_stream_via_responses(
        &self,
        payload: Value,
    ) -> Result<impl futures_util::Stream<Item = String> + use<>, String> {
        let model = payload["model"].as_str().unwrap_or("unknown").to_string();
        let req_payload = to_responses_payload(&payload, true);
        let mut headers = self.headers().await?;
        for h in &mut headers {
            if h.0 == "Accept" {
                h.1 = "text/event-stream".into();
            }
        }

        let mut req = self.http.post(&self.responses_url);
        for (k, v) in &headers {
            req = req.header(*k, v);
        }

        let resp = req
            .json(&req_payload)
            .send()
            .await
            .map_err(|e| format!("Copilot streaming error: {e}"))?;

        if !resp.status().is_success() {
            let status = resp.status();
            let body = resp.text().await.unwrap_or_default();
            return Err(format!("Copilot API error (HTTP {status}): {body}"));
        }

        Ok(responses_sse_to_chat_stream(resp.bytes_stream(), model))
    }
}

fn is_responses_only(model: &str) -> bool {
    RESPONSES_ONLY_MODELS.contains(&model)
}

fn is_unsupported_chat_endpoint(status: reqwest::StatusCode, body: &str) -> bool {
    status == reqwest::StatusCode::BAD_REQUEST
        && serde_json::from_str::<Value>(body)
            .ok()
            .and_then(|value| value.pointer("/error/code")?.as_str().map(str::to_owned))
            .as_deref()
            == Some("unsupported_api_for_model")
}

fn compress_inline_images(value: &mut Value) -> usize {
    match value {
        Value::Object(map) => map
            .values_mut()
            .map(compress_inline_images)
            .sum(),
        Value::Array(items) => items
            .iter_mut()
            .map(compress_inline_images)
            .sum(),
        Value::String(text) if text.starts_with("data:image/") => {
            if let Some(compressed) = compress_data_url_image(text) {
                *text = compressed;
                1
            } else {
                0
            }
        }
        _ => 0,
    }
}

fn compress_data_url_image(data_url: &str) -> Option<String> {
    let (header, encoded) = data_url.split_once(";base64,")?;
    if !header.starts_with("data:image/") {
        return None;
    }

    let image_bytes = BASE64_STANDARD.decode(encoded).ok()?;
    let image = image::load_from_memory(&image_bytes).ok()?;
    let width = image.width();
    let height = image.height();

    if image_bytes.len() <= INLINE_IMAGE_REENCODE_THRESHOLD_BYTES
        && width <= INLINE_IMAGE_MAX_DIMENSION
        && height <= INLINE_IMAGE_MAX_DIMENSION
        && header == "data:image/jpeg"
    {
        return None;
    }

    let resized = image.resize(
        INLINE_IMAGE_MAX_DIMENSION,
        INLINE_IMAGE_MAX_DIMENSION,
        FilterType::Lanczos3,
    );
    let mut output = Vec::new();
    let mut encoder = JpegEncoder::new_with_quality(
        Cursor::new(&mut output),
        INLINE_IMAGE_JPEG_QUALITY,
    );
    encoder.encode_image(&resized.to_rgb8()).ok()?;

    Some(format!(
        "data:image/jpeg;base64,{}",
        BASE64_STANDARD.encode(output)
    ))
}

fn to_responses_message(message: &Value) -> Value {
    let mut message = message.clone();
    let text_type = if message["role"] == "assistant" {
        "output_text"
    } else {
        "input_text"
    };
    if let Some(content) = message.get_mut("content").and_then(Value::as_array_mut) {
        for part in content {
            if part["type"] == "text" {
                part["type"] = Value::String(text_type.into());
            } else if part["type"] == "image_url"
                && let Some(image) = part.get("image_url").and_then(Value::as_object)
                && let Some(url) = image.get("url").filter(|url| url.is_string())
            {
                let mut translated = part.clone();
                translated["type"] = Value::String("input_image".into());
                translated["image_url"] = url.clone();
                if let Some(detail) = image.get("detail") {
                    translated["detail"] = detail.clone();
                }
                *part = translated;
            }
            // Leave unsupported or malformed blocks intact for upstream validation.
        }
    }
    message
}

/// Translate a chat/completions payload into a /responses API payload.
fn to_responses_payload(payload: &Value, stream: bool) -> Value {
    let mut out = serde_json::json!({});
    if let Some(m) = payload.get("model") {
        out["model"] = m.clone();
    }
    if let Some(messages) = payload.get("messages").and_then(Value::as_array) {
        let mut input = Vec::new();
        for message in messages {
            if message["role"] == "tool" {
                input.push(serde_json::json!({
                    "type": "function_call_output",
                    "call_id": message["tool_call_id"],
                    "output": message["content"],
                }));
            } else if let Some(calls) = message.get("tool_calls").and_then(Value::as_array) {
                if !message["content"].is_null() {
                    let mut text_message = to_responses_message(message);
                    if let Some(object) = text_message.as_object_mut() {
                        object.remove("tool_calls");
                    }
                    input.push(text_message);
                }
                for call in calls {
                    input.push(serde_json::json!({
                        "type": "function_call",
                        "call_id": call["id"],
                        "name": call["function"]["name"],
                        "arguments": call["function"]["arguments"],
                    }));
                }
            } else {
                input.push(to_responses_message(message));
            }
        }
        out["input"] = Value::Array(input);
    } else if let Some(messages) = payload.get("messages") {
        out["input"] = messages.clone();
    }
    if let Some(tools) = payload.get("tools").and_then(Value::as_array) {
        out["tools"] = Value::Array(
            tools.iter().map(|tool| {
                if tool["type"] == "function"
                    && let Some(function) = tool.get("function").and_then(Value::as_object)
                {
                    let mut function = Value::Object(function.clone());
                    function["type"] = Value::String("function".into());
                    return function;
                }
                tool.clone()
            }).collect(),
        );
    } else if let Some(tools) = payload.get("tools") {
        out["tools"] = tools.clone();
    }
    if let Some(choice) = payload.get("tool_choice") {
        out["tool_choice"] = if choice["type"] == "function" {
            serde_json::json!({"type": "function", "name": choice["function"]["name"]})
        } else {
            choice.clone()
        };
    }
    if let Some(parallel) = payload.get("parallel_tool_calls") {
        out["parallel_tool_calls"] = parallel.clone();
    }
    // max_tokens / max_completion_tokens → max_output_tokens (minimum 50 per /responses API)
    if let Some(v) = payload.get("max_completion_tokens").or_else(|| payload.get("max_tokens")) {
        let n = v.as_u64().unwrap_or(50).max(50);
        out["max_output_tokens"] = Value::Number(n.into());
    }
    // Note: temperature and top_p are NOT supported by /responses models (e.g. gpt-5.4-mini)
    // Do not forward them to avoid 400 errors.
    out["stream"] = Value::Bool(stream);
    out
}

/// Translate a /responses API response into chat/completions format.
fn from_responses_response(resp: Value, model: &str) -> Value {
    let id = resp["id"].as_str().unwrap_or("resp_unknown").to_string();
    let created = resp["created_at"].as_u64().unwrap_or(0);
    let resp_model = resp["model"].as_str().unwrap_or(model).to_string();
    let content = resp["output"]
        .as_array()
        .and_then(|arr| arr.iter().find(|item| item["type"].as_str() == Some("message")))
        .and_then(|item| item["content"].as_array())
        .and_then(|arr| arr.first())
        .and_then(|part| part["text"].as_str())
        .unwrap_or("")
        .to_string();
    let input_tokens = resp["usage"]["input_tokens"].as_u64().unwrap_or(0);
    let output_tokens = resp["usage"]["output_tokens"].as_u64().unwrap_or(0);
    let mut message = serde_json::json!({"role": "assistant", "content": content});
    let mut tool_calls = Vec::new();
    if let Some(output) = resp["output"].as_array() {
        for item in output.iter().filter(|item| item["type"] == "function_call") {
            tool_calls.push(serde_json::json!({
                "id": item["call_id"],
                "type": "function",
                "function": {"name": item["name"], "arguments": item["arguments"]},
            }));
        }
    }
    let finish_reason = if tool_calls.is_empty() {
        "stop"
    } else {
        if content.is_empty() {
            message["content"] = Value::Null;
        }
        message["tool_calls"] = Value::Array(tool_calls);
        "tool_calls"
    };
    serde_json::json!({
        "id": id,
        "object": "chat.completion",
        "created": created,
        "model": resp_model,
        "choices": [{
            "index": 0,
            "message": message,
            "finish_reason": finish_reason
        }],
        "usage": {
            "prompt_tokens": input_tokens,
            "completion_tokens": output_tokens,
            "total_tokens": input_tokens + output_tokens
        }
    })
}

/// Convert a /responses SSE stream into a chat/completions SSE stream.
fn responses_sse_to_chat_stream(
    byte_stream: impl futures_util::Stream<Item = Result<bytes::Bytes, reqwest::Error>> + Unpin,
    model: String,
) -> impl futures_util::Stream<Item = String> {
    futures_util::stream::unfold(
        (byte_stream, String::new(), String::from("resp_unknown"), model),
        |(mut stream, mut buf, mut resp_id, model)| async move {
            loop {
                if let Some(pos) = buf.find('\n') {
                    let line = buf[..pos].trim().to_string();
                    buf = buf[pos + 1..].to_string();
                    if line.is_empty() || line.starts_with("event: ") {
                        continue;
                    }
                    if let Some(data) = line.strip_prefix("data: ") {
                        if data == "[DONE]" {
                            return None;
                        }
                        if let Ok(event) = serde_json::from_str::<Value>(data) {
                            match event["type"].as_str().unwrap_or("") {
                                "response.created" => {
                                    if let Some(id) = event["response"]["id"].as_str() {
                                        resp_id = id.to_string();
                                    }
                                    let chunk = make_chat_chunk(
                                        &resp_id, &model,
                                        serde_json::json!({"role": "assistant", "content": ""}),
                                        false,
                                    );
                                    return Some((
                                        format!("data: {chunk}\n\n"),
                                        (stream, buf, resp_id, model),
                                    ));
                                }
                                "response.output_text.delta" => {
                                    if let Some(delta) = event["delta"].as_str() {
                                        let chunk = make_chat_chunk(
                                            &resp_id, &model,
                                            serde_json::json!({"content": delta}),
                                            false,
                                        );
                                        return Some((
                                            format!("data: {chunk}\n\n"),
                                            (stream, buf, resp_id, model),
                                        ));
                                    }
                                }
                                "response.completed" => {
                                    let stop = make_chat_chunk(
                                        &resp_id, &model,
                                        serde_json::json!({}),
                                        true,
                                    );
                                    return Some((
                                        format!("data: {stop}\n\ndata: [DONE]\n\n"),
                                        (stream, buf, resp_id, model),
                                    ));
                                }
                                _ => {}
                            }
                        }
                    }
                    continue;
                }
                match stream.next().await {
                    Some(Ok(chunk)) => buf.push_str(&String::from_utf8_lossy(&chunk)),
                    _ => return None,
                }
            }
        },
    )
}

fn make_chat_chunk(id: &str, model: &str, delta: Value, finish: bool) -> String {
    let finish_reason = if finish { serde_json::json!("stop") } else { Value::Null };
    serde_json::to_string(&serde_json::json!({
        "id": id,
        "object": "chat.completion.chunk",
        "created": 0,
        "model": model,
        "choices": [{"index": 0, "delta": delta, "finish_reason": finish_reason}]
    }))
    .unwrap()
}

/// Rename `max_tokens` → `max_completion_tokens` in the outgoing payload.
/// Newer Copilot-backed models (gpt-5.x, goldeneye, minimax, …) reject
/// `max_tokens` with HTTP 400; all models accept `max_completion_tokens`.
fn normalize_token_param(payload: &mut Value) {
    if let Some(obj) = payload.as_object_mut() {
        if let Some(v) = obj.remove("max_tokens") {
            obj.entry("max_completion_tokens").or_insert(v);
        }
    }
}

/// Convert a reqwest byte stream into an SSE line stream.
fn async_stream(
    byte_stream: impl futures_util::Stream<Item = Result<bytes::Bytes, reqwest::Error>> + Unpin,
) -> impl futures_util::Stream<Item = String> {
    // Accumulate partial lines
    let buffer = String::new();

    futures_util::stream::unfold(
        (byte_stream, buffer),
        |(mut stream, mut buf)| async move {
            loop {
                // Try to extract a complete line from the buffer
                if let Some(pos) = buf.find('\n') {
                    let line = buf[..pos].trim().to_string();
                    buf = buf[pos + 1..].to_string();

                    if line.is_empty() {
                        continue;
                    }

                    if let Some(data) = line.strip_prefix("data: ") {
                        if data == "[DONE]" {
                            return Some(("data: [DONE]\n\n".to_string(), (stream, buf)));
                        }
                        // Validate and normalize JSON chunks for OpenAI-compatible clients.
                        if let Ok(mut event) = serde_json::from_str::<Value>(data) {
                            normalize_chat_stream_chunk(&mut event);
                            return Some((
                                format!("data: {}\n\n", event),
                                (stream, buf),
                            ));
                        }
                        continue;
                    }
                    continue;
                }

                // Need more data
                match stream.next().await {
                    Some(Ok(chunk)) => {
                        buf.push_str(&String::from_utf8_lossy(&chunk));
                    }
                    _ => return None, // Stream ended
                }
            }
        },
    )
}

fn normalize_chat_stream_chunk(event: &mut Value) {
    let Some(choices) = event.get_mut("choices").and_then(Value::as_array_mut) else {
        return;
    };

    for choice in choices {
        let Some(delta) = choice.get_mut("delta").and_then(Value::as_object_mut) else {
            continue;
        };

        let has_content = delta
            .get("content")
            .and_then(Value::as_str)
            .is_some_and(|content| !content.is_empty());
        if has_content {
            continue;
        }

        let fallback_content = delta
            .get("reasoning_text")
            .and_then(Value::as_str)
            .filter(|content| !content.is_empty())
            .map(str::to_owned);
        if let Some(content) = fallback_content {
            delta.insert("content".to_string(), Value::String(content));
        }
    }
}

#[cfg(test)]
mod responses_tests {
    use super::*;

    #[test]
    fn test_known_responses_only_models() {
        for model in [
            "gpt-5.5",
            "gpt-5.6-luna",
            "gpt-5.6-sol",
            "gpt-5.6-sol-fast",
            "gpt-5.6-terra",
            "gpt-6-sol",
            "grok-4.5",
            "grok-4.6",
            "mai-code-1.1-flash",
            "mai-code-1-flash-picker",
        ] {
            assert!(is_responses_only(model), "{model} should use /responses");
        }

        assert!(!is_responses_only("gpt-4.1"));
    }

    #[test]
    fn test_detects_unsupported_chat_endpoint_error() {
        let body = serde_json::json!({
            "error": {
                "message": "model is not accessible via the /chat/completions endpoint",
                "code": "unsupported_api_for_model"
            }
        })
        .to_string();

        assert!(is_unsupported_chat_endpoint(
            reqwest::StatusCode::BAD_REQUEST,
            &body
        ));
        assert!(!is_unsupported_chat_endpoint(
            reqwest::StatusCode::BAD_GATEWAY,
            &body
        ));
        for body in [
            "not JSON",
            r#"{"error":{"code":"invalid_request_error"}}"#,
            r#"{"error":{"message":"unsupported_api_for_model"}}"#,
            r#"{"code":"unsupported_api_for_model"}"#,
        ] {
            assert!(!is_unsupported_chat_endpoint(reqwest::StatusCode::BAD_REQUEST, body));
        }
    }

    #[test]
    fn test_to_responses_payload_preserves_function_tools() {
        let function = serde_json::json!({
            "name": "report_status",
            "description": "Report status",
            "parameters": {
                "type": "object",
                "properties": {"status": {"type": "string"}},
                "required": ["status"],
                "additionalProperties": false,
            },
            "strict": true,
        });
        let payload = serde_json::json!({
            "model": "gpt-5.6-luna",
            "messages": [{"role": "user", "content": "Report OK"}],
            "tools": [{"type": "function", "function": function}],
            "tool_choice": {"type": "function", "function": {"name": "report_status"}},
            "parallel_tool_calls": false,
        });
        let out = to_responses_payload(&payload, false);
        let mut expected = function;
        expected["type"] = Value::String("function".into());
        assert_eq!(out["tools"], serde_json::json!([expected]));
        assert_eq!(out["tool_choice"], serde_json::json!({
            "type": "function", "name": "report_status",
        }));
        assert_eq!(out["parallel_tool_calls"], false);
        assert_eq!(out["input"], payload["messages"]);
    }

    #[test]
    fn test_to_responses_payload_preserves_tool_choice_modes() {
        for choice in ["auto", "none", "required"] {
            let payload = serde_json::json!({"tool_choice": choice});
            assert_eq!(to_responses_payload(&payload, false)["tool_choice"], choice);
        }
    }

    #[test]
    fn test_to_responses_payload_preserves_function_history() {
        let payload = serde_json::json!({
            "messages": [
                {"role": "user", "content": "Report OK"},
                {
                    "role": "assistant",
                    "content": null,
                    "tool_calls": [{
                        "id": "call_1",
                        "type": "function",
                        "function": {"name": "report_status", "arguments": "{\"status\":\"OK\"}"},
                    }],
                },
                {"role": "tool", "tool_call_id": "call_1", "content": "{\"saved\":true}"},
            ],
        });
        let out = to_responses_payload(&payload, false);
        assert_eq!(out["input"], serde_json::json!([
            {"role": "user", "content": "Report OK"},
            {
                "type": "function_call", "call_id": "call_1",
                "name": "report_status", "arguments": "{\"status\":\"OK\"}",
            },
            {
                "type": "function_call_output", "call_id": "call_1",
                "output": "{\"saved\":true}",
            },
        ]));
    }

    #[test]
    fn test_vision_payload_translates_text_images_and_detail() {
        let payload = serde_json::json!({
            "model": "gpt-6-sol",
            "messages": [{
                "role": "user",
                "content": [
                    {"type": "text", "text": "Compare these images."},
                    {
                        "type": "image_url",
                        "image_url": {"url": "https://example.invalid/image.png", "detail": "high"},
                    },
                    {
                        "type": "image_url",
                        "image_url": {"url": "data:image/jpeg;base64,test"},
                    },
                ],
            }],
        });
        let original = payload.clone();
        for stream in [false, true] {
            let out = to_responses_payload(&payload, stream);
            assert_eq!(out["input"], serde_json::json!([{
                "role": "user",
                "content": [
                    {"type": "input_text", "text": "Compare these images."},
                    {
                        "type": "input_image",
                        "image_url": "https://example.invalid/image.png",
                        "detail": "high",
                    },
                    {"type": "input_image", "image_url": "data:image/jpeg;base64,test"},
                ],
            }]));
            assert_eq!(out["stream"], stream);
        }
        assert_eq!(payload, original);
    }

    #[test]
    fn test_vision_payload_preserves_text_and_tool_history() {
        let payload = serde_json::json!({
            "messages": [
                {"role": "system", "content": [{"type": "text", "text": "Analyze images."}]},
                {"role": "developer", "content": "Keep the answer short."},
                {"role": "user", "content": [{"type": "text", "text": "Report the color."}]},
                {
                    "role": "assistant",
                    "content": [{"type": "text", "text": "Reporting."}],
                    "tool_calls": [{
                        "id": "call_vision", "type": "function",
                        "function": {"name": "report_color", "arguments": "{\"color\":\"red\"}"},
                    }],
                },
                {"role": "tool", "tool_call_id": "call_vision", "content": "{\"saved\":true}"},
                {"role": "assistant", "content": null},
            ],
        });
        let out = to_responses_payload(&payload, false);
        assert_eq!(out["input"], serde_json::json!([
            {"role": "system", "content": [{"type": "input_text", "text": "Analyze images."}]},
            {"role": "developer", "content": "Keep the answer short."},
            {"role": "user", "content": [{"type": "input_text", "text": "Report the color."}]},
            {"role": "assistant", "content": [{"type": "output_text", "text": "Reporting."}]},
            {
                "type": "function_call", "call_id": "call_vision",
                "name": "report_color", "arguments": "{\"color\":\"red\"}",
            },
            {"type": "function_call_output", "call_id": "call_vision", "output": "{\"saved\":true}"},
            {"role": "assistant", "content": null},
        ]));
    }

    #[test]
    fn test_vision_payload_does_not_discard_unrecognized_content() {
        let payload = serde_json::json!({
            "messages": [{
                "role": "user",
                "content": [
                    {"type": "input_text", "text": "Already translated."},
                    {"type": "input_image", "image_url": "https://example.invalid/image.jpg"},
                    {"type": "unknown", "data": "preserve for upstream validation"},
                    {"type": "image_url", "image_url": {"detail": "low"}},
                    {"type": "image_url", "image_url": {"url": 123}},
                    null,
                ],
            }],
        });
        assert_eq!(to_responses_payload(&payload, false)["input"], payload["messages"]);
    }

    #[test]
    fn test_from_responses_response_preserves_function_calls() {
        let resp = serde_json::json!({
            "id": "resp_tools",
            "model": "gpt-5.6-luna",
            "output": [
                {"type": "reasoning", "summary": []},
                {
                    "type": "function_call", "id": "fc_1", "call_id": "call_1",
                    "name": "report_status", "arguments": "{\"status\":\"OK\"}",
                },
            ],
            "usage": {"input_tokens": 20, "output_tokens": 10},
        });
        let result = from_responses_response(resp, "gpt-5.6-luna");
        assert_eq!(result["choices"][0]["finish_reason"], "tool_calls");
        assert_eq!(result["choices"][0]["message"]["content"], Value::Null);
        assert_eq!(result["choices"][0]["message"]["tool_calls"], serde_json::json!([{
            "id": "call_1",
            "type": "function",
            "function": {"name": "report_status", "arguments": "{\"status\":\"OK\"}"},
        }]));
        assert_eq!(result["usage"]["total_tokens"], 30);
    }

    #[test]
    fn test_from_responses_response_parses_content() {
        // Simple case: single message output
        let resp = serde_json::json!({
            "id": "abc123",
            "created_at": 1234567890u64,
            "model": "gpt-5.4-mini-2026-03-17",
            "output": [{
                "content": [{"text": "PONG", "type": "output_text", "annotations": [], "logprobs": []}],
                "id": "item1",
                "phase": "final_answer",
                "role": "assistant",
                "status": "completed",
                "type": "message"
            }],
            "usage": {"input_tokens": 9, "output_tokens": 6, "total_tokens": 15}
        });
        let result = from_responses_response(resp, "gpt-5.4-mini");
        let content = result["choices"][0]["message"]["content"].as_str().unwrap_or("MISSING");
        assert_eq!(content, "PONG", "content should be PONG, got: {content}");
        assert_eq!(result["usage"]["completion_tokens"].as_u64(), Some(6));
    }

    #[test]
    fn test_from_responses_response_skips_reasoning_item() {
        // Reasoning models prepend a reasoning item before the message item.
        // The parser must skip it and find the "message" type item.
        let resp = serde_json::json!({
            "id": "abc123",
            "created_at": 1234567890u64,
            "model": "gpt-5.4-mini-2026-03-17",
            "output": [
                {
                    "id": "reasoning1",
                    "summary": [],
                    "type": "reasoning"
                },
                {
                    "content": [{"text": "Paris is great.", "type": "output_text", "annotations": [], "logprobs": []}],
                    "id": "msg1",
                    "phase": "final_answer",
                    "role": "assistant",
                    "status": "completed",
                    "type": "message"
                }
            ],
            "usage": {"input_tokens": 13, "output_tokens": 64, "total_tokens": 77}
        });
        let result = from_responses_response(resp, "gpt-5.4-mini");
        let content = result["choices"][0]["message"]["content"].as_str().unwrap_or("MISSING");
        assert_eq!(content, "Paris is great.", "should skip reasoning item");
        assert_eq!(result["usage"]["completion_tokens"].as_u64(), Some(64));
    }

    #[test]
    fn test_to_responses_payload_strips_temperature() {
        let payload = serde_json::json!({
            "model": "gpt-5.4-mini",
            "messages": [{"role": "user", "content": "hi"}],
            "temperature": 0.7,
            "top_p": 0.9,
            "max_tokens": 100
        });
        let out = to_responses_payload(&payload, false);
        assert!(out.get("temperature").is_none(), "temperature should be stripped");
        assert!(out.get("top_p").is_none(), "top_p should be stripped");
        assert_eq!(out["max_output_tokens"].as_u64(), Some(100));
        assert_eq!(out["input"], payload["messages"]);
    }

    #[test]
    fn test_compress_inline_images_resizes_large_data_url() {
        let image = image::RgbImage::from_pixel(
            2400,
            1800,
            image::Rgb([240, 240, 240]),
        );
        let mut original_bytes = Vec::new();
        JpegEncoder::new_with_quality(Cursor::new(&mut original_bytes), 95)
            .encode_image(&image)
            .unwrap();
        let original_url = format!(
            "data:image/jpeg;base64,{}",
            BASE64_STANDARD.encode(&original_bytes)
        );

        let mut payload = serde_json::json!({
            "messages": [{
                "role": "user",
                "content": [{
                    "type": "image_url",
                    "image_url": {"url": original_url}
                }]
            }]
        });

        assert_eq!(compress_inline_images(&mut payload), 1);
        let compressed_url = payload["messages"][0]["content"][0]["image_url"]["url"]
            .as_str()
            .unwrap();
        assert!(compressed_url.starts_with("data:image/jpeg;base64,"));

        let encoded = compressed_url
            .split_once(";base64,")
            .unwrap()
            .1;
        let compressed_bytes = BASE64_STANDARD.decode(encoded).unwrap();
        let compressed_image = image::load_from_memory(&compressed_bytes).unwrap();

        assert!(compressed_image.width() <= INLINE_IMAGE_MAX_DIMENSION);
        assert!(compressed_image.height() <= INLINE_IMAGE_MAX_DIMENSION);
        assert!(compressed_bytes.len() < original_bytes.len());
    }

    #[test]
    fn test_normalize_chat_stream_chunk_maps_reasoning_text_to_content() {
        let mut event = serde_json::json!({
            "choices": [{
                "delta": {
                    "content": "",
                    "reasoning_text": "Hallo"
                },
                "index": 0
            }]
        });

        normalize_chat_stream_chunk(&mut event);

        assert_eq!(
            event["choices"][0]["delta"]["content"].as_str(),
            Some("Hallo")
        );
    }

    #[test]
    fn test_normalize_chat_stream_chunk_keeps_existing_content() {
        let mut event = serde_json::json!({
            "choices": [{
                "delta": {
                    "content": "Visible",
                    "reasoning_text": "Hidden"
                },
                "index": 0
            }]
        });

        normalize_chat_stream_chunk(&mut event);

        assert_eq!(
            event["choices"][0]["delta"]["content"].as_str(),
            Some("Visible")
        );
    }
}
