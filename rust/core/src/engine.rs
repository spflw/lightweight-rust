use std::fs;
use std::path::Path;
use std::sync::mpsc::Receiver;
use std::time::Duration;

use anyhow::{Context, Result, bail, ensure};
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

use crate::config::{Home, Options, Settings, set_window, str_at};
use crate::provider::{self, Gateway, HttpError, Image, PlanLimit, Reply, Stopped, TransportError};
use crate::session::{self, Session, Surface, atomic_json, atomic_write, compose_prompt};
use crate::{Edition, VERSION, hash, now, random_hex, read_json, tools};

pub(crate) type Emit<'a> = &'a mut dyn FnMut(Value);

pub(crate) struct Turn<'a> {
    pub(crate) home: &'a Home,
    pub(crate) project: Option<&'a Path>,
    pub(crate) resume: Option<&'a Session>,
    pub(crate) options: &'a Options,
    pub(crate) surface: Surface,
    pub(crate) message: &'a str,
    pub(crate) images: &'a [Image],
    pub(crate) cancel: CancellationToken,
}

pub(crate) struct Outcome {
    pub(crate) session: Session,
    pub(crate) status: String,
    pub(crate) summary: String,
    pub(crate) model: Option<String>,
}

pub(crate) async fn offered_for(
    home: &Home,
    options: &Options,
    resume: Option<&Session>,
    cancel: &CancellationToken,
) -> Result<Vec<String>> {
    let settings = Settings::load(home)?;
    let cfg = if let Some(session) = resume {
        session.config_for(home.edition)?
    } else {
        settings.effective(home, options, false)?
    };
    models(home, &settings, &cfg, cancel).await
}

async fn models(
    home: &Home,
    settings: &Settings,
    cfg: &Value,
    cancel: &CancellationToken,
) -> Result<Vec<String>> {
    if let Some(models) = settings.saved_models(cfg) {
        return Ok(models.to_vec());
    }
    let mut gateway = Gateway::new(cfg, settings.credential_async(home, cfg).await?)?;
    let models = match gateway.discover(cancel).await {
        Err(err)
            if gateway.is_chatgpt()
                && err
                    .downcast_ref::<HttpError>()
                    .is_some_and(|e| e.status == 401) =>
        {
            gateway.set_key(crate::auth::access_token(home, true).await?);
            gateway.discover(cancel).await
        }
        other => other,
    }?;
    if gateway.is_chatgpt() {
        let windows: serde_json::Map<_, _> = models
            .iter()
            .filter_map(|(id, window)| window.map(|n| (id.clone(), json!(n))))
            .collect();
        if !windows.is_empty() {
            atomic_json(
                &home.path.join(crate::config::CHATGPT_MODEL_WINDOWS),
                &Value::Object(windows),
            )?;
        }
    }
    Ok(models.into_iter().map(|(id, _)| id).collect())
}

pub(crate) async fn run(input: Turn<'_>, emit: Emit<'_>) -> Result<Outcome> {
    run_turn(input, emit, None).await
}

pub(crate) async fn run_with_inbox(
    input: Turn<'_>,
    emit: Emit<'_>,
    inbox: &Receiver<String>,
) -> Result<Outcome> {
    run_turn(input, emit, Some(inbox)).await
}

async fn run_turn(
    input: Turn<'_>,
    emit: Emit<'_>,
    inbox: Option<&Receiver<String>>,
) -> Result<Outcome> {
    ensure!(
        !input.message.trim().is_empty() || !input.images.is_empty(),
        "No task: enter a message"
    );
    ensure!(
        input
            .options
            .mode
            .is_none_or(|mode| mode == input.home.edition),
        "Launch the other edition to use its mode"
    );
    let settings = Settings::load(input.home)?;
    let (session, lock, cfg, prompt, gateway) = if let Some(existing) = input.resume {
        let session = Session {
            dir: existing.dir.clone(),
            id: existing.id.clone(),
        };
        let lock = session.lock()?;
        let mut cfg = session.config_for(input.home.edition)?;
        let original_cfg = cfg.clone();
        let binding = str_at(&cfg, "connection_id").unwrap_or("current");
        ensure!(
            input
                .options
                .connection
                .as_deref()
                .is_none_or(|id| id == binding),
            "A resumed session keeps its existing connection; start a new session to use a different one"
        );
        if let Some(model) = &input.options.model {
            if cfg["model"] != *model {
                cfg["context_window"] = Value::Null;
            }
            cfg["model"] = json!(model);
        }
        if let Some(effort) = &input.options.effort {
            cfg["reasoning_effort"] = json!(effort);
        }
        set_window(input.home, &mut cfg);
        let gateway = Gateway::new(&cfg, settings.credential_async(input.home, &cfg).await?)?;
        let path = session.dir.join("prompt.md");
        let prompt = if let Some(custom) = &input.options.prompt {
            let prompt = compose_prompt(
                Edition::from_config(&cfg["harness_mode"]),
                Some(custom),
                input.surface,
            );
            atomic_write(&path, prompt.as_bytes())?;
            prompt
        } else {
            fs::read_to_string(&path)?
        };
        if input.surface.interactive() && cfg != original_cfg {
            atomic_json(&session.dir.join("config.json"), &cfg)?;
        }
        (session, lock, cfg, prompt, gateway)
    } else {
        let mut cfg = settings.effective(input.home, input.options, input.surface.interactive())?;
        if str_at(&cfg, "model").is_none() {
            let selected = models(input.home, &settings, &cfg, &input.cancel)
                .await?
                .into_iter()
                .next()
                .context(
                    "The provider returned no models. Check its model list or set 'model' in TOML",
                )?;
            cfg["model"] = json!(selected);
            set_window(input.home, &mut cfg);
        }
        let gateway = Gateway::new(&cfg, settings.credential_async(input.home, &cfg).await?)?;
        if input.cancel.is_cancelled() {
            return Err(Stopped.into());
        }
        let prompt = compose_prompt(
            Edition::from_config(&cfg["harness_mode"]),
            input.options.prompt.as_deref(),
            input.surface,
        );
        let session = Session::create(input.home, input.project, cfg, &prompt, input.surface)?;
        let lock = session.lock()?;
        let cfg = session.config()?;
        (session, lock, cfg, prompt, gateway)
    };
    let cwd = session.working_dir(&cfg)?;
    let state_file = session.dir.join(".state/meta.json");
    let mut meta = if state_file.try_exists()? {
        read_json(&state_file)?
    } else {
        json!({"turn":0,"t0":now(),"session_id":random_hex::<16>()?,"notes":[],"cost_usd":0.0,"cost_known":true})
    };
    ensure!(meta.is_object(), "Invalid session state");
    let sid = gateway_id(&meta)?;
    let transcript = session.dir.join("transcript.json");
    let before_edit = session.dir.join(".state/transcript.last_good.json");
    let has_backup = before_edit.try_exists()?;
    let primary = session.items();
    let restored = primary.is_err() && has_backup;
    let mut items = if restored {
        session.last_good_items()?
    } else {
        primary?
    };
    let first = items.is_empty();
    let protocol = crate::config::kind(&cfg);
    provider::repair(
        protocol,
        &mut items,
        "[interrupted before this tool finished]",
    );
    let was_edited = !restored
        && has_backup
        && (meta["transcript_edit_pending"] == true
            || str_at(&meta, "transcript_sha")
                .is_some_and(|sha| fs::read(&transcript).is_ok_and(|b| hash(b) != sha)));
    meta["transcript_edit_pending"] = json!(was_edited);
    let mut backup = if was_edited {
        Some(session.last_good_items()?)
    } else {
        None
    };
    let image_part = match protocol {
        crate::config::CHAT => "an image_url part",
        crate::config::ANTHROPIC => "an image block",
        _ => "an input_image part",
    };
    let mut prompt = prompt
        .replace("{transcript_path}", &transcript.to_string_lossy())
        .replace("{image_part}", image_part);
    if cfg["progress_updates"] == true {
        prompt.push_str(include_str!("../assets/progress-note.txt"));
    }
    let task = provider::redact(input.message.trim(), gateway.key());
    let message = if first {
        format!(
            "{}{task}{}",
            provider::redact(&session::context(input.home, &cwd, &cfg), gateway.key()),
            if input.surface == Surface::Headless {
                "\n"
            } else {
                ""
            }
        )
    } else {
        task.clone()
    };
    if first && input.surface == Surface::Headless {
        atomic_write(&session.dir.join("task.md"), message.as_bytes())?;
    }
    if first
        && input.surface.interactive()
        && let Some(title) = session::conversation_title(&task)
    {
        let path = session.dir.join("session.json");
        let mut meta = read_json(&path)?;
        if meta["title"].is_null() {
            meta["title"] = json!(title);
            atomic_json(&path, &meta)?;
        }
    }
    let user = provider::user(protocol, &message, input.images);
    let _workdir_turn = crate::snapshots::WorkdirTurn::enter(&cwd, &session)?;
    session.record_message(&task, items.len())?;
    if let Some(original) = &mut backup {
        provider::repair(
            protocol,
            original,
            "[interrupted before this tool finished]",
        );
        original.push(user.clone());
    }
    items.push(user);
    session.journal(
        &meta["turn"],
        "user",
        json!({"text":task,"images":input.images.len(),
            "image_hashes":input.images.iter().map(|img| hash(img.base64.as_bytes())).collect::<Vec<_>>()}),
    )?;
    meta["status"] = json!("running");
    meta["model"] = cfg["model"].clone();
    meta["auth"] = json!(if gateway.is_chatgpt() {
        "chatgpt"
    } else if gateway.key().is_some() {
        "api_key"
    } else {
        "none"
    });
    session.save_items(&items, &mut meta)?;
    atomic_json(&state_file, &meta)?;
    emit(
        json!({"type":"session","schema":1,"id":session.id,"path":session.dir,"version":VERSION,
        "resumed":input.resume.is_some()}),
    );
    if was_edited || restored {
        emit(json!({"type":"context_edit","items_after":items.len(),"restored":restored}));
    }
    let checkpoint = if input.surface == Surface::Terminal {
        match crate::snapshots::Checkpoint::begin(input.home, &session, &cwd) {
            Ok(checkpoint) => checkpoint,
            Err(_) => {
                emit(
                    json!({"type":"terminal_notice","text":"Git checkpoint unavailable for this turn"}),
                );
                None
            }
        }
    } else {
        None
    };
    let specs = tools::specs(Edition::from_config(&cfg["harness_mode"]));
    let mut agent = Agent {
        session: &session,
        cfg: &cfg,
        protocol,
        gateway,
        cwd: &cwd,
        cancel: &input.cancel,
        home: input.home,
        meta,
        items,
        prompt,
        specs,
        state_file: &state_file,
        emit,
        terminal: input.surface == Surface::Terminal,
        partial: String::new(),
        backup,
        inbox,
        pricing: crate::config::pricing(input.home, &cfg),
    };
    let interactive = input.surface.interactive() || input.resume.is_some();
    let result = agent.loop_turn(sid, interactive).await;
    let (status, summary) = match result {
        Ok(summary) => (if interactive { "replied" } else { "done" }, summary),
        Err(err) => {
            let stopped = err.is::<Stopped>() || input.cancel.is_cancelled();
            if stopped && !agent.partial.trim().is_empty() {
                let partial = provider::redact(&agent.partial, agent.gateway.key());
                agent.items.push(provider::partial(protocol, &partial));
                agent.journal("assistant", json!({"text":partial,"partial":true}))?;
            }
            provider::repair(
                protocol,
                &mut agent.items,
                "[interrupted before this tool finished]",
            );
            if stopped {
                agent.journal("interrupt", json!({}))?;
            }
            (
                if stopped {
                    "interrupted"
                } else if let Some(stop) = err.downcast_ref::<TurnStop>() {
                    stop.0
                } else if err.is::<PlanLimit>() {
                    "stopped_usage_limit"
                } else {
                    "error"
                },
                provider::redact(&err.to_string(), agent.gateway.key()),
            )
        }
    };
    agent.meta["status"] = json!(if status == "replied" { "idle" } else { status });
    agent.meta["finish_summary"] = if status == "replied" {
        Value::Null
    } else {
        json!(summary)
    };
    atomic_write(
        &session.dir.join("log/result.md"),
        format!("# {status}\n\n{summary}\n").as_bytes(),
    )?;
    agent.journal(
        if interactive { "turn_end" } else { "finish" },
        json!({"status":status,"summary":summary}),
    )?;
    agent.save()?;
    if let Some(checkpoint) = checkpoint
        && checkpoint.finish(&session).is_err()
    {
        (agent.emit)(
            json!({"type":"terminal_notice","text":"Git checkpoint unavailable for this turn"}),
        );
    }
    let usage: serde_json::Map<_, _> = [
        "model_calls",
        "tool_calls",
        "input_tokens",
        "cached_tokens",
        "cache_write_tokens",
        "output_tokens",
        "cost_usd",
        "cost_known",
    ]
    .into_iter()
    .map(|k| (k.into(), agent.meta[k].clone()))
    .collect();
    (agent.emit)(
        json!({"type": "result", "status": status, "summary": summary,
            "session": session.dir, "model": cfg["model"], "usage": usage}),
    );
    drop(_workdir_turn);
    drop(lock);
    Ok(Outcome {
        session,
        status: status.into(),
        summary,
        model: str_at(&cfg, "model").map(str::to_owned),
    })
}

fn gateway_id(meta: &Value) -> Result<String> {
    Ok(str_at(meta, "session_id")
        .context("Missing session identity")?
        .into())
}

struct Agent<'a> {
    session: &'a Session,
    cfg: &'a Value,
    protocol: &'a str,
    gateway: Gateway,
    cwd: &'a Path,
    cancel: &'a CancellationToken,
    home: &'a Home,
    meta: Value,
    items: Vec<Value>,
    prompt: String,
    specs: Vec<Value>,
    state_file: &'a Path,
    emit: Emit<'a>,
    terminal: bool,
    partial: String,
    inbox: Option<&'a Receiver<String>>,
    pricing: Option<Value>,
    // Original history including unrolled input/results. Never replay a completed tool on rollback.
    backup: Option<Vec<Value>>,
}

impl Agent<'_> {
    fn journal(&self, name: &str, data: Value) -> Result<()> {
        self.session.journal(&self.meta["turn"], name, data)
    }
    fn save(&mut self) -> Result<()> {
        // A person can edit the transcript without taking the session lock. Do not write
        // stale items back after an in-flight call, including on the error/interrupt path.
        let current = fs::read(self.session.dir.join("transcript.json"));
        let unchanged = current.is_ok_and(|bytes| self.meta["transcript_sha"] == hash(bytes));
        if unchanged {
            self.session.save_items(&self.items, &mut self.meta)?;
        }
        self.meta["elapsed_s"] = json!(now() - self.meta["t0"].as_f64().unwrap_or_else(now));
        self.meta["version"] = json!(VERSION);
        atomic_json(self.state_file, &self.meta)?;
        ensure!(
            unchanged || self.meta["status"] != "running",
            "The transcript changed during a request. Kept the edit; resume to continue."
        );
        Ok(())
    }

    fn adopt_transcript_edit(&mut self) -> Result<bool> {
        let path = self.session.dir.join("transcript.json");
        let raw = fs::read(&path).context("The active transcript is unavailable")?;
        let sha = hash(&raw);
        if self.meta["transcript_sha"] == sha {
            return Ok(false);
        }
        let items = crate::session::parse_items(&raw)
            .context("Cannot read the edited transcript. Kept it unchanged.")?;
        let before = self.items.len();
        self.backup
            .get_or_insert(std::mem::replace(&mut self.items, items));
        self.inc("transcript_edits", 1);
        self.meta["transcript_sha"] = json!(sha);
        self.meta["transcript_edit_pending"] = json!(true);
        self.journal(
            "transcript_edit",
            json!({"items_before":before,"items_after":self.items.len()}),
        )?;
        (self.emit)(json!({"type":"context_edit","items_after":self.items.len(),"restored":false}));
        Ok(true)
    }

    fn deliver_inbox(&mut self) -> Result<()> {
        let Some(inbox) = self.inbox else {
            return Ok(());
        };
        for message in inbox.try_iter() {
            let text = provider::redact(&message, self.gateway.key());
            let item = provider::user(self.protocol, &text, &[]);
            if let Some(backup) = &mut self.backup {
                backup.push(item.clone());
            }
            self.items.push(item);
            self.journal("user", json!({"text":text,"queued":true,"images":0}))?;
            self.save()?;
            (self.emit)(json!({"type":"inbox","text":text}));
        }
        Ok(())
    }

    fn inc(&mut self, k: &str, add: u64) {
        self.meta[k] = json!(self.meta[k].as_u64().unwrap_or(0).saturating_add(add));
    }

    async fn loop_turn(&mut self, sid: String, interactive: bool) -> Result<String> {
        let max =
            self.cfg["max_turns"]
                .as_u64()
                .unwrap_or(if interactive { u64::MAX } else { 1000 });
        let mut empty_replies = 0;
        for step in 0..max {
            if self.cancel.is_cancelled() {
                return Err(Stopped.into());
            }
            self.check_budget()?;
            self.adopt_transcript_edit()?;
            if step > 0 {
                self.deliver_inbox()?;
            }
            self.compact(&sid, false).await?;
            self.check_budget()?;
            let mut overflow_compacted = false;
            self.inc("turn", 1);
            let turn = self.meta["turn"].as_u64().unwrap_or(1);
            (self.emit)(json!({"type":"model_call","turn":turn}));
            let mut req = provider::request(
                self.cfg,
                &self.prompt,
                &self.items,
                &self.specs,
                &sid,
                self.gateway.is_chatgpt(),
            );
            let reply = loop {
                match self.request_retry(&mut req, &sid).await {
                    Err(err)
                        if err
                            .downcast_ref::<HttpError>()
                            .is_some_and(|e| e.rejects_edit)
                            && self.backup.is_some() =>
                    {
                        self.items = self.backup.take().expect("checked above");
                        provider::repair(
                            self.protocol,
                            &mut self.items,
                            "[interrupted before this tool finished]",
                        );
                        self.journal("transcript_revert", json!({"error":err.to_string()}))?;
                        self.meta["transcript_edit_pending"] = json!(false);
                        self.save()?;
                        (self.emit)(json!({"type":"context_edit","restored":true}));
                        req = provider::request(
                            self.cfg,
                            &self.prompt,
                            &self.items,
                            &self.specs,
                            &sid,
                            self.gateway.is_chatgpt(),
                        );
                    }
                    Err(err)
                        if err
                            .downcast_ref::<HttpError>()
                            .is_some_and(|e| e.status == 413 || e.context_overflow) =>
                    {
                        if overflow_compacted || !self.compact(&sid, true).await? {
                            bail!(TurnStop(
                                "context_full",
                                "The context no longer fits the model's window".into()
                            ));
                        }
                        self.check_budget()?;
                        overflow_compacted = true;
                        req = provider::request(
                            self.cfg,
                            &self.prompt,
                            &self.items,
                            &self.specs,
                            &sid,
                            self.gateway.is_chatgpt(),
                        );
                    }
                    result => break result?,
                }
            };
            self.partial.clear();
            let reply = provider::digest(self.protocol, &reply)?;
            self.backup = None;
            self.meta["transcript_edit_pending"] = json!(false);
            self.usage(&reply, false)?;
            if reply.refused {
                return Err(refusal());
            }
            if !reply.incomplete && reply.calls.is_empty() && reply.text.trim().is_empty() {
                // A completed, billable response is not necessarily a reply. Do not
                // store an empty assistant turn or re-run the previous tool call.
                empty_replies += 1;
                self.save()?;
                ensure!(
                    empty_replies < 3,
                    "No text or tool calls in 3 consecutive responses; no final answer was received"
                );
                self.check_budget()?;
                (self.emit)(
                    json!({"type":"retry","reason":"empty reply","attempt":empty_replies,
                        "delay_s":0.2,"layer":"empty"}),
                );
                tokio::select! {
                    _ = self.cancel.cancelled() => return Err(Stopped.into()),
                    _ = tokio::time::sleep(Duration::from_millis(200)) => {},
                }
                continue;
            }
            empty_replies = 0;
            self.items.extend(reply.items);
            if !reply.text.is_empty() {
                self.journal("assistant", json!({"text":reply.text}))?;
                if self.terminal {
                    (self.emit)(json!({"type":"terminal_reply","delta":reply.text}));
                }
            }
            if reply.incomplete {
                self.items.push(provider::note(
                    self.protocol,
                    "[harness] the model response was cut off by the output limit.",
                ));
                self.save()?;
                continue;
            }
            self.save()?;
            if reply.calls.is_empty() {
                return Ok(reply.text);
            }
            let mut images = Vec::new();
            for (i, call) in reply.calls.into_iter().enumerate() {
                self.inc("tool_calls", 1);
                (self.emit)(json!({"type":"tool_start","name":call.name,"args":call.args}));
                self.journal(
                    "tool_call",
                    json!({"tool":call.name,"args":call.args.as_ref().map(Value::to_string)}),
                )?;
                let context = tools::ToolContext {
                    home: self.home,
                    session: &self.session.dir,
                    cwd: self.cwd,
                    cfg: self.cfg,
                    cancel: self.cancel,
                    key: self.gateway.key(),
                };
                let output = context
                    .run(&call.name, call.args.as_ref(), (turn, i + 1))
                    .await;
                self.adopt_transcript_edit()?;
                let output = output?;
                let result = provider::tool_result(self.protocol, &call.id, &output.text);
                if let Some(backup) = &mut self.backup {
                    backup.push(result.clone());
                }
                if self.backup.is_none()
                    || self
                        .items
                        .iter()
                        .any(|item| provider::has_call(self.protocol, item, &call.id))
                {
                    self.items.push(result);
                }
                let mut fields = json!({"tool":call.name,"result":output.text,
                    "failed":output.failed,"ok":!output.failed});
                output.annotate(&mut fields);
                if let Some(image) = output.image {
                    images.push(image);
                }
                self.journal("tool_result", fields.clone())?;
                let row = fields.as_object_mut().expect("tool result is an object");
                row.remove("tool");
                fields["type"] = json!("tool_end");
                fields["name"] = json!(call.name);
                (self.emit)(fields);
                self.save()?;
            }
            if !images.is_empty() {
                let item = provider::user(self.protocol, "", &images);
                if let Some(backup) = &mut self.backup {
                    backup.push(item.clone());
                }
                self.items.push(item);
            }
            if self.meta["transcript_edit_pending"] == true {
                provider::repair(
                    self.protocol,
                    &mut self.items,
                    "[tool result missing after editing transcript]",
                );
            }
            if self.cfg["status_line"] != false {
                let window = self.cfg["context_window"]
                    .as_u64()
                    .map(|n| format!(" / {}", group(n)))
                    .unwrap_or_default();
                let context = group(
                    self.meta["last_context_tokens"]
                        .as_u64()
                        .unwrap_or_default(),
                );
                let input = group(self.meta["input_tokens"].as_u64().unwrap_or_default());
                let cached = group(self.meta["cached_tokens"].as_u64().unwrap_or_default());
                let output = group(self.meta["output_tokens"].as_u64().unwrap_or_default());
                let elapsed = (now() - self.meta["t0"].as_f64().unwrap_or_else(now)) / 60.0;
                let price = match self.meta["cost_usd"].as_f64() {
                    Some(cost) if self.meta["cost_known"] == true => {
                        format!(" | ${cost:.2}")
                    }
                    _ => String::new(),
                };
                let line = format!(
                    "[harness] turn {turn} | context {context}{window} tokens | total in {input} \
                    (cached {cached}) out {output}{price} | {elapsed:.1} min elapsed"
                );
                self.items.push(provider::note(self.protocol, &line));
            }
            self.save()?;
        }
        bail!(TurnStop(
            "stopped_max_turns",
            format!("max_turns={max} reached")
        ))
    }

    async fn request_retry(&mut self, req: &mut Value, sid: &str) -> Result<Value> {
        let mut request_retries = self.cfg["request_max_retries"]
            .as_u64()
            .unwrap_or(4)
            .min(100);
        let mut stream_retries = self.cfg["stream_max_retries"]
            .as_u64()
            .unwrap_or(5)
            .min(100);
        let mut attempt = 0;
        let mut waited = Duration::ZERO;
        let mut refreshed = false;
        loop {
            self.check_budget()?;
            self.inc("model_calls", 1);
            let mut buffers = [String::new(), String::new()];
            let secret = self.gateway.key();
            let (emit, partial) = (&mut self.emit, &mut self.partial);
            partial.clear();
            let mut present = |kind: &str, value: String| {
                if !value.is_empty() {
                    if kind == "text" {
                        partial.push_str(&value);
                    }
                    emit(json!({"type":kind,"delta":value}));
                }
            };
            let reply = self
                .gateway
                .call(req, sid, self.cancel, &mut |kind, delta| {
                    let buf = &mut buffers[usize::from(kind != "text")];
                    buf.push_str(delta);
                    let safe = provider::redact(buf, secret);
                    let mut end = safe.len();
                    if let Some(secret) = secret {
                        let max = safe.len().min(secret.len().saturating_sub(1));
                        end -= (1..=max)
                            .rev()
                            .find(|n| {
                                secret
                                    .get(..*n)
                                    .is_some_and(|prefix| safe.ends_with(prefix))
                            })
                            .unwrap_or_default();
                    }
                    present(kind, safe[..end].into());
                    *buf = safe[end..].into();
                })
                .await;
            for (kind, buf) in ["text", "reasoning"].into_iter().zip(buffers) {
                present(kind, provider::redact(&buf, secret));
            }
            let error = match reply {
                Ok(mut reply) => {
                    provider::clean(&mut reply, secret);
                    return Ok(reply);
                }
                Err(error) => error,
            };
            let delay = if let Some(http) = error.downcast_ref::<HttpError>() {
                if http.status == 401 && self.gateway.is_chatgpt() && !refreshed {
                    refreshed = true;
                    let fresh = crate::auth::access_token(self.home, true).await?;
                    self.gateway.set_key(fresh);
                    continue;
                }
                if http.rejects_stream_options
                    && self.protocol == crate::config::CHAT
                    && req.get("stream_options").is_some()
                {
                    req.as_object_mut().unwrap().remove("stream_options");
                    self.gateway.disable_stream_options();
                    (self.emit)(json!({"type":"retry","reason":"without stream options"}));
                    continue;
                }
                if http.terminal
                    || request_retries == 0
                    || !matches!(http.status, 408 | 429 | 500..=599)
                {
                    return Err(error);
                }
                request_retries -= 1;
                http.retry.unwrap_or_else(|| backoff(attempt))
            } else if (error.is::<TransportError>() || error.is::<provider::StreamFailure>())
                && stream_retries > 0
            {
                stream_retries -= 1;
                error
                    .downcast_ref::<provider::StreamFailure>()
                    .and_then(|e| e.retry)
                    .unwrap_or_else(|| backoff(attempt))
            } else {
                return Err(error);
            };
            waited = waited.saturating_add(delay);
            if self.cfg["retry_budget_s"]
                .as_f64()
                .is_some_and(|s| waited.as_secs_f64() > s)
            {
                return Err(error);
            }
            attempt += 1;
            (self.emit)(
                json!({"type":"retry","attempt":attempt,"delay_s":delay.as_secs_f64(),"reason":error.to_string()}),
            );
            tokio::select! {
                _ = self.cancel.cancelled() => return Err(Stopped.into()),
                _ = tokio::time::sleep(delay) => {},
            }
        }
    }

    fn check_budget(&self) -> Result<()> {
        check_budget(self.cfg, &self.meta, self.pricing.as_ref())
    }

    fn usage(&mut self, reply: &Reply, summary: bool) -> Result<()> {
        let u = &reply.usage;
        let input = u["input_tokens"]
            .as_u64()
            .or_else(|| u["prompt_tokens"].as_u64());
        let output = u["output_tokens"]
            .as_u64()
            .or_else(|| u["completion_tokens"].as_u64());
        let detail = |key: &str| {
            u["input_tokens_details"][key]
                .as_u64()
                .or_else(|| u["prompt_tokens_details"][key].as_u64())
        };
        let cached = detail("cached_tokens")
            .or_else(|| u["cache_read_input_tokens"].as_u64())
            .or_else(|| u["prompt_cache_hit_tokens"].as_u64())
            .unwrap_or_default();
        let written = detail("cache_write_tokens")
            .or_else(|| u["cache_creation_input_tokens"].as_u64())
            .unwrap_or_default();
        let reasoning = u["output_tokens_details"]["reasoning_tokens"]
            .as_u64()
            .or_else(|| u["completion_tokens_details"]["reasoning_tokens"].as_u64())
            .unwrap_or_default();
        let mut total = input.unwrap_or_default();
        if self.protocol == crate::config::ANTHROPIC {
            total = total.saturating_add(cached).saturating_add(written);
        }
        let cost = input
            .zip(output)
            .and_then(|(_, out)| call_cost(self.pricing.as_ref()?, total, cached, written, out))
            .or_else(|| amount(&u["cost_usd"]))
            .or_else(|| amount(&u["cost"]));
        if let Some(cost) = cost {
            let accumulated = self.meta["cost_usd"].as_f64().unwrap_or_default() + cost;
            self.meta["cost_usd"] = json!(accumulated);
        } else {
            // Once a call is unpriced, a later priced call cannot reconstruct the total.
            self.meta["cost_known"] = json!(false);
        }
        self.inc("input_tokens", total);
        self.inc("cached_tokens", cached);
        self.inc("cache_write_tokens", written);
        self.inc("output_tokens", output.unwrap_or_default());
        self.inc("reasoning_tokens", reasoning);
        if !summary {
            self.meta["last_context_tokens"] = json!(total);
        }
        let mut fields = json!({"model":self.cfg["model"],"input_tokens":total,
            "output_tokens":output.unwrap_or_default(),
            "cached_tokens":cached,"cache_write_tokens":written,"reasoning_tokens":reasoning,"cost_usd":cost});
        if summary {
            fields["purpose"] = json!("compaction");
        }
        self.journal("model_call", fields)
    }

    async fn compact(&mut self, sid: &str, force: bool) -> Result<bool> {
        let total = estimate(&json!(self.items))
            + estimate(&json!(self.prompt))
            + estimate(&json!(self.specs));
        if !force && total <= crate::config::compaction_threshold(self.cfg) {
            return Ok(false);
        }
        let keep =
            crate::config::compaction_budget(self.cfg, "keep_recent_tokens").unwrap_or(20_000);
        let mut boundary = self.items.len();
        let mut kept = 0;
        while boundary > 0 && (kept < keep || boundary == self.items.len()) {
            boundary -= 1;
            kept += estimate(&self.items[boundary]);
        }
        // Keep a native assistant response together with its reasoning and tool results.
        while boundary > 0
            && (provider::is_result(self.protocol, &self.items[boundary])
                || provider::has_calls(self.protocol, &self.items[boundary - 1])
                || self.items[boundary - 1]["type"] == "reasoning"
                || self.items[boundary - 1]["role"] == "assistant"
                    && self.items[boundary]["type"] == "function_call")
        {
            boundary -= 1;
        }
        if boundary == 0 {
            return Ok(false);
        }
        let asset: Value = serde_json::from_str(include_str!("../assets/compaction.json")).unwrap();
        let history = summary_text(&self.items[..boundary]);
        if history.trim().is_empty() {
            return Ok(false);
        }
        let text = format!(
            "<conversation>\n{history}\n</conversation>\n\n{}",
            asset["format"].as_str().unwrap()
        );
        let mut cfg = self.cfg.clone();
        cfg["request_extra"] = Value::Null;
        let prompt = asset["system"].as_str().unwrap();
        let cap = self.cfg["max_output_tokens"].as_u64().unwrap_or(16_384);
        if let Some(window) = self.cfg["context_window"].as_u64() {
            let remaining =
                window.saturating_sub(estimate(&json!(text)) + estimate(&json!(prompt)) + 1024);
            if remaining < 256 {
                (self.emit)(
                    json!({"type":"compaction_failed","error":"Not enough room for a summary"}),
                );
                return Ok(false);
            }
            cfg["max_output_tokens"] = json!(remaining.min(cap));
        }
        let req = provider::request(
            &cfg,
            prompt,
            &[provider::user(self.protocol, &text, &[])],
            &[],
            sid,
            self.gateway.is_chatgpt(),
        );
        self.check_budget()?;
        (self.emit)(json!({"type":"compaction_start","tokens_before":total}));
        self.inc("model_calls", 1);
        let response = self
            .gateway
            .call(&req, sid, self.cancel, &mut |_, _| {})
            .await
            .and_then(|mut data| {
                provider::clean(&mut data, self.gateway.key());
                provider::digest(self.protocol, &data)
            });
        // Even a failed summary call can race a user edit. Adopt the edited version
        // before any further request or save, and still charge for a discarded summary.
        let changed = self.adopt_transcript_edit();
        if let Ok(reply) = &response {
            self.usage(reply, true)?;
            if reply.refused {
                return Err(refusal());
            }
        }
        let changed = changed?;
        let summary = match response {
            Ok(reply)
                if !reply.incomplete && reply.calls.is_empty() && !reply.text.trim().is_empty() =>
            {
                reply.text
            }
            Err(e) if e.is::<Stopped>() || e.is::<PlanLimit>() => return Err(e),
            _ => {
                (self.emit)(json!({"type":"compaction_failed","error":"No usable summary"}));
                return Ok(false);
            }
        };
        if changed {
            (self.emit)(
                json!({"type":"compaction_failed","error":"Transcript changed; kept the edit"}),
            );
            return Ok(false);
        }
        let summary = format!(
            "{}{summary}{}",
            asset["prefix"].as_str().unwrap(),
            asset["suffix"].as_str().unwrap()
        );
        let mut replacement = vec![provider::user(self.protocol, &summary, &[])];
        replacement.extend_from_slice(&self.items[boundary..]);
        let after = estimate(&json!(replacement))
            + estimate(&json!(self.prompt))
            + estimate(&json!(self.specs));
        if after >= total {
            (self.emit)(json!({"type":"compaction_failed","error":"Would not reduce history"}));
            return Ok(false);
        }
        let folder = self.session.dir.join("log/outputs");
        fs::create_dir_all(&folder)?;
        let archive = folder.join(format!(
            "compaction-{}-{}.json",
            self.meta["turn"],
            random_hex::<4>()?
        ));
        atomic_json(&archive, &json!({"items":self.items}))?;
        self.backup
            .get_or_insert(std::mem::replace(&mut self.items, replacement));
        self.meta["transcript_edit_pending"] = json!(true);
        self.save()?;
        (self.emit)(
            json!({"type":"compaction","tokens_before":total,"estimated_tokens_after":after,"archive":archive}),
        );
        Ok(true)
    }
}

#[derive(Debug)]
struct TurnStop(&'static str, String);

impl std::fmt::Display for TurnStop {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.1)
    }
}
impl std::error::Error for TurnStop {}

fn refusal() -> anyhow::Error {
    TurnStop("stopped_refusal", "The model declined this request.".into()).into()
}

fn amount(value: &Value) -> Option<f64> {
    value.as_f64().filter(|n| n.is_finite() && *n >= 0.0)
}

fn check_budget(cfg: &Value, meta: &Value, prices: Option<&Value>) -> Result<()> {
    if cfg["max_cost_usd"].is_null() {
        return Ok(());
    }
    let limit = amount(&cfg["max_cost_usd"])
        .context("Invalid max_cost_usd; use a non-negative number or null")?;
    let spent = amount(&meta["cost_usd"]);
    // Do not admit one more request because of floating-point summation at the limit.
    if spent.is_some_and(|cost| cost >= limit || limit - cost <= limit * 1e-12) {
        bail!(TurnStop(
            "stopped_max_cost",
            format!("max_cost_usd={limit} reached")
        ));
    }
    if spent.is_none()
        || meta["cost_known"] == false
        || !prices.is_some_and(|rate| {
            call_cost(rate, 1, 0, 0, 1).is_some()
                && (rate["long"].is_null() || call_cost(&rate["long"], 1, 0, 0, 1).is_some())
        })
    {
        bail!(TurnStop("stopped_max_cost",
            "Cannot enforce max_cost_usd: unknown prior spend or model rates. Check pricing_per_token.".into()));
    }
    Ok(())
}

fn call_cost(prices: &Value, input: u64, cached: u64, written: u64, output: u64) -> Option<f64> {
    let long_above = prices["long_above"].as_u64().unwrap_or(272_000);
    let rate = if input > long_above && !prices["long"].is_null() {
        &prices["long"]
    } else {
        prices
    };
    let plain = amount(&rate["input"])?;
    let optional = |name: &str| match rate.get(name) {
        Some(value) => amount(value),
        None => Some(plain),
    };
    let cost = input.saturating_sub(cached).saturating_sub(written) as f64 * plain
        + cached as f64 * optional("cached_input")?
        + written as f64 * optional("cache_write")?
        + output as f64 * amount(&rate["output"])?;
    cost.is_finite().then_some(cost)
}

// Never serialize native history wholesale into a text request. Binary image
// data, opaque reasoning and signatures must not become prompt text.
fn summary_text(items: &[Value]) -> String {
    fn result(content: &Value) -> String {
        let text = provider::text(content);
        let mut chars = text.chars();
        let short: String = chars.by_ref().take(2_000).collect();
        if chars.next().is_some() {
            format!("[Tool result]: {short}\n[... truncated]")
        } else {
            format!("[Tool result]: {short}")
        }
    }
    fn call(tool: &Value, args: &Value) -> String {
        let name = tool["name"].as_str().unwrap_or_default();
        let args = match args {
            Value::String(s) => s.clone(),
            Value::Object(_) => args.to_string(),
            _ => "{}".into(),
        };
        format!("[Assistant tool call]: {name}({args})")
    }
    let mut lines = Vec::new();
    for item in items {
        match item["type"].as_str() {
            Some("reasoning") => continue,
            Some("function_call") => lines.push(call(item, &item["arguments"])),
            Some("function_call_output") => lines.push(result(&item["output"])),
            _ if item["role"] == "tool" => lines.push(result(&item["content"])),
            _ => {
                let text = provider::text(&item["content"]);
                if !text.is_empty() {
                    let role = item["role"].as_str().unwrap_or("user");
                    lines.push(format!("[{role}]: {text}"));
                }
                for block in crate::config::list(&item["content"]) {
                    match block["type"].as_str() {
                        Some("tool_use") => lines.push(call(block, &block["input"])),
                        Some("tool_result") => lines.push(result(&block["content"])),
                        _ => (),
                    }
                }
                for tool in crate::config::list(&item["tool_calls"]) {
                    let function = &tool["function"];
                    lines.push(call(function, &function["arguments"]));
                }
            }
        }
    }
    lines.join("\n\n")
}

fn group(n: u64) -> String {
    let raw = n.to_string();
    let mut out = String::new();
    for (i, c) in raw.chars().enumerate() {
        if i != 0 && (raw.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(c);
    }
    out
}

fn backoff(n: u32) -> Duration {
    Duration::from_millis(250 * 2u64.pow(n.min(5)))
}
pub(crate) fn estimate(value: &Value) -> u64 {
    fn chars(v: &Value) -> u64 {
        match v {
            Value::String(s) => s.chars().count() as u64,
            Value::Array(a) => a.iter().map(chars).sum(),
            Value::Object(m)
                if matches!(
                    m.get("type").and_then(Value::as_str),
                    Some("image" | "input_image" | "image_url")
                ) =>
            {
                4800
            }
            Value::Object(m) => m
                .iter()
                .filter(|(k, _)| {
                    !matches!(
                        k.as_str(),
                        "id" | "signature" | "encrypted_content" | "thought_signature"
                    )
                })
                .map(|(_, v)| chars(v))
                .sum(),
            _ => 0,
        }
    }
    chars(value).div_ceil(4)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn budget_fails_closed_and_recognizes_the_exact_boundary() {
        let cfg = json!({"max_cost_usd":0.5});
        let prices = json!({"input":0.1,"output":0.2});
        let spent = json!({"cost_usd":0.5,"cost_known":true});
        let available = json!({"cost_usd":0.4,"cost_known":true});
        for (meta, rates) in [
            (&spent, Some(&prices)),
            (&available, None),
            (&json!({"cost_usd":0,"cost_known":false}), Some(&prices)),
            (&available, Some(&json!({"input":0.1,"output":-1}))),
        ] {
            let error = check_budget(&cfg, meta, rates).unwrap_err();
            assert_eq!(
                error.downcast_ref::<TurnStop>().unwrap().0,
                "stopped_max_cost"
            );
        }
        let accumulated: f64 = std::iter::repeat_n(0.1, 10).sum();
        assert!(
            check_budget(
                &json!({"max_cost_usd":1.0}),
                &json!({"cost_usd":accumulated}),
                Some(&prices)
            )
            .is_err()
        );
        check_budget(&cfg, &available, Some(&prices)).unwrap();
        check_budget(&json!({}), &spent, None).unwrap();
    }

    #[test]
    fn usage_charges_cache_writes_and_switches_long_rates_for_whole_call() {
        let prices = json!({"input":2,"cached_input":1,"cache_write":3,"output":4,
            "long_above":10,"long":{"input":4,"cached_input":2,"output":8}});
        assert_eq!(call_cost(&prices, 10, 4, 2, 1), Some(22.0));
        assert_eq!(call_cost(&prices, 11, 4, 2, 1), Some(44.0));
    }

    #[test]
    fn summary_projects_only_text_and_bounds_tool_results_across_protocols() {
        let description = summary_text(&[
            json!({"role":"user","content":[{"type":"input_text","text":"read this"},
                {"type":"input_image","image_url":"private-base64"}]}),
            json!({"type":"reasoning","encrypted_content":"private-opaque","summary":"private-summary"}),
            json!({"type":"function_call","name":"read","arguments":"{}"}),
            json!({"type":"function_call_output","output":"𐀀".repeat(2200)}),
            json!({"role":"assistant","content":[{"type":"thinking","thinking":"private-thought"},
                {"type":"tool_use","name":"inspect","input":{"path":"demo"}}]}),
            json!({"role":"user","content":[{"type":"tool_result","content":[
                {"type":"image","source":{"data":"private-image"}},{"type":"text","text":"result-a"}]}]}),
            json!({"role":"assistant","reasoning_details":"private-details",
                "tool_calls":[{"function":{"name":"find","arguments":"{}"}}]}),
            json!({"role":"tool","content":"result-b"}),
        ]);
        assert!(!description.contains("private"));
        assert_eq!(description.matches('𐀀').count(), 2000);
        for expected in [
            "read this",
            "read({})",
            "truncated",
            "inspect(",
            "demo",
            "find({})",
            "result-a",
            "result-b",
        ] {
            assert!(description.contains(expected), "{expected}");
        }
    }
}
