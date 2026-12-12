//! Explicit MCP commands; server tools are not added to the model tool list.
use std::io::{self, Read};
use std::path::Path;
use std::time::Duration;

use anyhow::{Context, Result, ensure};
use clap::Subcommand;
use serde_json::{Value, json};

use crate::config::{Home, Settings, list, str_at};
use crate::{rpc, session};

#[derive(Subcommand)]
pub(crate) enum Action {
    List,
    Add {
        server: String,
        #[arg(long, conflicts_with = "argv")]
        url: Option<String>,
        #[arg(long = "env")]
        env: Vec<String>,
        #[arg(long = "header")]
        headers: Vec<String>,
        #[arg(last = true)]
        argv: Vec<String>,
    },
    Remove {
        server: String,
    },
    Tools {
        server: String,
        name: Option<String>,
        #[arg(long)]
        json: bool,
        #[arg(long, default_value_t = 120, value_parser = clap::value_parser!(u64).range(1..=600))]
        timeout: u64,
    },
    Call {
        server: String,
        name: String,
        #[arg(default_value = "{}")]
        arguments: String,
        #[arg(long, default_value_t = 120, value_parser = clap::value_parser!(u64).range(1..=600))]
        timeout: u64,
    },
}

fn bag(items: Vec<String>) -> Result<Value> {
    let mut result = serde_json::Map::new();
    for item in items {
        let (key, value) = item.split_once('=').context("Expected NAME=VALUE")?;
        ensure!(
            !key.is_empty() && !key.contains('\0') && !value.contains('\0'),
            "Invalid NAME=VALUE"
        );
        result.insert(key.into(), json!(value));
    }
    Ok(json!(result))
}

fn read_server(home: &Home, name: &str) -> Result<Value> {
    let settings = Settings::load(home)?;
    let spec = &settings.raw["mcp_servers"][name];
    ensure!(spec.is_object(), "No MCP server is called {name:?}");
    Ok(spec.clone())
}

pub(crate) fn run(home: &Home, cwd: &Path, action: Action) -> Result<u8> {
    match action {
        Action::List => {
            let settings = Settings::load(home)?;
            if let Some(entries) = settings.raw["mcp_servers"]
                .as_object()
                .filter(|m| !m.is_empty())
            {
                for (id, spec) in entries {
                    println!(
                        "{id}  {}",
                        if spec["url"].is_string() {
                            "HTTP"
                        } else {
                            "stdio"
                        }
                    );
                }
            } else {
                println!("No MCP servers. Add one with `mcp add NAME -- COMMAND [ARGS...]`.");
            }
        }
        Action::Add {
            server,
            url,
            env,
            headers,
            argv,
        } => {
            let valid = server.len() <= 128
                && server
                    .as_bytes()
                    .first()
                    .is_some_and(u8::is_ascii_alphanumeric)
                && server
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"_.-".contains(&b));
            ensure!(valid, "Invalid MCP server name");
            let spec = if let Some(url) = url {
                checked_url(&url)?;
                ensure!(env.is_empty(), "--env is only for stdio servers");
                json!({"url":url,"headers":bag(headers)?})
            } else {
                ensure!(headers.is_empty(), "--header is only for HTTP servers");
                let (exe, args) = argv
                    .split_first()
                    .context("Provide --url or -- COMMAND [ARGS...]")?;
                json!({"command":exe,"args":args,"env":bag(env)?})
            };
            session::update_settings(home, |cfg| {
                cfg.entry("mcp_servers")
                    .or_insert_with(|| json!({}))
                    .as_object_mut()
                    .context("mcp_servers must be an object")?
                    .insert(server.clone(), spec);
                Ok(())
            })?;
            println!("Added {server}.");
        }
        Action::Remove { server } => {
            session::update_settings(home, |cfg| {
                ensure!(
                    cfg.get_mut("mcp_servers")
                        .and_then(Value::as_object_mut)
                        .and_then(|servers| servers.remove(&server))
                        .is_some(),
                    "No MCP server is called {server:?}"
                );
                Ok(())
            })?;
            println!("Removed {server}.");
        }
        Action::Tools {
            server,
            name,
            json,
            timeout,
        } => {
            let spec = read_server(home, &server)?;
            let tools = crate::backend::runtime()?.block_on(async {
                let mut client = Client::open(&spec, cwd, Duration::from_secs(timeout)).await?;
                client.tools().await
            })?;
            if json {
                println!("{}", serde_json::to_string_pretty(&tools)?);
            } else if let Some(name) = name {
                let tool = tools
                    .iter()
                    .find(|t| t["name"] == name)
                    .context("No matching MCP tool")?;
                println!(
                    "{}\n{}\n\nInput schema:\n{}",
                    clean(&name),
                    clean(tool["description"].as_str().unwrap_or("")),
                    serde_json::to_string_pretty(&tool["inputSchema"])?
                );
            } else {
                for t in tools {
                    if let Some(name) = str_at(&t, "name") {
                        let first = t["description"]
                            .as_str()
                            .and_then(|v| v.lines().next())
                            .unwrap_or("");
                        println!("{}  {}", clean(name), clean(first));
                    }
                }
            }
        }
        Action::Call {
            server,
            name,
            mut arguments,
            timeout,
        } => {
            if arguments == "-" {
                arguments.clear();
                io::stdin()
                    .take((rpc::MAX_MESSAGE + 1) as u64)
                    .read_to_string(&mut arguments)?;
            }
            ensure!(
                arguments.len() <= rpc::MAX_MESSAGE,
                "Arguments exceed 16 MiB"
            );
            let arguments: Value =
                serde_json::from_str(&arguments).context("Arguments must be JSON")?;
            ensure!(arguments.is_object(), "Arguments must be a JSON object");
            let spec = read_server(home, &server)?;
            let result = crate::backend::runtime()?.block_on(async {
                let mut client = Client::open(&spec, cwd, Duration::from_secs(timeout)).await?;
                client
                    .request("tools/call", json!({"name":name,"arguments":arguments}))
                    .await
            })?;
            let mut found = false;
            for part in list(&result["content"]) {
                if part["type"] == "text"
                    && let Some(text) = part["text"].as_str()
                {
                    println!("{}", clean(text));
                    found = true;
                }
            }
            if !found {
                println!("{}", serde_json::to_string_pretty(&result)?);
            }
            return Ok(u8::from(result["isError"] == true));
        }
    }
    Ok(0)
}

fn clean(text: &str) -> String {
    text.chars()
        .filter(|c| !c.is_control() || matches!(c, '\n' | '\t'))
        .collect()
}

enum Client {
    Stdio(rpc::Peer),
    Http(Http),
}

impl Client {
    async fn open(spec: &Value, cwd: &Path, timeout: Duration) -> Result<Self> {
        let mut client = if let Some(url) = str_at(spec, "url") {
            Self::Http(Http::open(url, &spec["headers"], timeout)?)
        } else {
            let exe = str_at(spec, "command").context("Missing MCP server command")?;
            let args = list(&spec["args"])
                .iter()
                .map(|v| v.as_str().map(str::to_owned))
                .collect::<Option<Vec<_>>>()
                .context("MCP arguments must be strings")?;
            let mut cmd = rpc::command(exe, &args, cwd);
            if let Some(env) = spec["env"].as_object() {
                for (k, v) in env {
                    cmd.env(k, expand(v.as_str().context("Invalid MCP environment")?));
                }
            }
            Self::Stdio(rpc::Peer::open(cmd, rpc::Frame::Line, timeout)?)
        };
        let result = client
            .request(
                "initialize",
                json!({"protocolVersion":"2025-03-26","capabilities":{},
            "clientInfo":{"name":"freehand","version":crate::VERSION}}),
            )
            .await?;
        let version = str_at(&result, "protocolVersion").context("Missing MCP protocol version")?;
        ensure!(
            matches!(
                version,
                "2024-11-05" | "2025-03-26" | "2025-06-18" | "2025-11-25"
            ),
            "Unsupported MCP protocol version"
        );
        match &mut client {
            Self::Stdio(peer) => peer.notify("notifications/initialized", json!({})).await?,
            Self::Http(http) => {
                http.version = Some(version.to_owned());
                http.send("notifications/initialized", json!({}), false)
                    .await?;
            }
        }
        Ok(client)
    }

    async fn request(&mut self, method: &str, params: Value) -> Result<Value> {
        match self {
            Self::Stdio(peer) => peer.call(method, params).await,
            Self::Http(http) => http.send(method, params, true).await,
        }
    }

    async fn tools(&mut self) -> Result<Vec<Value>> {
        let mut tools = Vec::new();
        let mut cursor = None::<String>;
        let mut seen = std::collections::HashSet::new();
        for _ in 0..128 {
            let page = self
                .request(
                    "tools/list",
                    cursor
                        .as_ref()
                        .map_or_else(|| json!({}), |s| json!({"cursor":s})),
                )
                .await?;
            tools.extend_from_slice(page["tools"].as_array().context("Missing MCP tools")?);
            ensure!(tools.len() <= 10_000, "Too many MCP tools");
            cursor = str_at(&page, "nextCursor").map(str::to_owned);
            let Some(next) = &cursor else {
                return Ok(tools);
            };
            ensure!(
                seen.insert(next.clone()),
                "MCP server repeated a pagination cursor"
            );
        }
        anyhow::bail!("Too many MCP pages")
    }
}

fn expand(value: &str) -> String {
    let mut result = String::new();
    let mut remainder = value;
    while let Some((head, tail)) = remainder.split_once("${") {
        result.push_str(head);
        let Some((name, rest)) = tail.split_once('}') else {
            result.push_str("${");
            result.push_str(tail);
            return result;
        };
        result.push_str(&std::env::var(name).unwrap_or_default());
        remainder = rest;
    }
    result.push_str(remainder);
    result
}

fn checked_url(raw: &str) -> Result<reqwest::Url> {
    let url = reqwest::Url::parse(raw).map_err(|_| anyhow::anyhow!("Invalid MCP URL"))?;
    let loopback = url.host_str().is_some_and(|host| {
        host == "localhost"
            || host
                .trim_matches(['[', ']'])
                .parse::<std::net::IpAddr>()
                .is_ok_and(|ip| ip.is_loopback())
    });
    ensure!(
        (url.scheme() == "https" || (url.scheme() == "http" && loopback))
            && url.host().is_some()
            && url.username().is_empty()
            && url.password().is_none()
            && url.fragment().is_none(),
        "MCP needs an HTTPS URL or loopback HTTP without embedded credentials"
    );
    Ok(url)
}

struct Http {
    client: reqwest::Client,
    url: reqwest::Url,
    headers: reqwest::header::HeaderMap,
    session: Option<reqwest::header::HeaderValue>,
    version: Option<String>,
    id: u64,
}

impl Http {
    fn open(url: &str, headers: &Value, timeout: Duration) -> Result<Self> {
        let url = checked_url(url)?;
        let client = reqwest::Client::builder()
            .timeout(timeout)
            .redirect(reqwest::redirect::Policy::none())
            .build()?;
        let mut headers_map = reqwest::header::HeaderMap::new();
        if let Some(headers) = headers.as_object() {
            for (name, value) in headers {
                let name = reqwest::header::HeaderName::from_bytes(name.as_bytes())
                    .context("Invalid MCP header name")?;
                ensure!(
                    !matches!(
                        name.as_str(),
                        "host"
                            | "connection"
                            | "content-length"
                            | "transfer-encoding"
                            | "mcp-session-id"
                            | "mcp-protocol-version"
                            | "content-type"
                            | "accept"
                    ),
                    "Reserved MCP header name"
                );
                let value = expand(
                    value
                        .as_str()
                        .context("MCP header values must be strings")?,
                );
                headers_map.insert(
                    name,
                    reqwest::header::HeaderValue::from_str(&value)
                        .context("Invalid MCP header value")?,
                );
            }
        }
        Ok(Self {
            client,
            url,
            headers: headers_map,
            session: None,
            version: None,
            id: 0,
        })
    }

    async fn send(&mut self, method: &str, params: Value, wants_reply: bool) -> Result<Value> {
        self.id += 1;
        let mut body = json!({"jsonrpc":"2.0","method":method,"params":params});
        if wants_reply {
            body["id"] = json!(self.id);
        }
        let mut request = self
            .client
            .post(self.url.clone())
            .headers(self.headers.clone())
            .header("Accept", "application/json, text/event-stream")
            .json(&body);
        if let Some(id) = &self.session {
            request = request.header("Mcp-Session-Id", id);
        }
        if let Some(version) = &self.version {
            request = request.header("MCP-Protocol-Version", version);
        }
        let mut response = request
            .send()
            .await
            .map_err(|_| anyhow::anyhow!("Could not reach MCP server"))?;
        ensure!(
            response.status().is_success(),
            "MCP server returned HTTP {}",
            response.status().as_u16()
        );
        if method == "initialize" {
            self.session = response.headers().get("Mcp-Session-Id").cloned();
        }
        if !wants_reply {
            return Ok(Value::Null);
        }
        let stream = response
            .headers()
            .get("Content-Type")
            .and_then(|s| s.to_str().ok())
            .is_some_and(|s| s.starts_with("text/event-stream"));
        let mut raw = Vec::new();
        let mut decoded = Vec::new();
        let mut total = 0usize;
        while let Some(chunk) = response.chunk().await? {
            total = total.saturating_add(chunk.len());
            ensure!(total <= rpc::MAX_MESSAGE, "MCP response exceeds 16 MiB");
            raw.extend_from_slice(&chunk);
            if stream {
                let mut start = 0;
                while let Some(end) = raw[start..]
                    .iter()
                    .position(|&b| b == b'\n')
                    .map(|i| start + i)
                {
                    let line = raw[start..end]
                        .strip_suffix(b"\r")
                        .unwrap_or(&raw[start..end]);
                    start = end + 1;
                    if let Some(line) = line.strip_prefix(b"data:") {
                        if !decoded.is_empty() {
                            decoded.push(b'\n');
                        }
                        decoded.extend_from_slice(line.strip_prefix(b" ").unwrap_or(line));
                    } else if line.is_empty() && !decoded.is_empty() {
                        let msg: Value = serde_json::from_slice(&decoded)?;
                        if msg["id"] == self.id {
                            return rpc::result(msg);
                        }
                        decoded.clear();
                    }
                }
                raw.drain(..start);
            }
        }
        ensure!(!stream, "MCP event stream ended before the reply");
        let msg: Value = serde_json::from_slice(&raw)?;
        ensure!(msg["id"] == self.id, "MCP response ID mismatch");
        rpc::result(msg)
    }
}
