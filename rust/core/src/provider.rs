use std::collections::{BTreeMap, HashSet};
use std::time::{Duration, SystemTime};

use anyhow::{Context, Result, ensure};
use futures_util::StreamExt;
use reqwest::{Client, Response, Url};
use serde_json::{Value, json};
use tokio::time::{Instant, timeout_at};
use tokio_util::sync::CancellationToken;
use zeroize::Zeroize;

use crate::config::{ANTHROPIC, CHAT, RESPONSES, base, kind, list, model_ok, str_at};

#[derive(Debug)]
pub(crate) struct Stopped;
impl std::fmt::Display for Stopped {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Interrupted by the user")
    }
}
impl std::error::Error for Stopped {}

#[derive(Debug)]
pub(crate) struct HttpError {
    pub(crate) status: u16,
    pub(crate) retry: Option<Duration>,
    pub(crate) terminal: bool,
    pub(crate) context_overflow: bool,
    pub(crate) rejects_edit: bool,
    pub(crate) rejects_stream_options: bool,
}

impl HttpError {
    fn from_body(status: u16, error: &Value, retry: Option<Duration>) -> Self {
        let detail = error
            .as_str()
            .or_else(|| str_at(error, "message"))
            .or_else(|| str_at(error, "detail"))
            .unwrap_or("")
            .to_ascii_lowercase();
        let code = error_code(error);
        let unpaired = [
            "no tool call found for function call output",
            "no tool output found for function call",
            "`tool_use` ids were found without `tool_result` blocks",
            "must be followed by tool messages responding to each",
            "number of function response parts",
            "not the same number of function calls and responses",
        ]
        .iter()
        .any(|phrase| detail.contains(phrase));
        // Rollback must not discard a model's valid edit just because a gateway
        // rejected an unrelated tool schema, model setting or image.
        static LOCATION: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
            regex::Regex::new(r"\b(?:messages|input)(?:\[\d+\]|\.\d+)(?:\.content)?(?:\s|:|$)")
                .unwrap()
        });
        let schema = matches!(status, 400 | 422)
            && LOCATION.is_match(&detail)
            && [
                "missing field",
                "invalid type",
                "unknown variant",
                "unknown field",
            ]
            .iter()
            .any(|phrase| detail.contains(phrase));
        let rejects_edit = schema
            || (unpaired
                && (status == 400
                    || (status == 200
                        && matches!(code, Some("validation_error" | "invalid_request_error")))));
        Self {
            status,
            retry,
            terminal: terminal_error(error),
            context_overflow: code == Some("context_length_exceeded"),
            rejects_edit,
            rejects_stream_options: status == 400
                && (detail.contains("stream_options") || error["param"] == "stream_options"),
        }
    }
}
impl std::fmt::Display for HttpError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if self.status == 200 && self.rejects_edit {
            return f.write_str("The provider rejected the edited transcript");
        }
        if self.context_overflow {
            return f.write_str("The provider's context window was exceeded");
        }
        write!(f, "The provider returned HTTP {}", self.status)
    }
}
impl std::error::Error for HttpError {}

#[derive(Debug)]
pub(crate) struct PlanLimit;
impl std::fmt::Display for PlanLimit {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(
            "Usage limit reached on your ChatGPT plan. See https://chatgpt.com/settings/usage",
        )
    }
}
impl std::error::Error for PlanLimit {}

fn error_code(value: &Value) -> Option<&str> {
    str_at(value, "code").or_else(|| str_at(value, "type"))
}

fn reports_plan_limit(value: &Value, plan: bool) -> bool {
    match error_code(value) {
        Some("subscription_sharing_usage_limit_exceeded") => true,
        Some("usage_limit_reached") => plan,
        _ => false,
    }
}

#[derive(Debug)]
pub(crate) struct TransportError(pub(crate) &'static str);
impl std::fmt::Display for TransportError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.0)
    }
}
impl std::error::Error for TransportError {}

// A service can report an upstream failure inside a successful HTTP response.
// Keep the request/stream retry budgets distinct; never log raw provider errors.
#[derive(Debug)]
pub(crate) struct StreamFailure {
    pub(crate) retry: Option<Duration>,
}
impl std::fmt::Display for StreamFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("The provider reported an upstream failure")
    }
}
impl std::error::Error for StreamFailure {}

fn retry_after(value: &str, now: SystemTime) -> Option<Duration> {
    let value = value.trim();
    if let Ok(seconds) = value.parse::<f64>() {
        return seconds
            .is_finite()
            .then(|| Duration::try_from_secs_f64(seconds.max(0.)).ok())
            .flatten();
    }
    httpdate::parse_http_date(value)
        .ok()
        .map(|t| t.duration_since(now).unwrap_or_default())
}

fn retry_header(response: &Response) -> Option<Duration> {
    retry_after(
        response.headers().get("retry-after")?.to_str().ok()?,
        SystemTime::now(),
    )
}

fn terminal_error(value: &Value) -> bool {
    matches!(
        error_code(value),
        Some(
            "subscription_sharing_usage_limit_exceeded"
                | "subscription_sharing_user_not_eligible"
                | "subscription_sharing_unsupported_capability"
                | "subscription_sharing_route_not_supported"
                | "subscription_sharing_invalid_user"
                | "chatpass_v2_scope_not_authorized"
                | "chatpass_v2_invalid_authorization_context"
                | "insufficient_quota"
                | "quota_exceeded"
                | "usage_limit_reached"
                | "billing_hard_limit_reached"
                | "invalid_api_key"
                | "authentication_error"
                | "permission_error"
                | "invalid_request_error"
                | "context_length_exceeded"
                | "model_not_found"
                | "content_policy_violation"
        )
    )
}

fn stream_error(value: &Value, plan: bool, retry: Option<Duration>) -> anyhow::Error {
    if reports_plan_limit(value, plan) {
        return PlanLimit.into();
    }
    let diagnostic = HttpError::from_body(200, value, retry);
    if diagnostic.context_overflow || diagnostic.rejects_edit {
        return diagnostic.into();
    }
    let retry = value["retry_after_ms"]
        .as_f64()
        .and_then(|ms| Duration::try_from_secs_f64((ms / 1000.).max(0.)).ok())
        .or(retry);
    if diagnostic.terminal
        || (retry.is_none()
            && matches!(
                error_code(value),
                Some("server_overloaded" | "policy_capacity_unavailable")
            ))
    {
        return anyhow::anyhow!("The provider rejected the request");
    }
    StreamFailure { retry }.into()
}

pub(crate) struct Gateway {
    client: Client,
    cfg: Value,
    key: Option<String>,
    chatgpt: bool,
    no_stream_options: bool,
}

#[derive(Clone)]
pub(crate) struct DiscoveredModel {
    pub(crate) id: String,
    pub(crate) context_window: Option<u64>,
}

pub(crate) const MAX_DISCOVERED_MODELS: usize = 2048;

fn model_list(data: &Value, key: Option<&str>) -> Result<Vec<DiscoveredModel>> {
    let standard = data["data"].as_array();
    let (rows, alternate) = if let Some(rows) = data["models"].as_array() {
        (rows, true)
    } else {
        (
            standard.context("The provider returned an invalid model list")?,
            false,
        )
    };
    let mut seen = HashSet::new();
    let mut found = Vec::new();
    for row in rows {
        if alternate && row["visibility"].as_str().is_some_and(|v| v != "list") {
            continue;
        }
        let id = (if alternate {
            str_at(row, "slug").or_else(|| str_at(row, "id"))
        } else {
            str_at(row, "id")
        })
        .filter(|id| {
            model_ok(id)
                && id.chars().all(crate::config::display_char)
                && !key.is_some_and(|key| id.contains(key))
        });
        if let Some(id) = id.filter(|id| seen.insert(*id)) {
            ensure!(
                found.len() < MAX_DISCOVERED_MODELS,
                "The provider listed more than 2048 models"
            );
            // The picker shows only the model ID and local profile name, not
            // upstream display metadata.
            found.push(DiscoveredModel {
                id: id.into(),
                context_window: row["context_window"].as_u64().filter(|n| *n > 0),
            });
        }
    }
    Ok(found)
}

impl Gateway {
    pub(crate) fn new(cfg: &Value, cred: crate::config::Credential) -> Result<Self> {
        let mut builder = Client::builder()
            .user_agent(concat!("freehand/", env!("CARGO_PKG_VERSION")))
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(Duration::from_secs(30));
        if crate::config::base_url(crate::config::base(cfg))?
            .host_str()
            .is_some_and(|host| {
                host == "localhost"
                    || host
                        .trim_matches(['[', ']'])
                        .parse::<std::net::IpAddr>()
                        .is_ok_and(|ip| ip.is_loopback())
            })
        {
            builder = builder.no_proxy();
        }
        let client = builder.build().context("Could not initialize HTTP")?;
        Ok(Self {
            client,
            cfg: cfg.clone(),
            key: cred.token,
            chatgpt: cred.chatgpt,
            no_stream_options: false,
        })
    }

    pub(crate) fn key(&self) -> Option<&str> {
        self.key.as_deref()
    }

    pub(crate) fn is_chatgpt(&self) -> bool {
        self.chatgpt
    }

    pub(crate) fn disable_stream_options(&mut self) {
        self.no_stream_options = true;
    }

    pub(crate) fn set_key(&mut self, token: String) {
        self.key.zeroize();
        self.key = Some(token);
    }

    pub(crate) async fn discover(
        &self,
        cancel: &CancellationToken,
    ) -> Result<Vec<(String, Option<u64>)>> {
        Ok(self
            .discover_named(cancel)
            .await?
            .into_iter()
            .map(|m| (m.id, m.context_window))
            .collect())
    }

    pub(crate) async fn discover_named(
        &self,
        cancel: &CancellationToken,
    ) -> Result<Vec<DiscoveredModel>> {
        const MAX_MODEL_BODY: usize = 4 * 1024 * 1024;
        let route = if kind(&self.cfg) == ANTHROPIC {
            "/v1/models"
        } else {
            "/models"
        };
        let mut response = self
            .send(reqwest::Method::GET, route, None, None, cancel)
            .await?;
        ensure!(
            response
                .content_length()
                .is_none_or(|n| n <= MAX_MODEL_BODY as u64),
            "The provider's model list exceeds 4 MiB"
        );
        let mut buffer = Vec::new();
        loop {
            let chunk = tokio::select! {
                biased;
                _ = cancel.cancelled() => return Err(Stopped.into()),
                chunk = tokio::time::timeout(self.idle(), response.chunk()) => match chunk {
                    Ok(Ok(chunk)) => chunk,
                    Ok(Err(_)) => return Err(TransportError("Provider connection dropped").into()),
                    Err(_) => return Err(TransportError("The provider stopped sending the model list").into()),
                },
            };
            let Some(chunk) = chunk else { break };
            ensure!(
                buffer.len() + chunk.len() <= MAX_MODEL_BODY,
                "The provider's model list exceeds 4 MiB"
            );
            buffer.extend_from_slice(&chunk);
        }
        let data = serde_json::from_slice(&buffer)
            .map_err(|_| anyhow::anyhow!("The provider returned an invalid JSON model list"))?;
        model_list(&data, self.key())
    }

    pub(crate) async fn call(
        &self,
        request: &Value,
        sid: &str,
        cancel: &CancellationToken,
        event: &mut dyn FnMut(&str, &str),
    ) -> Result<Value> {
        let mut filtered;
        let request = if self.no_stream_options && request.get("stream_options").is_some() {
            filtered = request.clone();
            filtered.as_object_mut().unwrap().remove("stream_options");
            &filtered
        } else {
            request
        };
        let route = match kind(&self.cfg) {
            CHAT => "/chat/completions",
            ANTHROPIC => "/v1/messages",
            _ => "/responses",
        };
        let response = self
            .send(
                reqwest::Method::POST,
                route,
                Some(request),
                Some(sid),
                cancel,
            )
            .await?;
        let reply = self
            .data(response, request["stream"] == true, cancel, event)
            .await?;
        // Validation belongs inside the retry boundary, not after storing a turn.
        validate_reply(kind(&self.cfg), &reply)?;
        Ok(reply)
    }

    fn idle(&self) -> Duration {
        Duration::from_millis(
            self.cfg["stream_idle_timeout_ms"]
                .as_u64()
                .unwrap_or(300_000)
                .clamp(1, 3_600_000),
        )
    }

    async fn send(
        &self,
        method: reqwest::Method,
        route: &str,
        body: Option<&Value>,
        sid: Option<&str>,
        cancel: &CancellationToken,
    ) -> Result<Response> {
        let base = base(&self.cfg);
        let route = if base.ends_with("/v1") && kind(&self.cfg) == ANTHROPIC {
            route.strip_prefix("/v1").unwrap_or(route)
        } else {
            route
        };
        let mut req = self.client.request(method, format!("{base}{route}"));
        if kind(&self.cfg) == ANTHROPIC {
            req = req.header("anthropic-version", "2023-06-01");
            if let Some(key) = &self.key {
                let mut value = reqwest::header::HeaderValue::from_str(key)
                    .context("Invalid API key header")?;
                value.set_sensitive(true);
                req = req.header("x-api-key", value);
            }
        } else if let Some(key) = &self.key {
            req = req.bearer_auth(key);
        }
        if let Some(sid) =
            sid.filter(|sid| sid.len() == 32 && sid.bytes().all(|b| b.is_ascii_hexdigit()))
        {
            let host_is_openrouter = Url::parse(base)
                .ok()
                .and_then(|u| u.host_str().map(str::to_owned))
                .is_some_and(|h| h == "openrouter.ai" || h.ends_with(".openrouter.ai"));
            let header = if kind(&self.cfg) == RESPONSES && self.cfg["prompt_cache_key"] != false {
                Some("session_id")
            } else if kind(&self.cfg) == CHAT && host_is_openrouter {
                Some("x-session-id")
            } else {
                None
            };
            if let Some(header) = header {
                req = req.header(
                    header,
                    format!(
                        "{}-{}-{}-{}-{}",
                        &sid[..8],
                        &sid[8..12],
                        &sid[12..16],
                        &sid[16..20],
                        &sid[20..]
                    ),
                );
            }
        }
        if let Some(body) = body {
            req = req.json(body);
        }
        let mut response = tokio::select! {
            biased;
            _ = cancel.cancelled() => return Err(Stopped.into()),
            response = tokio::time::timeout(self.idle(), req.send()) => match response {
                Ok(Ok(response)) => response,
                _ => return Err(TransportError("Could not reach the provider (connection or response timeout)").into()),
            }
        };
        if !response.status().is_success() {
            let status = response.status().as_u16();
            let retry = retry_header(&response);
            let error = tokio::select! {
                _ = cancel.cancelled() => return Err(Stopped.into()),
                error = tokio::time::timeout(self.idle().min(Duration::from_secs(5)), read_error(&mut response)) =>
                    error.unwrap_or_default(),
            };
            if reports_plan_limit(&error, self.chatgpt) {
                return Err(PlanLimit.into());
            }
            return Err(HttpError::from_body(status, &error, retry).into());
        }
        Ok(response)
    }

    async fn data(
        &self,
        response: Response,
        requested_stream: bool,
        cancel: &CancellationToken,
        event: &mut dyn FnMut(&str, &str),
    ) -> Result<Value> {
        const MAX_BODY: usize = 64_000_000;
        let content_type = response
            .headers()
            .get("content-type")
            .and_then(|h| h.to_str().ok())
            .unwrap_or("")
            .to_ascii_lowercase();
        let explicit_sse = content_type.contains("event-stream");
        // Some streaming routes send no Content-Type; other services ignore stream=true.
        let mut sse = explicit_sse || (requested_stream && !content_type.contains("json"));
        let retry = retry_header(&response);
        let mut body = Vec::new();
        let mut total = 0usize;
        let mut stream = response.bytes_stream();
        let mut reducer = Stream::new(kind(&self.cfg), self.chatgpt);
        reducer.retry = retry;
        let mut data = Vec::new();
        let mut name = String::new();
        let mut stall = Instant::now() + self.idle() * 4;
        while !reducer.ended {
            let deadline = (Instant::now() + self.idle()).min(stall);
            let chunk = tokio::select! {
                biased;
                _ = cancel.cancelled() => return Err(Stopped.into()),
                chunk = timeout_at(deadline, stream.next()) => match chunk {
                    Ok(Some(Ok(chunk))) => Some(chunk),
                    Ok(None) => None,
                    _ if reducer.refused => return reducer.finish(),
                    Ok(Some(Err(_))) => return Err(TransportError("Provider connection dropped").into()),
                    Err(_) => return Err(TransportError("Provider stream stopped sending reply data").into()),
                }
            };
            let eof = chunk.is_none();
            if let Some(chunk) = chunk {
                total += chunk.len();
                ensure!(total <= MAX_BODY, "Provider reply is too large");
                if sse
                    && !explicit_sse
                    && total == chunk.len()
                    && matches!(chunk.trim_ascii_start().first(), Some(b'{' | b'['))
                {
                    sse = false;
                }
                body.extend_from_slice(&chunk);
                if !sse {
                    stall = Instant::now() + self.idle() * 4;
                    continue;
                }
            } else if sse {
                // A clean EOF can terminate the last complete event without a blank line.
                body.extend_from_slice(b"\n\n");
            } else {
                break;
            }
            let mut consumed = 0;
            while let Some(end) = body[consumed..]
                .iter()
                .position(|b| *b == b'\n')
                .map(|i| consumed + i)
            {
                let line = body[consumed..end]
                    .strip_suffix(b"\r")
                    .unwrap_or(&body[consumed..end]);
                consumed = end + 1;
                if line.is_empty() {
                    if !data.is_empty() {
                        match reducer.push(&name, &data, self.key(), event) {
                            Ok(true) => stall = Instant::now() + self.idle() * 4,
                            Ok(false) => (),
                            Err(_) if reducer.refused => return reducer.finish(),
                            Err(error) => return Err(error),
                        }
                    }
                    data.clear();
                    name.clear();
                    if reducer.ended {
                        break;
                    }
                } else if let Some(line) = line.strip_prefix(b"event:") {
                    name = String::from_utf8_lossy(line.trim_ascii()).into_owned();
                } else if let Some(line) = line.strip_prefix(b"data:") {
                    if !data.is_empty() {
                        data.push(b'\n');
                    }
                    data.extend_from_slice(line.strip_prefix(b" ").unwrap_or(line));
                }
            }
            body.drain(..consumed);
            if eof {
                break;
            }
        }
        if sse {
            return reducer.finish();
        }
        let mut value: Value = serde_json::from_slice(&body)
            .map_err(|_| TransportError("Invalid JSON reply from provider"))?;
        if !value["error"].is_null() {
            return Err(stream_error(&value["error"], self.chatgpt, retry));
        }
        if value["status"] == "failed" {
            return Err(stream_error(&value, self.chatgpt, retry));
        }
        clean(&mut value, self.key());
        Ok(value)
    }
}

async fn read_error(response: &mut Response) -> Value {
    const MAX_ERROR: usize = 16_384;
    let mut body = Vec::new();
    while let Ok(Some(chunk)) = response.chunk().await {
        if chunk.len() > MAX_ERROR - body.len() {
            return Value::Null;
        }
        body.extend_from_slice(&chunk);
    }
    let value: Value = serde_json::from_slice(&body)
        .unwrap_or_else(|_| Value::String(String::from_utf8_lossy(&body).into_owned()));
    value.get("error").cloned().unwrap_or(value)
}

pub(crate) fn redact(text: &str, secret: Option<&str>) -> String {
    secret
        .filter(|s| !s.is_empty())
        .map_or_else(|| text.into(), |s| text.replace(s, "[redacted]"))
}

pub(crate) fn clean(value: &mut Value, key: Option<&str>) {
    let Some(key) = key.filter(|s| !s.is_empty()) else {
        return;
    };
    match value {
        Value::String(s) if s.contains(key) => {
            *s = redact(s, Some(key));
        }
        Value::Array(values) => values.iter_mut().for_each(|v| clean(v, Some(key))),
        Value::Object(map) => {
            if map.keys().any(|k| k.contains(key)) {
                *map = std::mem::take(map)
                    .into_iter()
                    .map(|(k, v)| (redact(&k, Some(key)), v))
                    .collect();
            }
            map.values_mut().for_each(|v| clean(v, Some(key)));
        }
        _ => (),
    }
}

pub(crate) fn text(value: &Value) -> String {
    value.as_str().map(str::to_owned).unwrap_or_else(|| {
        list(value)
            .iter()
            .filter(|p| {
                matches!(
                    p["type"].as_str(),
                    Some("text" | "input_text" | "output_text")
                )
            })
            .filter_map(|p| p["text"].as_str())
            .collect()
    })
}

pub(crate) fn user(protocol: &str, message: &str, images: &[Image]) -> Value {
    match protocol {
        CHAT if images.is_empty() => json!({"role":"user","content":message}),
        _ => {
            let is_responses = protocol == RESPONSES;
            let mut parts = vec![
                json!({"type":if is_responses { "input_text" } else { "text" }, "text":message}),
            ];
            parts.extend(images.iter().map(|image| image.part(protocol)));
            let mut item = json!({"role":"user","content":parts});
            if is_responses {
                item["type"] = json!("message");
            }
            item
        }
    }
}

#[derive(Clone)]
pub(crate) struct Image {
    pub(crate) mime: &'static str,
    pub(crate) base64: String,
}
impl Image {
    fn part(&self, protocol: &str) -> Value {
        match protocol {
            ANTHROPIC => {
                json!({"type":"image","source":{"type":"base64","media_type":self.mime,"data":self.base64}})
            }
            CHAT => {
                json!({"type":"image_url","image_url":{"url":format!("data:{};base64,{}",self.mime,self.base64)}})
            }
            _ => {
                json!({"type":"input_image","image_url":format!("data:{};base64,{}",self.mime,self.base64)})
            }
        }
    }
}

pub(crate) fn note(protocol: &str, message: &str) -> Value {
    let mut item = user(protocol, message, &[]);
    if protocol == RESPONSES {
        item["role"] = json!("developer");
    }
    item
}

pub(crate) fn tool_result(protocol: &str, id: &str, output: &str) -> Value {
    match protocol {
        CHAT => json!({"role":"tool","tool_call_id":id,"content":output}),
        ANTHROPIC => {
            json!({"role":"user","content":[{"type":"tool_result","tool_use_id":id,"content":output}]})
        }
        _ => json!({"type":"function_call_output","call_id":id,"output":output}),
    }
}

pub(crate) struct Call {
    pub(crate) id: String,
    pub(crate) name: String,
    pub(crate) args: Option<Value>,
}

fn calls(protocol: &str, item: &Value) -> Vec<Call> {
    let build = |c: &Value, id, name: &Value, args: Option<Value>| -> Option<Call> {
        Some(Call {
            id: str_at(c, id)?.into(),
            name: name.as_str().unwrap_or_default().into(),
            args,
        })
    };
    match protocol {
        CHAT => list(&item["tool_calls"])
            .iter()
            .filter_map(|c| {
                build(
                    c,
                    "id",
                    &c["function"]["name"],
                    c["function"]["arguments"]
                        .as_str()
                        .and_then(|a| serde_json::from_str(a).ok()),
                )
            })
            .collect(),
        ANTHROPIC => list(&item["content"])
            .iter()
            .filter(|b| b["type"] == "tool_use")
            .filter_map(|c| build(c, "id", &c["name"], Some(c["input"].clone())))
            .collect(),
        _ if item["type"] == "function_call" => build(
            item,
            "call_id",
            &item["name"],
            item["arguments"]
                .as_str()
                .and_then(|a| serde_json::from_str(a).ok()),
        )
        .into_iter()
        .collect(),
        _ => vec![],
    }
}

fn results<'a>(protocol: &str, item: &'a Value) -> Vec<&'a str> {
    match protocol {
        CHAT if item["role"] == "tool" => str_at(item, "tool_call_id").into_iter().collect(),
        ANTHROPIC => list(&item["content"])
            .iter()
            .filter(|b| b["type"] == "tool_result")
            .filter_map(|b| str_at(b, "tool_use_id"))
            .collect(),
        RESPONSES if item["type"] == "function_call_output" => {
            str_at(item, "call_id").into_iter().collect()
        }
        _ => vec![],
    }
}

pub(crate) fn repair(protocol: &str, items: &mut Vec<Value>, why: &str) {
    let answered: HashSet<_> = items
        .iter()
        .flat_map(|i| results(protocol, i))
        .map(str::to_owned)
        .collect();
    let original = std::mem::take(items);
    let mut pending = Vec::new();
    for item in original {
        if calls(protocol, &item).is_empty() && results(protocol, &item).is_empty() {
            items.append(&mut pending);
        }
        pending.extend(
            calls(protocol, &item)
                .into_iter()
                .filter(|c| !answered.contains(&c.id))
                .map(|c| tool_result(protocol, &c.id, why)),
        );
        items.push(item);
    }
    items.append(&mut pending);
}

pub(crate) fn has_calls(protocol: &str, item: &Value) -> bool {
    !calls(protocol, item).is_empty()
}
pub(crate) fn has_call(protocol: &str, item: &Value, id: &str) -> bool {
    calls(protocol, item).iter().any(|call| call.id == id)
}
pub(crate) fn is_result(protocol: &str, item: &Value) -> bool {
    !results(protocol, item).is_empty()
}

pub(crate) struct Reply {
    pub(crate) items: Vec<Value>,
    pub(crate) calls: Vec<Call>,
    pub(crate) text: String,
    pub(crate) incomplete: bool,
    pub(crate) refused: bool,
    pub(crate) usage: Value,
}

fn refusal_item(item: &Value) -> bool {
    item["type"] == "refusal"
        || list(&item["content"])
            .iter()
            .any(|part| part["type"] == "refusal")
}

fn has_refusal(protocol: &str, reply: &Value) -> bool {
    if !reply["refusal"].is_null() && reply["refusal"] != false && reply["refusal"] != "" {
        return true;
    }
    match protocol {
        CHAT => {
            let choice = &reply["choices"][0];
            matches!(
                choice["finish_reason"].as_str(),
                Some("content_filter" | "refusal")
            ) || str_at(&choice["message"], "refusal").is_some()
                || choice["message"]["refusal"].is_object()
        }
        ANTHROPIC => reply["stop_reason"] == "refusal",
        _ => {
            reply["incomplete_details"]["reason"] == "content_filter"
                || list(&reply["output"]).iter().any(refusal_item)
        }
    }
}

fn validate_reply(protocol: &str, reply: &Value) -> Result<()> {
    // Refusals are final even when they have no ordinary completion payload.
    if has_refusal(protocol, reply) {
        return Ok(());
    }
    let complete = match protocol {
        CHAT => {
            let choice = &reply["choices"][0];
            choice["message"].is_object() && str_at(choice, "finish_reason").is_some()
        }
        ANTHROPIC => reply["content"].is_array() && str_at(reply, "stop_reason").is_some(),
        _ => {
            matches!(reply["status"].as_str(), Some("completed" | "incomplete"))
                && reply.get("output").is_none_or(Value::is_array)
                && list(&reply["output"]).iter().all(|item| {
                    !matches!(item["type"].as_str(), Some("message" | "function_call"))
                        || matches!(
                            item["status"].as_str(),
                            None | Some("completed" | "incomplete")
                        )
                })
        }
    };
    if !complete {
        return Err(TransportError("The provider returned an unfinished reply").into());
    }
    Ok(())
}

pub(crate) fn digest(protocol: &str, reply: &Value) -> Result<Reply> {
    validate_reply(protocol, reply)?;
    let usage = reply["usage"].clone();
    if has_refusal(protocol, reply) {
        return Ok(Reply {
            items: vec![],
            calls: vec![],
            text: String::new(),
            refused: true,
            incomplete: false,
            usage,
        });
    }
    let (mut items, incomplete) = match protocol {
        CHAT => {
            let choice = &reply["choices"][0];
            let mut msg = choice["message"].clone();
            msg["role"] = json!("assistant");
            (vec![msg], choice["finish_reason"] == "length")
        }
        ANTHROPIC => {
            let content = &reply["content"];
            let items = if list(content).is_empty() {
                vec![]
            } else {
                vec![json!({"role":"assistant","content":content})]
            };
            (
                items,
                matches!(
                    reply["stop_reason"].as_str(),
                    Some("max_tokens" | "model_context_window_exceeded" | "pause_turn")
                ),
            )
        }
        _ => {
            let output = list(&reply["output"]);
            let items = output
                .iter()
                .filter(|i| i["type"] != "reasoning" || str_at(i, "encrypted_content").is_some())
                .cloned()
                .collect();
            (
                items,
                reply["status"] == "incomplete"
                    || output.iter().any(|item| item["status"] == "incomplete"),
            )
        }
    };
    let mut calls: Vec<_> = items.iter().flat_map(|i| calls(protocol, i)).collect();
    let text = items
        .iter()
        .filter(|i| i["role"] == "assistant")
        .map(|i| text(&i["content"]))
        .collect();
    if incomplete {
        // A syntactically valid tool call can still be truncated. Keep the native
        // pairs well-formed for continuation but never dispatch these calls.
        for call in calls.drain(..) {
            items.push(tool_result(
                protocol,
                &call.id,
                "The response was cut off before this call was complete; it was not run",
            ));
        }
    }
    Ok(Reply {
        items,
        calls,
        text,
        incomplete,
        refused: false,
        usage,
    })
}

pub(crate) fn partial(protocol: &str, text: &str) -> Value {
    match protocol {
        CHAT => json!({"role":"assistant","content":text}),
        ANTHROPIC => json!({"role":"assistant","content":[{"type":"text","text":text}]}),
        _ => {
            json!({"type":"message","role":"assistant","content":[{"type":"output_text","text":text,"annotations":[]}]})
        }
    }
}

fn on_host(host: &str, domain: &str) -> bool {
    host == domain || host.strip_suffix(domain).is_some_and(|s| s.ends_with('.'))
}

fn chat_reasoning(setting: &Value, host: &str, slug: &str, items: &[Value]) -> (bool, bool) {
    // Fields required by interleaved-thinking providers are rejected by some
    // generic endpoints. Honor an explicit override before applying defaults.
    static INTERLEAVED: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(r"^(deepseek-(reasoner|r\d|v3\.2|v[4-9]|flash)|kimi-k[2-9]|glm-(4\.[5-9]|[5-9])|minimax-m[2-9]|qwen[3-9]|qwq)").unwrap()
    });
    let fill = [
        "deepseek.com",
        "moonshot.ai",
        "moonshot.cn",
        "kimi.ai",
        "kimi.com",
        "bigmodel.cn",
        "z.ai",
    ]
    .iter()
    .any(|d| on_host(host, d))
        || slug.starts_with("glm-")
        || (INTERLEAVED.is_match(slug)
            && (slug.starts_with("kimi-") || slug.starts_with("deepseek-")));
    let send = match setting.as_str() {
        Some("never" | "false" | "off") => false,
        Some("always" | "true" | "on") => true,
        _ => setting.as_bool().unwrap_or_else(|| {
            fill || INTERLEAVED.is_match(slug)
                || [
                    "openrouter.ai",
                    "minimax.io",
                    "minimax.cn",
                    "minimaxi.com",
                    "aliyuncs.com",
                    "qwencloud.com",
                ]
                .iter()
                .any(|d| on_host(host, d))
                || items
                    .iter()
                    .any(|i| !list(&i["reasoning_details"]).is_empty())
        }),
    };
    (send, fill)
}

// Effort values are user choices. Translate wire field names, never the level.
fn chat_effort(req: &mut Value, effort: &str, host: &str, model: &str) {
    let off = matches!(effort, "none" | "off");
    let toggle = if off { "disabled" } else { "enabled" };
    let starts = |prefixes: &[&str]| prefixes.iter().any(|p| model.starts_with(p));
    if on_host(host, "openrouter.ai") {
        req["reasoning"] = json!({"effort": if off { "none" } else { effort }});
    } else if on_host(host, "mistral.ai") && model.starts_with("deepseek-v4") {
        req["reasoning_effort"] = json!(if off { "none" } else { effort });
    } else if on_host(host, "deepseek.com")
        || starts(&["deepseek-reasoner", "deepseek-v3.2", "deepseek-v4"])
    {
        req["thinking"] = json!({"type":toggle});
        if !off && starts(&["deepseek-v4", "deepseek-flash"]) {
            req["reasoning_effort"] = json!(effort);
        }
    } else if model.starts_with("kimi-k3") {
        if !off {
            req["reasoning_effort"] = json!(effort);
        }
    } else if starts(&["kimi-k2.5", "kimi-k2.6", "kimi-k2.7"]) {
        req["thinking"] =
            json!({"type": if model.starts_with("kimi-k2.7") { "enabled" } else { toggle }});
    } else if on_host(host, "z.ai")
        || on_host(host, "bigmodel.cn")
        || starts(&["glm-4.5", "glm-4.6", "glm-4.7", "glm-5"])
    {
        let always = model.strip_prefix("glm-").is_some_and(|m| {
            m.starts_with(['6', '7', '8', '9'])
                || m.strip_prefix("5.")
                    .is_some_and(|v| v.starts_with(['3', '4', '5', '6', '7', '8', '9']))
        });
        req["thinking"] = json!({"type": if always { "enabled" } else { toggle }});
        if !off && (always || model.starts_with("glm-5.2")) {
            req["reasoning_effort"] = json!(effort);
        }
    } else if model == "minimax-m4"
        && matches!(
            host,
            "api.minimax.io" | "api.minimax.cn" | "api.minimaxi.com"
        )
    {
        if matches!(effort, "low" | "medium" | "high" | "xhigh" | "max") {
            req["reasoning_effort"] = json!(effort);
        }
    } else if model.starts_with("minimax-m3.1") {
        if !off {
            req["reasoning_effort"] = json!(effort);
        }
    } else if model.starts_with("minimax-m3") {
        req["thinking"] = json!({"type": if off { "disabled" } else { "adaptive" }});
    } else if on_host(host, "aliyuncs.com") || on_host(host, "qwencloud.com") {
        req["enable_thinking"] = json!(!off);
        if !off && starts(&["qwen3.8", "qwen4"]) {
            req["reasoning_effort"] = json!(effort);
        }
    } else if starts(&["mistral-medium-26", "mistral-medium-3"])
        || on_host(host, "groq.com") && model.starts_with("qwen3")
    {
        req["reasoning_effort"] = json!(if off { "none" } else { effort });
    } else if model.starts_with("mistral-large-4")
        || (on_host(host, "groq.com") && model.starts_with("gpt-oss"))
        || host == "generativelanguage.googleapis.com"
    {
        if !off {
            req["reasoning_effort"] = json!(effort);
        }
    } else if starts(&[
        "o1",
        "o3",
        "o4",
        "gpt-5",
        "gpt-6",
        "gemini-2.5",
        "gemini-3",
        "gemini-4",
        "grok-3-mini",
        "grok-4",
        "qwen3",
        "qwen4",
    ]) {
        req["reasoning_effort"] = json!(effort);
    }
}

fn mistral_messages(items: &mut Vec<Value>) {
    // Only the wire copy is normalized; stored native IDs stay unchanged.
    let mut ids = BTreeMap::<String, String>::new();
    let mut used = HashSet::new();
    let mut normalize = |id: &mut Value| {
        let Some(raw) = id.as_str() else { return };
        let mapped = ids.entry(raw.to_owned()).or_insert_with(|| {
            let clean: String = raw
                .chars()
                .filter(char::is_ascii_alphanumeric)
                .take(9)
                .collect();
            let mut short = format!("{clean}{}", crate::hash(raw))[..9].to_string();
            while !used.insert(short.clone()) {
                short = crate::hash(format!("{short}x"))[..9].to_string();
            }
            short
        });
        *id = json!(mapped);
    };
    for mut item in std::mem::take(items) {
        if item["role"] == "tool" {
            normalize(&mut item["tool_call_id"]);
        } else if item["role"] == "assistant" {
            if let Some(calls) = item.get_mut("tool_calls").and_then(Value::as_array_mut) {
                for call in calls.iter_mut().filter(|v| v.is_object()) {
                    normalize(&mut call["id"]);
                }
            }
        } else if item["role"] == "user" && items.last().is_some_and(|m| m["role"] == "tool") {
            items.push(json!({"role":"assistant","content":"Done."}));
        }
        items.push(item);
    }
}

pub(crate) fn request(
    cfg: &Value,
    prompt: &str,
    items: &[Value],
    specs: &[Value],
    sid: &str,
    plan: bool,
) -> Value {
    let protocol = kind(cfg);
    let stream = cfg["stream"] != false;
    let max = cfg["max_output_tokens"].as_u64().filter(|n| *n > 0);
    let mut items = items.to_vec();
    let tools = |f: fn(&Value) -> Value| specs.iter().map(f).collect::<Vec<_>>();
    match protocol {
        CHAT => {
            let host = Url::parse(base(cfg))
                .ok()
                .and_then(|url| url.host_str().map(str::to_owned))
                .unwrap_or_default();
            let model = cfg["model"].as_str().unwrap_or_default();
            let lower = model.to_ascii_lowercase();
            let slug = lower
                .rsplit('/')
                .next()
                .unwrap_or(&lower)
                .split('@')
                .next()
                .unwrap_or_default();
            let (send_reasoning, fill) =
                chat_reasoning(&cfg["send_reasoning"], &host, slug, &items);
            for item in &mut items {
                if item["role"] == "assistant" {
                    if item["content"].is_null() {
                        item["content"] = json!("");
                    }
                    if let Some(obj) = item.as_object_mut() {
                        if !send_reasoning {
                            for key in ["reasoning_content", "reasoning", "reasoning_details"] {
                                obj.remove(key);
                            }
                        } else if fill && obj.contains_key("tool_calls") {
                            let prior = obj
                                .get("reasoning")
                                .and_then(Value::as_str)
                                .unwrap_or_default()
                                .to_owned();
                            obj.entry("reasoning_content").or_insert(json!(prior));
                        }
                    }
                }
                if item["role"] == "tool" && item["content"].is_array() {
                    item["content"] = json!(text(&item["content"]));
                }
                if let Some(parts) = item["content"].as_array_mut() {
                    for p in parts {
                        if matches!(p["type"].as_str(), Some("input_text" | "output_text")) {
                            p["type"] = json!("text");
                        }
                        if p["type"] == "input_image"
                            && let Some(url) = str_at(p, "image_url")
                        {
                            *p = json!({"type":"image_url","image_url":{"url":url}});
                        }
                    }
                }
            }
            items.retain(|item| {
                item["role"] != "assistant"
                    || !text(&item["content"]).is_empty()
                    || !list(&item["tool_calls"]).is_empty()
                    || str_at(item, "reasoning_content").is_some()
                    || str_at(item, "reasoning").is_some()
                    || !list(&item["reasoning_details"]).is_empty()
            });
            if on_host(&host, "mistral.ai")
                || ["mistral", "codestral", "devstral", "ministral", "pixtral"]
                    .iter()
                    .any(|p| slug.starts_with(p))
            {
                mistral_messages(&mut items);
            }
            items.insert(0, json!({"role":"system","content":prompt}));
            let mut req = json!({"model":model,"messages":items,"stream":stream});
            if !specs.is_empty() {
                req["tools"] = json!(tools(|s| json!({"type":"function","function":{
                    "name":s["name"],"description":s["description"],"parameters":s["parameters"]}})));
            }
            if stream {
                req["stream_options"] = json!({"include_usage":true});
            }
            if let Some(max) = max {
                let modern = ["o1", "o3", "o4", "gpt-5", "gpt-6"]
                    .iter()
                    .any(|prefix| slug.starts_with(prefix));
                req[if modern {
                    "max_completion_tokens"
                } else {
                    "max_tokens"
                }] = json!(max);
            }
            if let Some(effort) = str_at(cfg, "reasoning_effort") {
                chat_effort(&mut req, effort, &host, slug);
            }
            if let Some(extra) = cfg["request_extra"].as_object() {
                for (k, v) in extra {
                    req[k] = v.clone();
                }
                if specs.is_empty() {
                    req.as_object_mut().unwrap().remove("tools");
                }
            }
            req
        }
        ANTHROPIC => {
            let model = cfg["model"].as_str().unwrap_or_default();
            let name = &model[model.find("claude-").unwrap_or(0)..];
            let old = [
                "claude-haiku-4-5",
                "claude-sonnet-4-5",
                "claude-opus-4-5",
                "claude-opus-4-1",
                "claude-opus-4-0",
                "claude-sonnet-4-0",
                "claude-3",
            ]
            .iter()
            .any(|p| name.starts_with(p));
            let mut merged: Vec<Value> = vec![];
            for mut item in items {
                if let Some(parts) = item.get_mut("content").and_then(Value::as_array_mut) {
                    parts.retain(|block| match str_at(block, "type") {
                        Some("thinking") => str_at(block, "signature").is_some(),
                        Some("redacted_thinking") => str_at(block, "data").is_some(),
                        Some("text") => str_at(block, "text").is_some(),
                        _ => true,
                    });
                    if parts.is_empty() {
                        continue;
                    }
                } else if str_at(&item, "content").is_none() {
                    continue;
                }
                let result = |i: &Value| {
                    !list(&i["content"]).is_empty()
                        && list(&i["content"])
                            .iter()
                            .all(|block| block["type"] == "tool_result")
                };
                if result(&item)
                    && let Some(last) = merged.last_mut().filter(|i| result(i))
                {
                    last["content"]
                        .as_array_mut()
                        .unwrap()
                        .extend(list(&item["content"]).iter().cloned());
                } else {
                    merged.push(item);
                }
            }
            let system = [
                "claude-opus-5",
                "claude-opus-4-8",
                "claude-sonnet-5-5",
                "claude-haiku-5-5",
                "claude-fable-5",
                "claude-mythos",
            ]
            .iter()
            .any(|p| name.starts_with(p))
                || name
                    .strip_prefix("claude-")
                    .and_then(|n| n.split('-').nth(1))
                    .and_then(|v| v.parse::<u32>().ok())
                    .is_some_and(|v| v >= 6);
            for i in 0..merged.len() {
                if merged[i]["role"] == "system"
                    && (!system || merged.get(i + 1).is_some_and(|m| m["role"] != "assistant"))
                {
                    merged[i]["role"] = json!("user");
                }
            }
            let mut req = json!({"model":cfg["model"],"system":prompt,"messages":merged,
                "max_tokens":max.unwrap_or(if old {64_000} else {128_000}),"stream":stream,"cache_control":{"type":"ephemeral"}});
            if !old {
                let effort = str_at(cfg, "reasoning_effort").unwrap_or("medium");
                if matches!(effort, "none" | "off") {
                    req["thinking"] = json!({"type":"disabled"});
                } else {
                    req["thinking"] = json!({"type":"adaptive"});
                    if str_at(cfg, "reasoning_summary").is_some()
                        || cfg["reasoning_summary"] == true
                    {
                        req["thinking"]["display"] = json!("summarized");
                    }
                    req["output_config"] = json!({"effort":effort});
                }
            }
            if !specs.is_empty() {
                if cfg["parallel_tool_calls"] == false {
                    req["tool_choice"] = json!({"type":"auto","disable_parallel_tool_use":true});
                }
                req["tools"] = json!(tools(|s| json!({"name":s["name"],
                "description":s["description"],"input_schema":s["parameters"],"eager_input_streaming":true})));
            }
            req
        }
        _ => {
            items.retain(|i| i["type"] != "reasoning" || str_at(i, "encrypted_content").is_some());
            for item in &mut items {
                if matches!(
                    item["type"].as_str(),
                    Some("message" | "reasoning" | "function_call")
                ) && let Some(o) = item.as_object_mut()
                {
                    o.remove("id");
                }
            }
            let mut req = json!({"model":cfg["model"],"instructions":prompt,"input":items,
                "tools":specs,"parallel_tool_calls":cfg["parallel_tool_calls"]!=false,"store":false,
                "stream":stream || plan,"reasoning":{"effort":str_at(cfg,"reasoning_effort").unwrap_or("medium")},
                "include":["reasoning.encrypted_content"]});
            if let Some(summary) = str_at(cfg, "reasoning_summary") {
                req["reasoning"]["summary"] = json!(summary);
            }
            if let Some(max) = max.filter(|_| !plan) {
                req["max_output_tokens"] = json!(max);
            }
            if cfg["prompt_cache_key"] != false {
                req["prompt_cache_key"] = json!(sid);
            }
            if !cfg["service_tier"].is_null() {
                req["service_tier"] = cfg["service_tier"].clone();
            }
            req
        }
    }
}

struct Stream {
    protocol: String,
    chatgpt: bool,
    retry: Option<Duration>,
    ended: bool,
    refused: bool,
    response: Value,
    message: Value,
    usage: Value,
    blocks: BTreeMap<u64, Value>,
    args: BTreeMap<u64, String>,
    finish_reason: Value,
}

impl Stream {
    fn new(protocol: &str, chatgpt: bool) -> Self {
        Self {
            protocol: protocol.into(),
            chatgpt,
            retry: None,
            ended: false,
            refused: false,
            response: Value::Null,
            message: json!({"role":"assistant","content":""}),
            usage: Value::Null,
            blocks: BTreeMap::new(),
            args: BTreeMap::new(),
            finish_reason: Value::Null,
        }
    }

    fn push(
        &mut self,
        name: &str,
        raw: &[u8],
        key: Option<&str>,
        event: &mut dyn FnMut(&str, &str),
    ) -> Result<bool> {
        if raw.trim_ascii() == b"[DONE]" {
            if self.protocol == CHAT {
                self.ended = true;
                if self.finish_reason.is_null() && self.blocks.is_empty() {
                    self.finish_reason = json!("stop");
                }
            }
            return Ok(true);
        }
        let mut packet: Value = serde_json::from_slice(raw)
            .map_err(|_| TransportError("Invalid event in provider stream"))?;
        clean(&mut packet, key);
        let kind = str_at(&packet, "type").unwrap_or(name);
        if matches!(kind, "ping" | "keepalive") {
            return Ok(false);
        }
        if !packet["error"].is_null() {
            return Err(stream_error(&packet["error"], self.chatgpt, self.retry));
        }
        if !packet["response"]["error"].is_null() {
            return Err(stream_error(
                &packet["response"]["error"],
                self.chatgpt,
                self.retry,
            ));
        }
        if matches!(kind, "error" | "response.failed") {
            return Err(stream_error(&packet, self.chatgpt, self.retry));
        }
        let index = packet["index"].as_u64().unwrap_or(0);
        match self.protocol.as_str() {
            CHAT => {
                if !packet["usage"].is_null() {
                    self.usage = packet["usage"].clone();
                }
                let choice = &packet["choices"][0];
                if !choice["finish_reason"].is_null() {
                    self.finish_reason = choice["finish_reason"].clone();
                }
                let delta = &choice["delta"];
                self.refused |= str_at(delta, "refusal").is_some()
                    || delta["refusal"].is_object()
                    || matches!(
                        self.finish_reason.as_str(),
                        Some("content_filter" | "refusal")
                    );
                if self.refused {
                    return Ok(true);
                }
                if let Some(s) = str_at(delta, "content") {
                    append(&mut self.message["content"], s);
                    event("text", s);
                }
                for k in ["reasoning_content", "reasoning"] {
                    if let Some(s) = str_at(delta, k) {
                        append(&mut self.message[k], s);
                        event("reasoning", s);
                    }
                }
                if let Some(details) = delta["reasoning_details"].as_array() {
                    if self.message["reasoning_details"].is_null() {
                        self.message["reasoning_details"] = json!([]);
                    }
                    let accumulated = self.message["reasoning_details"].as_array_mut().unwrap();
                    for part in details.iter().filter(|v| v.is_object()) {
                        let found = part["index"].as_u64().and_then(|index| {
                            accumulated
                                .iter_mut()
                                .find(|p| p["index"] == index && p["type"] == part["type"])
                        });
                        if let Some(existing) = found {
                            for (field, value) in part.as_object().unwrap() {
                                if matches!(
                                    field.as_str(),
                                    "text" | "summary" | "data" | "signature"
                                ) && let Some(s) = value.as_str()
                                {
                                    append(&mut existing[field], s);
                                } else if !value.is_null() {
                                    existing[field] = value.clone();
                                }
                            }
                        } else {
                            accumulated.push(part.clone());
                        }
                    }
                }
                for call in list(&delta["tool_calls"]) {
                    let slot = self
                        .blocks
                        .entry(call["index"].as_u64().unwrap_or(0))
                        .or_insert_with(|| json!({"type":"function"}));
                    for (k, v) in call.as_object().into_iter().flatten() {
                        if !matches!(k.as_str(), "index" | "function") && !v.is_null() {
                            if let Some(existing) = slot[k].as_object_mut()
                                && let Some(more) = v.as_object()
                            {
                                existing.extend(more.clone());
                            } else {
                                slot[k] = v.clone();
                            }
                        }
                    }
                    if let Some(name) = str_at(&call["function"], "name")
                        && slot["function"]["name"] != name
                    {
                        let previous = str_at(&slot["function"], "name").unwrap_or_default();
                        if name.starts_with(previous) {
                            slot["function"]["name"] = json!(name);
                        } else {
                            append(&mut slot["function"]["name"], name);
                        }
                    }
                    if let Some(s) = str_at(&call["function"], "arguments") {
                        append(&mut slot["function"]["arguments"], s);
                    }
                }
            }
            ANTHROPIC => match kind {
                "message_start" => self.usage = packet["message"]["usage"].clone(),
                "content_block_start" => {
                    if let Some(s) = str_at(&packet["content_block"], "text") {
                        event("text", s);
                    }
                    self.blocks.insert(index, packet["content_block"].clone());
                }
                "content_block_delta" => {
                    let delta = &packet["delta"];
                    let block = self
                        .blocks
                        .get_mut(&index)
                        .context("Delta without its content block")?;
                    for (key, field) in [
                        ("text", "text"),
                        ("thinking", "reasoning"),
                        ("signature", ""),
                    ] {
                        if let Some(s) = str_at(delta, key) {
                            append(&mut block[key], s);
                            if !field.is_empty() {
                                event(field, s);
                            }
                        }
                    }
                    if let Some(s) = str_at(delta, "partial_json") {
                        self.args.entry(index).or_default().push_str(s);
                    }
                }
                "message_delta" => {
                    if !packet["delta"]["stop_reason"].is_null() {
                        self.finish_reason = packet["delta"]["stop_reason"].clone();
                        self.refused |= self.finish_reason == "refusal";
                    }
                    for (k, v) in packet["usage"].as_object().into_iter().flatten() {
                        self.usage[k] = v.clone();
                    }
                }
                "message_stop" => {
                    self.ended = true;
                }
                _ => (),
            },
            _ => match kind {
                "response.refusal.delta" | "response.refusal.done" => self.refused = true,
                "response.content_part.done" | "response.content_part.added"
                    if packet["part"]["type"] == "refusal" =>
                {
                    self.refused = true
                }
                "response.output_text.delta" if !self.refused => {
                    if let Some(s) = str_at(&packet, "delta") {
                        event("text", s);
                    }
                }
                "response.reasoning_summary_text.delta" => {
                    if let Some(s) = str_at(&packet, "delta") {
                        event("reasoning", s);
                    }
                }
                "response.output_item.done" if packet["item"].is_object() => {
                    let index = packet["output_index"]
                        .as_u64()
                        .unwrap_or(self.blocks.len() as u64);
                    self.refused |= refusal_item(&packet["item"]);
                    self.blocks.insert(index, packet["item"].take());
                }
                "response.completed" | "response.incomplete" => {
                    self.response = packet["response"].clone();
                    self.refused |= has_refusal(RESPONSES, &self.response);
                    if self.response.is_object()
                        && (self.response["status"].is_null() || kind == "response.incomplete")
                    {
                        self.response["status"] = json!(kind.trim_start_matches("response."));
                    }
                    self.ended = true;
                }
                _ => (),
            },
        }
        Ok(true)
    }

    fn finish(mut self) -> Result<Value> {
        // A dropped connection after an explicit refusal must not turn it into
        // a retry. Discard earlier streamed items, including complete calls.
        if self.refused {
            let usage = if self.protocol == RESPONSES {
                &self.response["usage"]
            } else {
                &self.usage
            };
            return Ok(json!({"refusal":true, "usage":usage}));
        }
        if self.protocol == CHAT && !self.finish_reason.is_null() {
            self.ended = true;
        }
        if !self.ended {
            return Err(TransportError("Provider stream ended before the reply completed").into());
        }
        Ok(match self.protocol.as_str() {
            CHAT => {
                if !self.blocks.is_empty() {
                    self.message["tool_calls"] =
                        json!(self.blocks.into_values().collect::<Vec<_>>());
                }
                json!({"choices":[{"message":self.message,"finish_reason":self.finish_reason}],"usage":self.usage})
            }
            ANTHROPIC => {
                for (index, args) in self.args {
                    let block = self
                        .blocks
                        .get_mut(&index)
                        .context("Missing tool content block")?;
                    block["input"] = serde_json::from_str(&args).unwrap_or(Value::Null);
                }
                let content = self.blocks.into_values().collect::<Vec<_>>();
                json!({"content": content, "stop_reason": self.finish_reason, "usage": self.usage})
            }
            _ => {
                if !self.response.is_object() {
                    return Err(TransportError("Missing terminal response payload").into());
                }
                // The ChatGPT route often provides only status and usage at the
                // end. Preserve done items in index order; don't duplicate them
                // when a gateway also sends the complete list in the last frame.
                if !self.blocks.is_empty() {
                    if let Some(output) = self.response["output"].as_array_mut() {
                        for (index, item) in output.drain(..).enumerate() {
                            self.blocks.entry(index as u64).or_insert(item);
                        }
                    }
                    self.response["output"] = Value::Array(self.blocks.into_values().collect());
                }
                self.response
            }
        })
    }
}

fn append(val: &mut Value, part: &str) {
    let mut s = match std::mem::take(val) {
        Value::String(s) => s,
        _ => String::new(),
    };
    s.push_str(part);
    *val = Value::String(s);
}

impl Drop for Gateway {
    fn drop(&mut self) {
        self.key.zeroize();
    }
}

#[cfg(test)]
mod tests;
