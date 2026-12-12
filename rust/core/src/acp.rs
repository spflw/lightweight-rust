//! ACP v1, newline-delimited JSON-RPC on stdin/stdout.
use std::collections::HashMap;
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, SyncSender};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, ensure};
use base64::Engine;
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

use crate::config::{Home, Options, Settings, list, str_at};
use crate::engine::{self, Turn};
use crate::provider::Image;
use crate::session::{self, Session, Surface};

const INVALID_PARAMS: i64 = -32602;
const INTERNAL: i64 = -32603;
const STATE: i64 = -32000;
const STALL: Duration = Duration::from_secs(5);

struct Job {
    id: Value,
    cancel: CancellationToken,
    worker: JoinHandle<Result<&'static str>>,
}
struct Conversation {
    dir: PathBuf,
    cwd: PathBuf,
    job: Option<Job>,
}
struct Opening {
    id: Value,
    cwd: PathBuf,
    cfg: Value,
    worker: JoinHandle<Result<String>>,
}
struct Server {
    home: Home,
    options: Options,
    ready: bool,
    sessions: HashMap<String, Conversation>,
    pending: Vec<Opening>,
    wire: Wire,
    stop: CancellationToken,
}

#[derive(Clone)]
struct Wire(SyncSender<Value>);

fn ready(fd: i32, events: i16, timeout_ms: i32) -> io::Result<bool> {
    let mut poll = libc::pollfd {
        fd,
        events,
        revents: 0,
    };
    // SAFETY: poll points to a single live descriptor slot.
    let count = unsafe { libc::poll(&mut poll, 1, timeout_ms) };
    if count < 0 {
        let err = io::Error::last_os_error();
        if err.kind() != io::ErrorKind::Interrupted {
            return Err(err);
        }
    }
    Ok(count > 0) // also consume EOF or propagate a descriptor error
}

fn write_frame(fd: i32, mut bytes: &[u8], deadline: Instant) -> io::Result<()> {
    while !bytes.is_empty() {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "ACP client stopped reading",
            ));
        }
        if !ready(
            fd,
            libc::POLLOUT,
            remaining.as_millis().clamp(1, 100) as i32,
        )? {
            continue;
        }
        // SAFETY: only the writer owns this nonblocking output; the slice is valid for this call.
        let n = unsafe { libc::write(fd, bytes.as_ptr().cast(), bytes.len()) };
        if n < 0 {
            let err = io::Error::last_os_error();
            if !matches!(
                err.kind(),
                io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
            ) {
                return Err(err);
            }
        } else if n == 0 {
            return Err(io::ErrorKind::WriteZero.into());
        } else {
            bytes = &bytes[n as usize..];
        }
    }
    Ok(())
}

fn write_frames(rx: mpsc::Receiver<Value>, stop: &CancellationToken) -> Result<()> {
    let fd = libc::STDOUT_FILENO;
    // SAFETY: F_GETFL and F_SETFL operate on the process's stdout, which ACP owns.
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
    if flags < 0 || unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) } < 0 {
        return Err(io::Error::last_os_error().into());
    }
    let write = || -> Result<()> {
        let mut drain_until = None;
        for value in rx {
            let mut data = serde_json::to_vec(&value)?;
            data.push(b'\n');
            // On shutdown the remaining queue shares one deadline.
            let mut deadline = Instant::now() + STALL;
            if stop.is_cancelled() {
                deadline = *drain_until.get_or_insert(deadline);
            }
            write_frame(fd, &data, deadline)?;
        }
        Ok(())
    };
    let result = write();
    unsafe {
        libc::fcntl(fd, libc::F_SETFL, flags);
    }
    result
}

pub(crate) fn run(home: &Home, options: Options) -> Result<u8> {
    let stop = CancellationToken::new();
    let token = stop.clone();
    let (tx, rx) = mpsc::sync_channel(128);
    let writer = std::thread::Builder::new()
        .name("acp writer".into())
        .spawn(move || {
            // Dropping the receiver unblocks all senders, including a long history replay.
            if write_frames(rx, &token).is_err() {
                token.cancel();
            }
        })?;
    let mut server = Server {
        home: home.clone(),
        options,
        ready: false,
        sessions: HashMap::new(),
        pending: Vec::new(),
        wire: Wire(tx),
        stop: stop.clone(),
    };
    let result = server.read();
    stop.cancel();
    for open in server.pending.drain(..) {
        let _ = open.worker.join();
    }
    for conv in server.sessions.values_mut() {
        if let Some(job) = conv.job.take() {
            let _ = job.worker.join();
        }
    }
    drop(server);
    let _ = writer.join();
    result.map(|()| 0)
}

impl Server {
    fn read(&mut self) -> Result<()> {
        let mut input = io::stdin().lock();
        let mut frame = Vec::new();
        let mut buf = [0; 65536];
        while !self.stop.is_cancelled() {
            self.complete();
            if !ready(libc::STDIN_FILENO, libc::POLLIN, 25)? {
                continue;
            }
            let n = match input.read(&mut buf) {
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                other => other?,
            };
            if n == 0 {
                if !frame.is_empty() {
                    self.receive(&frame);
                }
                return Ok(());
            }
            for part in buf[..n].split_inclusive(|b| *b == b'\n') {
                frame.extend_from_slice(part);
                ensure!(
                    frame.len() <= crate::rpc::MAX_MESSAGE,
                    "ACP frame exceeds 16 MiB"
                );
                if part.ends_with(b"\n") {
                    self.receive(&frame);
                    frame.clear();
                    if self.stop.is_cancelled() {
                        break;
                    }
                }
            }
        }
        Ok(())
    }

    fn complete(&mut self) {
        for conv in self.sessions.values_mut() {
            if conv
                .job
                .as_ref()
                .is_some_and(|job| job.worker.is_finished())
            {
                // Release the logical session *before* making the final response visible.
                let job = conv.job.take().unwrap();
                match job.worker.join() {
                    Ok(Ok(reason)) => self.wire.result(job.id, json!({"stopReason":reason})),
                    _ => self.wire.error(job.id, INTERNAL, "The model turn failed"),
                }
            }
        }
        let mut i = 0;
        while i < self.pending.len() {
            if !self.pending[i].worker.is_finished() {
                i += 1;
                continue;
            }
            let Opening {
                id,
                cwd,
                mut cfg,
                worker,
            } = self.pending.swap_remove(i);
            let session = worker
                .join()
                .unwrap_or_else(|_| Err(anyhow::anyhow!("Model discovery stopped")))
                .and_then(|model| {
                    cfg["model"] = json!(model);
                    crate::config::set_window(&self.home, &mut cfg);
                    self.create(cwd, cfg)
                });
            match session {
                Ok(body) => self.wire.result(id, body),
                Err(err) => self.wire.error(id, INVALID_PARAMS, &err.to_string()),
            }
        }
    }

    fn receive(&mut self, raw: &[u8]) {
        let msg: Value = match serde_json::from_slice(raw) {
            Ok(msg) => msg,
            Err(_) => {
                self.wire.error(Value::Null, -32700, "Parse error");
                return;
            }
        };
        let id = msg.get("id").cloned();
        if msg["jsonrpc"] != "2.0"
            || !msg["method"].is_string()
            || id
                .as_ref()
                .is_some_and(|v| !v.is_string() && !v.is_number() && !v.is_null())
        {
            self.wire.error(Value::Null, -32600, "Invalid Request");
            return;
        }
        let method = msg["method"].as_str().unwrap_or_default();
        let params = &msg["params"];
        if !params.is_object() && !params.is_null() {
            if let Some(id) = id {
                self.wire
                    .error(id, INVALID_PARAMS, "params must be an object");
            }
            return;
        }
        if let Some(id) = id {
            match self.dispatch(method, params, &id) {
                Ok(Some(body)) => self.wire.result(id, body),
                Ok(None) => (),
                Err((code, message)) => self.wire.error(id, code, &message),
            }
        } else if method == "session/cancel" && self.ready {
            let _ = self.cancel(params);
        }
    }

    fn dispatch(
        &mut self,
        method: &str,
        p: &Value,
        id: &Value,
    ) -> std::result::Result<Option<Value>, (i64, String)> {
        if method == "initialize" {
            if self.ready {
                return Err((-32600, "Already initialized".into()));
            }
            if !p["protocolVersion"].as_u64().is_some_and(|n| n > 0) {
                return Err((
                    INVALID_PARAMS,
                    "protocolVersion must be a positive integer".into(),
                ));
            }
            self.ready = true;
            return Ok(Some(
                json!({"protocolVersion":1,"agentInfo":{"name":self.home.edition.name(),"version":crate::VERSION},
                "agentCapabilities":{"loadSession":true,"promptCapabilities":{"image":true,"embeddedContext":true},
                    "mcpCapabilities":{"http":false,"sse":false}},"authMethods":[]}),
            ));
        }
        if !self.ready {
            return Err((-32600, "Initialize the connection first".into()));
        }
        match method {
            "session/new" | "session/load" => self
                .open(p, method == "session/load", id)
                .map_err(params_error),
            "session/cancel" => self
                .cancel(p)
                .map(|()| Some(json!({})))
                .map_err(params_error),
            "session/prompt" => {
                self.prompt(p, id.clone())?;
                Ok(None)
            }
            _ => Err((-32601, "Method not found".into())),
        }
    }

    fn open(&mut self, p: &Value, load: bool, id: &Value) -> Result<Option<Value>> {
        let cwd = Path::new(str_at(p, "cwd").context("Missing cwd")?);
        ensure!(
            cwd.is_absolute(),
            "cwd must be an existing absolute directory"
        );
        let cwd = session::valid_folder(cwd)?;
        ensure!(
            p["mcpServers"].is_null() || p["mcpServers"].as_array().is_some_and(Vec::is_empty),
            "ACP session MCP servers are not supported; configure servers with the mcp CLI"
        );
        let requested = if load {
            str_at(p, "sessionId").context("Missing sessionId")?
        } else {
            ""
        };
        ensure!(
            self.sessions.len() + self.pending.len() < 64 || self.sessions.contains_key(requested),
            "Too many open ACP sessions"
        );
        if let Some(conv) = self.sessions.get_mut(requested) {
            ensure!(conv.job.is_none(), "Session is busy");
        }
        if load {
            let saved = session::select(&self.home, &cwd, Some(requested))?
                .filter(|s| s.id == requested)
                .context("Session not found")?;
            ensure!(
                saved.working_dir(&saved.config_for(self.home.edition)?)? == cwd,
                "cwd does not match the saved session directory"
            );
            let _lock = saved.lock()?;
            self.wire.replay(&saved)?;
            self.sessions.insert(
                saved.id,
                Conversation {
                    dir: saved.dir,
                    cwd,
                    job: None,
                },
            );
            return Ok(Some(json!({})));
        }
        let settings = Settings::load(&self.home)?;
        let cfg = settings.effective(&self.home, &self.options, true)?;
        if !cfg["model"].is_null() {
            return self.create(cwd, cfg).map(Some);
        }
        // Network discovery must not delay cancellation of unrelated sessions or EOF.
        let (home, options, cancel) = (
            self.home.clone(),
            self.options.clone(),
            self.stop.child_token(),
        );
        let worker = std::thread::Builder::new()
            .name("acp models".into())
            .spawn(move || {
                crate::backend::runtime()?.block_on(async {
                    tokio::select! {
                        _ = cancel.cancelled() => anyhow::bail!("Connection closed"),
                        found = engine::offered_for(&home, &options, None, &cancel) =>
                            found?.into_iter().next().context("The provider returned no models"),
                    }
                })
            })?;
        self.pending.push(Opening {
            id: id.clone(),
            cwd,
            cfg,
            worker,
        });
        Ok(None)
    }

    fn create(&mut self, cwd: PathBuf, cfg: Value) -> Result<Value> {
        let prompt = session::compose_prompt(
            crate::Edition::from_config(&cfg["harness_mode"]),
            self.options.prompt.as_deref(),
            Surface::Backend,
        );
        let session = Session::create(&self.home, Some(&cwd), cfg, &prompt, Surface::Backend)?;
        let reply = json!({"sessionId":session.id});
        self.sessions.insert(
            session.id,
            Conversation {
                dir: session.dir,
                cwd,
                job: None,
            },
        );
        Ok(reply)
    }

    fn cancel(&mut self, p: &Value) -> Result<()> {
        let sid = str_at(p, "sessionId").context("Missing sessionId")?;
        let conv = self.sessions.get_mut(sid).context("Unknown sessionId")?;
        if let Some(job) = &conv.job {
            job.cancel.cancel();
        }
        Ok(())
    }

    fn prompt(&mut self, p: &Value, id: Value) -> std::result::Result<(), (i64, String)> {
        let sid = str_at(p, "sessionId")
            .context("Missing sessionId")
            .map_err(params_error)?;
        let conv = self
            .sessions
            .get_mut(sid)
            .context("Unknown sessionId")
            .map_err(params_error)?;
        if conv.job.is_some() {
            return Err((STATE, "A prompt is already running in this session".into()));
        }
        let (message, images) = content(&p["prompt"]).map_err(params_error)?;
        let home = self.home.clone();
        let cwd = conv.cwd.clone();
        let saved = Session {
            dir: conv.dir.clone(),
            id: sid.into(),
        };
        let cancel = self.stop.child_token();
        let token = cancel.clone();
        let wire = self.wire.clone();
        let worker = std::thread::Builder::new()
            .name("acp turn".into())
            .spawn(move || {
                let mut stream = Stream::new(&wire, &saved.id);
                let out = crate::backend::runtime().and_then(|rt| {
                    rt.block_on(engine::run(
                        Turn {
                            home: &home,
                            project: Some(&cwd),
                            resume: Some(&saved),
                            options: &Options::default(),
                            surface: Surface::Backend,
                            message: &message,
                            images: &images,
                            cancel: token.clone(),
                        },
                        &mut |row| stream.event(&row),
                    ))
                });
                stream.finish_tool(true, "");
                if token.is_cancelled() {
                    return Ok("cancelled");
                }
                let out = out?;
                let reason = match out.status.as_str() {
                    "interrupted" => "cancelled",
                    "replied" | "done" => "end_turn",
                    "stopped_refusal" => "refusal",
                    "stopped_max_turns" => "max_turn_requests",
                    "context_full" => "max_tokens",
                    _ => anyhow::bail!("The model turn failed"),
                };
                if reason != "cancelled" && !stream.rendered {
                    wire.chunk(&saved.id, "agent_message_chunk", &out.summary);
                }
                Ok(reason)
            })
            .map_err(|_| (INTERNAL, "Could not start ACP worker".into()))?;
        conv.job = Some(Job { id, cancel, worker });
        Ok(())
    }
}

fn content(p: &Value) -> Result<(String, Vec<Image>)> {
    let mut text = Vec::new();
    let mut images = Vec::new();
    for part in p
        .as_array()
        .context("prompt must be a list of content blocks")?
    {
        match part["type"].as_str() {
            Some("text") => text.push(
                part["text"]
                    .as_str()
                    .context("Invalid text content")?
                    .to_owned(),
            ),
            Some("resource_link") => text.push(format!(
                "{}: {}",
                str_at(part, "name").unwrap_or("Resource"),
                str_at(part, "uri").context("Missing resource URI")?
            )),
            Some("resource") if part["resource"]["text"].is_string() => {
                let part = &part["resource"];
                text.push(format!(
                    "{}:\n{}",
                    str_at(part, "uri").context("Missing resource URI")?,
                    part["text"].as_str().unwrap()
                ));
            }
            Some("image" | "resource") => {
                let resource = part["type"] == "resource";
                let block = if resource { &part["resource"] } else { part };
                let data = str_at(block, if resource { "blob" } else { "data" })
                    .context("Missing base64 content")?;
                ensure!(data.len() <= 5_333_336, "Binary content exceeds 4 MB");
                let decoded = base64::engine::general_purpose::STANDARD
                    .decode(data)
                    .context("Invalid base64 content")?;
                ensure!(decoded.len() <= 4_000_000, "Binary content exceeds 4 MB");
                let mime = str_at(block, "mimeType").unwrap_or_default();
                let mime = match mime {
                    "image/png" if decoded.starts_with(b"\x89PNG\r\n\x1a\n") => "image/png",
                    "image/jpeg" if decoded.starts_with(b"\xff\xd8\xff") => "image/jpeg",
                    "image/gif"
                        if decoded.starts_with(b"GIF87a") || decoded.starts_with(b"GIF89a") =>
                    {
                        "image/gif"
                    }
                    "image/webp"
                        if decoded.starts_with(b"RIFF") && decoded.get(8..12) == Some(b"WEBP") =>
                    {
                        "image/webp"
                    }
                    _ if resource && !mime.starts_with("image/") => {
                        text.push(format!(
                            "{}:\n{}",
                            str_at(block, "uri").context("Missing resource URI")?,
                            String::from_utf8(decoded).context("Unsupported binary resource")?
                        ));
                        continue;
                    }
                    _ => anyhow::bail!("Unsupported image format or mismatched MIME type"),
                };
                images.push(Image {
                    mime,
                    base64: data.into(),
                });
                ensure!(images.len() <= 8, "The prompt has more than 8 images");
            }
            _ => anyhow::bail!("Unsupported prompt content type"),
        }
    }
    let text = text.join("\n\n");
    ensure!(
        !text.trim().is_empty() || !images.is_empty(),
        "The prompt is empty"
    );
    Ok((text, images))
}

fn params_error(err: anyhow::Error) -> (i64, String) {
    (INVALID_PARAMS, err.to_string())
}

impl Wire {
    fn send(&self, value: Value) {
        let _ = self.0.send(value);
    }

    fn result(&self, id: Value, body: Value) {
        self.send(json!({"jsonrpc":"2.0","id":id,"result":body}));
    }
    fn error(&self, id: Value, code: i64, message: &str) {
        self.send(json!({"jsonrpc":"2.0","id":id,"error":{"code":code,"message":message}}));
    }
    fn update(&self, sid: &str, update: Value) {
        self.send(json!({"jsonrpc":"2.0","method":"session/update","params":{"sessionId":sid,"update":update}}));
    }
    fn chunk(&self, sid: &str, kind: &str, text: &str) {
        if !text.is_empty() {
            self.update(
                sid,
                json!({"sessionUpdate":kind,"content":{"type":"text","text":text}}),
            );
        }
    }

    fn replay(&self, saved: &Session) -> Result<()> {
        let sid = &saved.id;
        let events = saved.history_events()?;
        if events.is_empty() {
            for (role, text) in saved.history()? {
                self.chunk(
                    sid,
                    if role == "user" {
                        "user_message_chunk"
                    } else {
                        "agent_message_chunk"
                    },
                    &text,
                );
            }
            return Ok(());
        }
        let items = if events
            .iter()
            .any(|e| e["images"].as_u64().unwrap_or_default() > 0)
        {
            saved.items().unwrap_or_default()
        } else {
            Vec::new()
        };
        // Associate by digest, never by folder order: compaction and rewind change
        // ordering. Never replay arbitrary paths from the journal.
        let mut images = HashMap::new();
        for user in items.iter().filter(|row| row["role"] == "user") {
            for (mime, data) in list(&user["content"]).iter().filter_map(image_data) {
                images.insert(crate::hash(data.as_bytes()), (mime, data));
            }
        }
        let mut stream = Stream::new(self, sid);
        for row in events {
            let text = row["text"].as_str().unwrap_or_default();
            match row["kind"].as_str() {
                Some("user") if row["context_only"] != true => {
                    stream.finish_tool(true, "");
                    self.chunk(sid, "user_message_chunk", session::user_text(text));
                    let count = row["images"].as_u64().unwrap_or_default().min(8) as usize;
                    for index in 0..count {
                        if let Some((mime, data)) = row["image_hashes"][index]
                            .as_str()
                            .and_then(|h| images.get(h))
                        {
                            self.update(
                                sid,
                                json!({"sessionUpdate":"user_message_chunk",
                                "content":{"type":"image","mimeType":mime,"data":data}}),
                            );
                        } else {
                            self.chunk(
                                sid,
                                "user_message_chunk",
                                "[Image unavailable in this transcript]",
                            );
                        }
                    }
                }
                Some("assistant") => {
                    stream.finish_tool(true, "");
                    self.chunk(sid, "agent_message_chunk", text);
                }
                Some("reasoning") => self.chunk(sid, "agent_thought_chunk", text),
                Some("tool_call") if row["tool"] != "finish" => {
                    let args = match row["args"].as_str() {
                        Some(raw) => serde_json::from_str(raw).unwrap_or(Value::Null),
                        None => row["args"].clone(),
                    };
                    stream.start_tool(str_at(&row, "tool").unwrap_or("tool"), &args);
                }
                Some("tool_result") => {
                    let failed = row["failed"] == true
                        || row["ok"] == false
                        || row["killed"] == true
                        || row.get("exit_code").is_some_and(|code| code != 0);
                    stream.finish_tool(failed, row["result"].as_str().unwrap_or_default());
                }
                Some("interrupt") => stream.finish_tool(true, ""),
                _ => (),
            }
        }
        stream.finish_tool(true, "");
        Ok(())
    }
}

fn image_data(part: &Value) -> Option<(&str, &str)> {
    let (mime, data) = if part["type"] == "image" && part["source"]["type"] == "base64" {
        (
            part["source"]["media_type"].as_str()?,
            part["source"]["data"].as_str()?,
        )
    } else {
        let url = part["image_url"]
            .as_str()
            .or_else(|| part["image_url"]["url"].as_str())?;
        url.strip_prefix("data:")?.split_once(";base64,")?
    };
    (matches!(
        mime,
        "image/png" | "image/jpeg" | "image/gif" | "image/webp"
    ) && data.len() <= 5_333_336)
        .then_some((mime, data))
}

struct Stream<'a> {
    wire: &'a Wire,
    sid: &'a str,
    rendered: bool,
    tool: Option<String>,
}
impl<'a> Stream<'a> {
    fn new(wire: &'a Wire, sid: &'a str) -> Self {
        Self {
            wire,
            sid,
            rendered: false,
            tool: None,
        }
    }
    fn start_tool(&mut self, name: &str, args: &Value) {
        self.finish_tool(true, "");
        let title = str_at(args, "description").unwrap_or(name);
        let kind = match name {
            "bash" => "execute",
            "read" | "view_image" => "read",
            "edit" | "write" => "edit",
            "grep" | "find" => "search",
            _ => "other",
        };
        static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
        let key = crate::random_hex::<16>().unwrap_or_else(|_| {
            format!(
                "{}-{}",
                self.sid,
                SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
            )
        });
        self.wire.update(
            self.sid,
            json!({"sessionUpdate":"tool_call","toolCallId":key,"title":title,
            "kind":kind,"status":"in_progress"}),
        );
        self.tool = Some(key);
    }
    fn finish_tool(&mut self, failed: bool, text: &str) {
        if let Some(key) = self.tool.take() {
            self.wire.update(
                self.sid,
                json!({"sessionUpdate":"tool_call_update","toolCallId":key,
                "status": if failed {"failed"} else {"completed"},
                "content":[{"type":"content","content":{"type":"text","text":text}}]}),
            );
        }
    }
    fn event(&mut self, row: &Value) {
        let delta = row["delta"].as_str().unwrap_or_default();
        match row["type"].as_str() {
            Some("model_call") => self.rendered = false,
            Some("text") if !delta.is_empty() => {
                self.rendered = true;
                self.wire.chunk(self.sid, "agent_message_chunk", delta);
            }
            Some("reasoning") => self.wire.chunk(self.sid, "agent_thought_chunk", delta),
            Some("retry" | "transport_fallback") => {
                if self.rendered {
                    self.wire.chunk(
                        self.sid,
                        "agent_message_chunk",
                        "\n\n[Retrying the model request; partial output may repeat.]\n\n",
                    );
                }
                self.rendered = false;
            }
            Some("tool_start") => {
                self.start_tool(str_at(row, "name").unwrap_or("tool"), &row["args"])
            }
            Some("tool_end") => self.finish_tool(
                row["failed"] == true || row["ok"] == false,
                row["result"].as_str().unwrap_or_default(),
            ),
            _ => (),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::fd::AsRawFd;

    #[test]
    fn stalled_reader_times_out() {
        let (output, _unread) = std::os::unix::net::UnixStream::pair().unwrap();
        output.set_nonblocking(true).unwrap();
        let err = write_frame(
            output.as_raw_fd(),
            &vec![0; 8 * 1024 * 1024],
            Instant::now() + Duration::from_millis(100),
        )
        .unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::TimedOut);
    }

    #[test]
    fn stream_separates_retries_and_marks_failed_tools() {
        let (tx, rx) = mpsc::sync_channel(10);
        let wire = Wire(tx);
        let mut stream = Stream::new(&wire, "s");
        stream.event(&json!({"type":"text","delta":"partial"}));
        assert!(stream.rendered);
        stream.event(&json!({"type":"retry"}));
        assert!(!stream.rendered);
        let _ = rx.try_recv().unwrap();
        assert!(
            rx.try_recv().unwrap()["params"]["update"]["content"]["text"]
                .as_str()
                .unwrap()
                .contains("Retrying")
        );
        let mut ids = Vec::new();
        for _ in 0..2 {
            let mut s = Stream::new(&wire, "s");
            s.event(&json!({"type":"tool_start","name":"bash"}));
            s.event(&json!({"type":"tool_end","failed":true}));
            let start = rx.try_recv().unwrap()["params"]["update"].clone();
            let end = rx.try_recv().unwrap()["params"]["update"].clone();
            assert_eq!(start["kind"], "execute");
            assert_eq!(end["status"], "failed");
            assert_eq!(start["toolCallId"], end["toolCallId"]);
            ids.push(start["toolCallId"].clone());
        }
        assert_ne!(ids[0], ids[1]);
    }

    #[test]
    fn replay_keeps_image_and_tool_but_not_rewound_message() {
        let root = tempfile::tempdir().unwrap();
        let home = Home::at(crate::Edition::Darkmode, root.path()).unwrap();
        let saved = Session::create(&home, None, json!({}), "test", Surface::Backend).unwrap();
        let image = Image {
            mime: "image/png",
            base64: "iVBORw0KGgo=".to_owned(),
        };
        let user = crate::provider::user(crate::config::CHAT, "A", std::slice::from_ref(&image));
        let _lock = saved.lock().unwrap();
        saved.save_items(&[user], &mut json!({})).unwrap();
        saved.journal(&json!(0),"user",json!({"text":"A","images":1,"image_hashes":[crate::hash(image.base64.as_bytes())]})).unwrap();
        saved
            .journal(&json!(0), "tool_call", json!({"tool":"bash","args":"{}"}))
            .unwrap();
        saved
            .journal(
                &json!(0),
                "tool_result",
                json!({"failed":false,"result":"ok"}),
            )
            .unwrap();
        saved
            .journal(&json!(1), "user", json!({"text":"B"}))
            .unwrap();
        saved
            .journal(&json!(1), "rewind", json!({"users":1}))
            .unwrap();
        let (tx, rx) = mpsc::sync_channel(10);
        Wire(tx).replay(&saved).unwrap();
        let updates: Vec<_> = rx
            .try_iter()
            .map(|r| r["params"]["update"].clone())
            .collect();
        assert_eq!(updates.len(), 4);
        assert_eq!(updates[0]["content"]["text"], "A");
        assert_eq!(updates[1]["content"]["data"], image.base64);
        assert_eq!(updates[2]["sessionUpdate"], "tool_call");
        assert_eq!(updates[3]["status"], "completed");
    }
}
