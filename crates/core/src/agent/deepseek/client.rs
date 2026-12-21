//! OpenAI 互換の Chat Completions リクエストと受信処理。

use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Read};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use reqwest::{Url, blocking::Client, header};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::super::{DETAIL_MAX_BYTES, DeltaStream, bound};
use crate::session::TokenUsage;

#[derive(Clone, Deserialize, Serialize)]
#[serde(tag = "role", rename_all = "snake_case")]
pub(super) enum ChatMessage {
    System {
        content: String,
    },
    User {
        content: String,
    },
    Assistant {
        content: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reasoning_content: Option<String>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        tool_calls: Vec<ToolCall>,
    },
    Tool {
        tool_call_id: String,
        content: String,
    },
}

#[derive(Clone, Default, Deserialize, Serialize)]
pub(super) struct ToolCall {
    pub id: String,
    #[serde(rename = "type")]
    pub kind: String,
    pub function: Function,
}

#[derive(Clone, Default, Deserialize, Serialize)]
pub(super) struct Function {
    pub name: String,
    pub arguments: String,
}

#[derive(Default)]
pub(super) struct Completion {
    pub content: String,
    pub reasoning: String,
    pub calls: Vec<ToolCall>,
    pub usage: Option<TokenUsage>,
}

pub(super) fn build_chat_request(model: &str, messages: &[ChatMessage], tools: &[Value]) -> Value {
    let mut body = json!({
        "model": model,
        "messages": messages,
        "stream": true,
        "stream_options": { "include_usage": true }
    });
    if !tools.is_empty() {
        body["tools"] = json!(tools);
    }
    body
}

pub(super) fn http_client() -> Result<Client, String> {
    let builder = Client::builder()
        .connect_timeout(Duration::from_secs(15))
        .timeout(Duration::from_secs(120))
        .redirect(reqwest::redirect::Policy::none())
        .user_agent(concat!("hisyocode/", env!("CARGO_PKG_VERSION")));
    #[cfg(test)]
    let builder = builder.no_proxy();
    builder
        .build()
        .map_err(|_| "DeepSeek の接続を準備できませんでした".into())
}

#[derive(Debug)]
pub(super) enum ChatError {
    Connection(String),
    RateLimit(String),
    Quota(String),
    Response(String),
}

impl ChatError {
    pub fn reason(&self) -> Option<&'static str> {
        match self {
            Self::Connection(_) => Some("接続エラー"),
            Self::RateLimit(_) => Some("レート制限"),
            Self::Quota(_) => Some("クォータ切れ"),
            Self::Response(_) => None,
        }
    }

    pub fn into_message(self) -> String {
        match self {
            Self::Connection(message) | Self::RateLimit(message) | Self::Quota(message)
            | Self::Response(message) => message,
        }
    }
}

impl From<String> for ChatError {
    fn from(message: String) -> Self {
        Self::Response(message)
    }
}

fn response_error(status: u16, body: &Value, message: String) -> ChatError {
    let codes = ["/error/code", "/error/type", "/code", "/type"];
    let detail = error_detail(body).unwrap_or_default().to_ascii_lowercase();
    if status == 402 || codes.iter().any(|code| matches!(
        body.pointer(code).and_then(Value::as_str),
        Some("insufficient_quota" | "quota_exceeded" | "billing_hard_limit_reached" | "insufficient_balance")
    )) || ["insufficient balance", "insufficient quota", "quota exceeded", "out of credits"]
        .iter().any(|needle| detail.contains(needle))
    {
        ChatError::Quota(message)
    } else if status == 429 || codes.iter().any(|code| matches!(
        body.pointer(code).and_then(Value::as_str), Some("rate_limit_exceeded" | "rate_limit_error")
    )) {
        ChatError::RateLimit(message)
    } else if matches!(status, 502..=504) {
        ChatError::Connection(message)
    } else {
        ChatError::Response(message)
    }
}

pub(super) fn stream_chat_completion(
    client: &Client,
    url: Url,
    key: &str,
    body: Value,
    interrupted: &AtomicBool,
    delta: impl FnMut(DeltaStream, &str),
) -> Result<Completion, ChatError> {
    let start = Instant::now();
    let mut authorization = header::HeaderValue::from_str(&format!("Bearer {key}"))
        .map_err(|_| "DeepSeek の API キーの形式が正しくありません".to_string())?;
    authorization.set_sensitive(true);
    let response = client
        .post(url)
        .header(header::AUTHORIZATION, authorization)
        .header(header::CONTENT_TYPE, "application/json")
        .header(header::ACCEPT, "text/event-stream, application/json")
        .body(body.to_string())
        .send()
        .map_err(|error| {
            crate::dlog::kv(
                "deepseek-http",
                &[
                    (
                        "result",
                        if error.is_timeout() {
                            "timeout"
                        } else {
                            "connection"
                        },
                    ),
                    ("elapsed_ms", &start.elapsed().as_millis().to_string()),
                ],
            );
            if error.is_builder() {
                ChatError::Response("DeepSeek のリクエストを作成できませんでした".into())
            } else if error.is_timeout() {
                ChatError::Connection("DeepSeek の応答が時間内に届きませんでした".into())
            } else {
                ChatError::Connection("DeepSeek に接続できませんでした".into())
            }
        })?;
    let status = response.status();
    crate::dlog::kv(
        "deepseek-http",
        &[
            ("status", status.as_str()),
            ("elapsed_ms", &start.elapsed().as_millis().to_string()),
        ],
    );
    if !status.is_success() {
        let mut bytes = Vec::new();
        let _ = response.take(32 * 1024).read_to_end(&mut bytes);
        let body: Value = serde_json::from_slice(&bytes).unwrap_or_default();
        let detail = error_detail(&body).map(|text| redact_error(text, key));
        let message = format!(
            "DeepSeek のリクエストが失敗しました（HTTP {}）",
            status.as_u16()
        );
        let message = detail.map_or_else(|| message.clone(), |detail| format!("{message} {detail}"));
        return Err(response_error(status.as_u16(), &body, message));
    }
    let is_json = response
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| {
            value
                .split(';')
                .next()
                .is_some_and(|mime| mime.trim().eq_ignore_ascii_case("application/json"))
        });
    if is_json {
        let mut bytes = Vec::new();
        response
            .take(16 * 1024 * 1024)
            .read_to_end(&mut bytes)
            .map_err(|_| ChatError::Connection("DeepSeek の応答を読み取れませんでした".into()))?;
        let body = decode(&bytes)?;
        if body.get("error").is_some_and(|error| !error.is_null()) || error_detail(&body).is_some() {
            return Err(body_error(&body, key));
        }
        return parse_json(&body, delta, key).map_err(Into::into);
    }
    parse_sse_stream(BufReader::new(response), interrupted, delta, key)
}

fn body_error(body: &Value, key: &str) -> ChatError {
    let message = error_detail(body).map_or_else(
        || "DeepSeek の応答が失敗しました".into(),
        |detail| format!("DeepSeek の応答が失敗しました。{}", redact_error(detail, key)),
    );
    response_error(200, body, message)
}

fn error_detail(body: &Value) -> Option<&str> {
    body.pointer("/error/message")
        .and_then(Value::as_str)
        .or_else(|| body.get("error").and_then(Value::as_str))
        .or_else(|| body.get("message").and_then(Value::as_str))
}

fn redact_error(message: &str, key: &str) -> String {
    let message = if key.is_empty() {
        message.to_owned()
    } else {
        message.replace(key, "***")
    };
    bound(
        &message.replace(['\r', '\n'], " "),
        DETAIL_MAX_BYTES.min(400),
    )
}

fn decode(bytes: &[u8]) -> Result<Value, String> {
    serde_json::from_slice(bytes).map_err(|_| "DeepSeek の応答の形式が正しくありません".into())
}

fn usage(value: &Value) -> Option<TokenUsage> {
    let value = value.get("usage")?.as_object()?;
    let count = |key| value.get(key).and_then(Value::as_u64).unwrap_or(0);
    let detail = |key, field| {
        value
            .get(key)
            .and_then(|value| value.get(field))
            .and_then(Value::as_u64)
    };
    Some(TokenUsage {
        input: count("prompt_tokens"),
        output: count("completion_tokens"),
        cached_input: detail("prompt_tokens_details", "cached_tokens")
            .unwrap_or_else(|| count("prompt_cache_hit_tokens")),
        reasoning: detail("completion_tokens_details", "reasoning_tokens").unwrap_or(0),
        ..TokenUsage::default()
    })
}

fn append_text(
    completion: &mut Completion,
    message: &Value,
    delta: &mut impl FnMut(DeltaStream, &str),
) {
    for (value, stream, target) in [
        (
            message["reasoning_content"]
                .as_str()
                .or_else(|| message["reasoning"].as_str()),
            DeltaStream::Reasoning,
            &mut completion.reasoning,
        ),
        (
            message["content"].as_str(),
            DeltaStream::Message,
            &mut completion.content,
        ),
    ] {
        if let Some(text) = value.filter(|text| !text.is_empty()) {
            delta(stream, text);
            target.push_str(text);
        }
    }
}

fn parse_json(
    body: &Value,
    mut delta: impl FnMut(DeltaStream, &str),
    key: &str,
) -> Result<Completion, String> {
    let choice = &body["choices"][0];
    let message = choice
        .get("message")
        .filter(|message| message.is_object())
        .ok_or("DeepSeek の応答にメッセージがありません")?;
    let mut completion = Completion {
        usage: usage(body),
        ..Default::default()
    };
    append_text(&mut completion, message, &mut delta);
    validate_finish_reason(&choice["finish_reason"], key)?;
    if let Some(calls) = message.get("tool_calls").filter(|calls| !calls.is_null()) {
        completion.calls = serde_json::from_value(calls.clone())
            .map_err(|_| "DeepSeek のツール呼び出しの形式が正しくありません")?;
    }
    Ok(completion)
}

fn validate_finish_reason(reason: &Value, key: &str) -> Result<(), String> {
    let message = match reason.as_str() {
        Some("stop" | "tool_calls") => return Ok(()),
        Some("length") => "DeepSeek の応答が出力上限に達しました",
        Some("content_filter") => "DeepSeek の応答がコンテンツフィルターで終了しました",
        Some("insufficient_system_resource") => "DeepSeek の応答がサーバーのリソース不足で終了しました",
        Some("aborted") => "DeepSeek が応答を中断しました",
        Some(reason) => {
            return Err(format!("DeepSeek の応答が途中で終了しました（{}）", redact_error(reason, key)));
        }
        None if reason.is_null() => "DeepSeek の応答に終了理由がありません",
        None => "DeepSeek の応答の終了理由の形式が正しくありません",
    };
    Err(message.into())
}

fn parse_sse_stream(
    mut reader: impl BufRead,
    interrupted: &AtomicBool,
    mut delta: impl FnMut(DeltaStream, &str),
    key: &str,
) -> Result<Completion, ChatError> {
    let mut completion = Completion::default();
    let mut calls = BTreeMap::<u64, ToolCall>::new();
    let mut line = String::new();
    let mut finished = false;
    while !interrupted.load(Ordering::Acquire) {
        line.clear();
        if reader
            .read_line(&mut line)
            .map_err(|_| ChatError::Connection("DeepSeek の応答を読み取れませんでした".into()))?
            == 0
        {
            break;
        }
        if interrupted.load(Ordering::Acquire) {
            break;
        }
        let Some(data) = line.strip_prefix("data:").map(str::trim) else {
            continue;
        };
        if data == "[DONE]" {
            finished = true;
            break;
        }
        if data.is_empty() {
            continue;
        }
        let chunk = decode(data.as_bytes())?;
        if chunk.get("error").is_some_and(|error| !error.is_null()) || error_detail(&chunk).is_some() {
            return Err(body_error(&chunk, key));
        }
        if let Some(tokens) = usage(&chunk) {
            completion.usage = Some(tokens);
        }
        let choice = &chunk["choices"][0];
        let message = &choice["delta"];
        append_text(&mut completion, message, &mut delta);
        if !choice["finish_reason"].is_null() {
            validate_finish_reason(&choice["finish_reason"], key)?;
            finished = true;
        }
        for part in message["tool_calls"].as_array().into_iter().flatten() {
            let index = part["index"]
                .as_u64()
                .ok_or_else(|| ChatError::Response("DeepSeek のツール呼び出しに番号がありません".into()))?;
            let call = calls.entry(index).or_insert_with(|| ToolCall {
                kind: "function".into(),
                ..Default::default()
            });
            call.id.push_str(part["id"].as_str().unwrap_or_default());
            call.function
                .name
                .push_str(part["function"]["name"].as_str().unwrap_or_default());
            call.function
                .arguments
                .push_str(part["function"]["arguments"].as_str().unwrap_or_default());
        }
    }
    if interrupted.load(Ordering::Acquire) {
        return Err(ChatError::Response("DeepSeek の応答を中断しました".into()));
    }
    if !finished {
        return Err(ChatError::Connection("DeepSeek の応答が途中で終了しました".into()));
    }
    completion.calls = calls.into_values().collect();
    Ok(completion)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn streams_split_calls_text_reasoning_and_usage() {
        let sse = concat!(
            ": keepalive\r\n",
            "data: {\"choices\":[{\"delta\":{\"reasoning\":\"think \",\"content\":\"he\",\"tool_calls\":[{\"index\":1,\"id\":\"b\",\"function\":{\"name\":\"read_file\",\"arguments\":\"{}\"}},{\"index\":0,\"id\":\"call_\",\"function\":{\"name\":\"write_\",\"arguments\":\"{\"}}]}}]}\n",
            "data: {\"choices\":[{\"delta\":{\"reasoning_content\":\"more\",\"content\":\"llo\",\"tool_calls\":[{\"index\":0,\"id\":\"a\",\"function\":{\"name\":\"file\",\"arguments\":\"}正\"}}]}}]}\n",
            "data: {\"choices\":[],\"usage\":{\"prompt_tokens\":24,\"completion_tokens\":10,\"prompt_tokens_details\":{\"cached_tokens\":3},\"prompt_cache_hit_tokens\":4,\"completion_tokens_details\":{\"reasoning_tokens\":5}}}\n",
            "data: [DONE]\n",
        );
        let mut deltas = Vec::new();
        let result = parse_sse_stream(
            sse.as_bytes(),
            &AtomicBool::new(false),
            |stream, text| {
                deltas.push((stream, text.to_owned()));
            },
            "fake-key",
        )
        .unwrap();
        assert_eq!(result.content, "hello");
        assert_eq!(result.reasoning, "think more");
        assert_eq!(result.calls[0].id, "call_a");
        assert_eq!(result.calls[0].function.name, "write_file");
        assert_eq!(result.calls[0].function.arguments, "{}正");
        assert_eq!(result.calls[1].id, "b");
        assert_eq!(
            result.usage.unwrap(),
            TokenUsage {
                input: 24,
                output: 10,
                cached_input: 3,
                reasoning: 5,
                cache_write: 0
            }
        );
        assert_eq!(
            deltas,
            [
                (DeltaStream::Reasoning, "think ".into()),
                (DeltaStream::Message, "he".into()),
                (DeltaStream::Reasoning, "more".into()),
                (DeltaStream::Message, "llo".into()),
            ]
        );
    }

    #[test]
    fn checks_sse_finish_reasons() {
        for (reason, error) in finish_cases() {
            let chunk = json!({"choices": [{"delta": {}, "finish_reason": reason}]});
            let stream = format!("data: {chunk}\n\ndata: [DONE]\n\n");
            let result = parse_sse_stream(stream.as_bytes(), &AtomicBool::new(false), |_, _| {}, "");
            assert_eq!(result.err().map(ChatError::into_message).as_deref(), error, "{reason}");
        }
        let incomplete = b"data: {\"choices\":[{\"delta\":{},\"finish_reason\":null}]}\n\n";
        let result = parse_sse_stream(&incomplete[..], &AtomicBool::new(false), |_, _| {}, "");
        assert_eq!(result.err().map(ChatError::into_message).as_deref(), Some("DeepSeek の応答が途中で終了しました"));
    }

    #[test]
    fn checks_json_finish_reasons() {
        for (reason, error) in finish_cases() {
            let body = json!({"choices": [{"message": {"content": "partial"}, "finish_reason": reason}]});
            assert_eq!(parse_json(&body, |_, _| {}, "").err().as_deref(), error, "{reason}");
        }
        let body = json!({"choices": [{"message": {"content": "partial"}}]});
        assert_eq!(
            parse_json(&body, |_, _| {}, "").err().as_deref(),
            Some("DeepSeek の応答に終了理由がありません")
        );
    }

    fn finish_cases() -> [(&'static str, Option<&'static str>); 7] {
        [
            ("stop", None),
            ("tool_calls", None),
            ("length", Some("DeepSeek の応答が出力上限に達しました")),
            ("content_filter", Some("DeepSeek の応答がコンテンツフィルターで終了しました")),
            ("insufficient_system_resource", Some("DeepSeek の応答がサーバーのリソース不足で終了しました")),
            ("aborted", Some("DeepSeek が応答を中断しました")),
            ("unexpected", Some("DeepSeek の応答が途中で終了しました（unexpected）")),
        ]
    }

    #[test]
    fn request_serializes_messages_and_omits_empty_tools() {
        let body = build_chat_request(
            "model",
            &[
                ChatMessage::System {
                    content: "rules".into(),
                },
                ChatMessage::User {
                    content: "hello".into(),
                },
                ChatMessage::Assistant {
                    content: None,
                    reasoning_content: Some("think".into()),
                    tool_calls: Vec::new(),
                },
                ChatMessage::Tool {
                    tool_call_id: "id".into(),
                    content: "result".into(),
                },
            ],
            &[],
        );
        assert_eq!(
            body,
            json!({
                "model": "model",
                "stream": true,
                "stream_options": {"include_usage": true},
                "messages": [
                    {"role": "system", "content": "rules"},
                    {"role": "user", "content": "hello"},
                    {"role": "assistant", "content": null, "reasoning_content": "think"},
                    {"role": "tool", "tool_call_id": "id", "content": "result"},
                ],
            })
        );
    }
}
