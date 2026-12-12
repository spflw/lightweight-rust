#[cfg(windows)]
use crate::windows::OpenMode;
use std::collections::BTreeMap;
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufRead, Read, Write};
#[cfg(unix)]
use std::os::fd::AsRawFd;
#[cfg(unix)]
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context, Result, bail, ensure};
use serde_json::{Value, json};

use crate::config::{Home, str_at};
use crate::{Edition, hash, now, random_hex, read_json, timestamp};

mod switch;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Surface {
    Headless,
    Terminal,
    Backend,
}

impl Surface {
    pub(crate) fn interactive(self) -> bool {
        self != Self::Headless
    }
}

pub(crate) struct Session {
    pub(crate) dir: PathBuf,
    pub(crate) id: String,
}

#[derive(Clone)]
pub(crate) struct Summary {
    pub(crate) id: String,
    pub(crate) cwd: PathBuf,
    pub(crate) title: String,
    pub(crate) project: Option<PathBuf>,
    asked: f64,
    interactive: bool,
}

pub(crate) fn compose_prompt(mode: Edition, custom: Option<&str>, surface: Surface) -> String {
    let mut prompt = if mode == Edition::Lightweight {
        let base = custom.unwrap_or(include_str!("../assets/prompt_lightweight.md"));
        format!(
            "{}\n\n{}",
            base.trim_end(),
            include_str!("../assets/tools_lightweight.md")
        )
    } else {
        custom.unwrap_or(include_str!("../assets/prompt.md")).into()
    };
    if surface.interactive() {
        prompt.push_str(include_str!("../assets/interactive-note.txt"));
    }
    prompt
}

impl Session {
    pub(crate) fn create(
        home: &Home,
        project: Option<&Path>,
        mut cfg: Value,
        prompt: &str,
        surface: Surface,
    ) -> Result<Self> {
        let id = format!("{}-{}", timestamp(c"%Y%m%d-%H%M%S"), random_hex::<3>()?);
        let dir = home.path.join("sessions").join(&id);
        let cwd = match project {
            Some(cwd) => valid_folder(cwd)?,
            None => {
                let cwd = home.path.join("workspaces").join(&id);
                fs::create_dir_all(&cwd)?;
                cwd
            }
        };
        let trusted = project.is_some() && trust(home, &cwd)?;
        cfg["workdir"] = json!(cwd);
        cfg["project_instructions"] = json!(trusted);
        fs::create_dir_all(dir.parent().unwrap())?;
        fs::create_dir(&dir)?;
        let populate = || -> Result<()> {
            atomic_json(&dir.join("config.json"), &cfg)?;
            atomic_write(&dir.join("prompt.md"), prompt.as_bytes())?;
            // Publish session metadata last so discovery never returns a half-created session.
            atomic_json(
                &dir.join("session.json"),
                &json!({"id":id,"cwd":cwd,
                "project":project.map(|_| &cwd), "created":timestamp(c"%Y-%m-%dT%H:%M:%S%z"),
                "interactive":surface.interactive(),"mode":cfg["harness_mode"]}),
            )?;
            Ok(())
        };
        if let Err(err) = populate() {
            let _ = fs::remove_dir_all(&dir);
            return Err(err);
        }
        Ok(Self { dir, id })
    }

    pub(crate) fn branch(&self, home: &Home) -> Result<Self> {
        let _lock = self.lock()?;
        let id = format!("{}-{}", timestamp(c"%Y%m%d-%H%M%S"), random_hex::<3>()?);
        let dir = home.path.join("sessions").join(&id);
        fs::create_dir(&dir)?;
        let branch = Self { dir, id };
        let copy = || -> Result<()> {
            let mut info = read_json(&self.dir.join("session.json"))?;
            let mut meta =
                read_json(&self.dir.join(".state/meta.json")).unwrap_or_else(|_| json!({}));
            ensure!(
                info.is_object() && meta.is_object(),
                "Invalid session metadata"
            );
            for name in [
                "config.json",
                "prompt.md",
                "task.md",
                "messages.json",
                "images",
                "log",
                "snapshots.json",
            ] {
                let source = self.dir.join(name);
                if source.try_exists()? {
                    copy_session_entry(&source, &branch.dir.join(name))?;
                }
            }
            fs::create_dir(branch.dir.join(".state"))?;
            meta["status"] = json!("idle");
            meta["finish_summary"] = Value::Null;
            meta["session_id"] = json!(random_hex::<16>()?);
            meta["transcript_edit_pending"] = json!(false);
            branch.save_items(&self.items()?, &mut meta)?;
            atomic_json(&branch.dir.join(".state/meta.json"), &meta)?;
            let title = str_at(&info, "title")
                .map(str::to_owned)
                .or_else(|| {
                    self.history()
                        .ok()?
                        .into_iter()
                        .find(|(role, _)| role == "user")
                        .and_then(|(_, text)| conversation_title(&text))
                })
                .unwrap_or_else(|| "Untitled".into());
            info["title"] = json!(if title.ends_with("(branch)") {
                title
            } else {
                format!("{title} (branch)")
            });
            info["id"] = json!(branch.id);
            info["created"] = json!(timestamp(c"%Y-%m-%dT%H:%M:%S%z"));
            atomic_json(&branch.dir.join("session.json"), &info)
        };
        if let Err(err) = copy() {
            let _ = fs::remove_dir_all(&branch.dir);
            return Err(err);
        }
        Ok(branch)
    }

    pub(crate) fn remove(&self, home: &Home) -> Result<()> {
        let _lock = self.lock()?;
        fs::remove_dir_all(&self.dir)?;
        let trace = home.path.join("trace").join(&self.id);
        if trace.try_exists()? {
            fs::remove_dir_all(trace)?;
        }
        Ok(())
    }

    pub(crate) fn rename(&self, title: &str) -> Result<()> {
        let _lock = self.lock()?;
        let path = self.dir.join("session.json");
        let mut metadata = read_json(&path)?;
        ensure!(metadata.is_object(), "Invalid session metadata");
        metadata["title"] = json!(title.chars().take(160).collect::<String>());
        atomic_json(&path, &metadata)
    }

    pub(crate) fn set_terminal_model(&self, home: &Home, model: &str) -> Result<()> {
        let _lock = self.lock()?;
        ensure!(crate::config::model_ok(model), "Invalid model ID");
        let mut cfg = self.config_for(home.edition)?;
        if cfg["model"] != model {
            cfg["model"] = json!(model);
            cfg["context_window"] = Value::Null;
            crate::config::set_window(home, &mut cfg);
            atomic_json(&self.dir.join("config.json"), &cfg)?;
        }
        Ok(())
    }

    pub(crate) fn switch_connection(
        &self,
        home: &Home,
        expected: &Value,
        candidate: &Value,
        text_only: bool,
    ) -> Result<()> {
        let _lock = self.lock()?;
        let old = self.config_for(home.edition)?;
        ensure!(
            switch::same_route(&old, expected),
            "The current chat's provider changed. Reopen /models."
        );
        let changed_wire = crate::config::kind(&old) != crate::config::kind(candidate);
        ensure!(
            text_only == changed_wire,
            "The history transfer format changed. Reopen /models."
        );
        ensure!(
            str_at(candidate, "model").is_some(),
            "Choose a model before switching this chat"
        );
        let mut saved = old.clone();
        let on_plan = crate::auth::plan_signs(home, &old);
        for field in [
            "provider",
            "api_base",
            "connection_id",
            "api_key_env",
            "auth",
            "model",
            "reasoning_effort",
            "context_window",
            "request_extra",
            "service_tier",
            "max_output_tokens",
            "send_reasoning",
            "model_options",
            "model_defaults",
            "gateway",
        ] {
            let map = saved
                .as_object_mut()
                .expect("validated session configuration");
            if let Some(value) = candidate.get(field) {
                map.insert(field.into(), value.clone());
            } else {
                map.remove(field);
            }
        }
        if changed_wire {
            // Pricing for the old model must not masquerade as the new model's rates.
            saved["pricing_per_token"] = candidate["pricing_per_token"].clone();
        }
        crate::config::validate(&saved)?;
        if changed_wire {
            return switch::transfer_text(self, home, &old, &saved);
        }
        if !on_plan && crate::auth::plan_signs(home, &saved) {
            let last = read_json(&self.dir.join(".state/meta.json"))
                .ok()
                .and_then(|m| m["last_context_tokens"].as_u64())
                .unwrap_or_default();
            let history = Value::Array(self.items()?);
            let input = crate::engine::estimate(&history);
            ensure!(
                last.max(input) < crate::config::compaction_threshold(&saved),
                "This chat is at the context threshold for ChatGPT Plan. Use /new or shorten this chat before switching."
            );
        }
        atomic_json(&self.dir.join("config.json"), &saved)
    }

    pub(crate) fn config(&self) -> Result<Value> {
        let _recovery = self.finish_interrupted_switch()?;
        let cfg = read_json(&self.dir.join("config.json"))?;
        ensure!(
            cfg.is_object() && cfg.get("api_key").is_none(),
            "Invalid session config"
        );
        Ok(cfg)
    }

    pub(crate) fn config_for(&self, edition: Edition) -> Result<Value> {
        let cfg = self.config()?;
        ensure!(
            cfg.get("harness_mode")
                .is_none_or(|mode| matches!(mode.as_str(), Some("darkmode" | "lightweight"))),
            "Unknown session mode"
        );
        let mode = Edition::from_config(&cfg["harness_mode"]);
        ensure!(
            mode == edition,
            "This is a {} session. Open it in {}, or start a new {} session.",
            mode.name(),
            mode.name(),
            edition.name()
        );
        Ok(cfg)
    }

    pub(crate) fn working_dir(&self, cfg: &Value) -> Result<PathBuf> {
        let saved = if let Some(cwd) = str_at(cfg, "workdir") {
            PathBuf::from(cwd)
        } else {
            read_json(&self.dir.join("session.json"))?["cwd"]
                .as_str()
                .context("No saved workdir")?
                .into()
        };
        valid_folder(&saved)
    }

    pub(crate) fn lock(&self) -> Result<FileLock> {
        fs::create_dir_all(self.dir.join(".state"))?;
        let lock = lock_file(&self.dir.join(".state/session.lock"), true)?;
        switch::recover(self)?;
        Ok(lock)
    }

    fn finish_interrupted_switch(&self) -> Result<Option<FileLock>> {
        if switch::pending(self).try_exists()? {
            Some(self.lock()).transpose()
        } else {
            Ok(None)
        }
    }

    pub(crate) fn items(&self) -> Result<Vec<Value>> {
        let _recovery = self.finish_interrupted_switch()?;
        let path = self.dir.join("transcript.json");
        if !path.try_exists()? {
            // Let the same recovery path as a malformed transcript restore the backup.
            ensure!(
                !self
                    .dir
                    .join(".state/transcript.last_good.json")
                    .try_exists()?,
                "Missing transcript; a backup exists"
            );
            return Ok(vec![]);
        }
        load_items(&path)
    }

    pub(crate) fn last_good_items(&self) -> Result<Vec<Value>> {
        let _recovery = self.finish_interrupted_switch()?;
        load_items(&self.dir.join(".state/transcript.last_good.json"))
    }

    pub(crate) fn save_items(&self, items: &[Value], meta: &mut Value) -> Result<()> {
        ensure!(
            !switch::pending(self).try_exists()?,
            "A provider transition is still being recovered"
        );
        let data = json_bytes(&json!({"items":items}))?;
        atomic_write(&self.dir.join("transcript.json"), &data)?;
        if meta["transcript_edit_pending"] != true {
            atomic_write(&self.dir.join(".state/transcript.last_good.json"), &data)?;
        }
        meta["transcript_sha"] = json!(hash(&data));
        Ok(())
    }

    pub(crate) fn journal(&self, turn: &Value, kind: &str, fields: Value) -> Result<()> {
        let path = self.dir.join("log/journal.jsonl");
        fs::create_dir_all(path.parent().unwrap())?;
        let mut file = OpenOptions::new()
            .append(true)
            .create(true)
            .mode(0o600)
            .open(path)?;
        let mut record = json!({"ts":now(),"turn":turn,"kind":kind});
        record
            .as_object_mut()
            .unwrap()
            .extend(fields.as_object().cloned().unwrap_or_default());
        let mut bytes = serde_json::to_vec(&record)?;
        bytes.push(b'\n');
        file.write_all(&bytes)?;
        Ok(())
    }

    /// One record per nonqueued prompt. Python aligns records to the *end* of
    /// the journal; omitting an entry would attach an earlier Git restore point
    /// to this message. Rust undo patches are not Python snapshot commits.
    pub(crate) fn record_message(&self, text: &str, at: usize) -> Result<()> {
        let path = self.dir.join("messages.json");
        let mut records = if path.try_exists()? {
            read_json(&path)?
        } else {
            json!([])
        };
        let rows = records
            .as_array_mut()
            .context("Invalid messages.json: expected a list")?;
        rows.push(json!({"items":at, "commit":null, "time":now(),
            "text":text.chars().take(4000).collect::<String>()}));
        // Invalidate even for headless/backend turns that won't create a checkpoint.
        match fs::remove_file(self.dir.join(".state/undo.json")) {
            Ok(()) => (),
            Err(err) if err.kind() == io::ErrorKind::NotFound => (),
            Err(err) => return Err(err.into()),
        }
        atomic_json(&path, &records)
    }

    /// Replay rewinds before projecting the journal to text, ACP events or titles.
    pub(crate) fn history_events(&self) -> Result<Vec<Value>> {
        let path = self.dir.join("log/journal.jsonl");
        if !path.try_exists()? {
            return Ok(vec![]);
        }
        let mut events = Vec::new();
        let mut starts = Vec::new();
        for line in io::BufReader::new(File::open(path)?).lines() {
            let Ok(row) = serde_json::from_str::<Value>(&line?) else {
                continue;
            };
            match str_at(&row, "kind") {
                Some("rewind") => {
                    let keep = row["users"].as_u64().unwrap_or_default() as usize;
                    if let Some(&cut) = starts.get(keep) {
                        events.truncate(cut);
                        starts.truncate(keep);
                    }
                    // A rewind to zero is authoritative even when the stale
                    // transcript still contains the original conversation.
                    events.push(row);
                }
                Some("user") if row["queued"] != true && row["context_only"] != true => {
                    starts.push(events.len());
                    events.push(row);
                }
                _ => events.push(row),
            }
        }
        Ok(events)
    }

    pub(crate) fn history(&self) -> Result<Vec<(String, String)>> {
        let events = self.history_events()?;
        let mut history = Vec::new();
        let mut rewound = false;
        for row in events {
            let kind = str_at(&row, "kind").unwrap_or_default();
            if kind == "rewind" {
                rewound = true;
            }
            if matches!(kind, "user" | "assistant")
                && row["context_only"] != true
                && let Some(text) = str_at(&row, "text")
            {
                let text = if kind == "user" {
                    user_text(text)
                } else {
                    text
                };
                if !text.trim().is_empty() {
                    history.push((kind.to_owned(), text.to_owned()));
                }
            }
        }
        if !history.is_empty() || rewound {
            return Ok(history);
        }
        Ok(self
            .items()?
            .iter()
            .filter_map(|row| {
                let role = str_at(row, "role")?;
                let text = if role == "user" {
                    transcript_user_text(&row["content"])
                } else {
                    crate::provider::text(&row["content"])
                };
                (matches!(role, "user" | "assistant")
                    && !text.trim().is_empty()
                    && !text.starts_with("[harness]"))
                .then(|| (role.to_owned(), text))
            })
            .collect())
    }
}

pub(crate) fn user_text(text: &str) -> &str {
    if text.starts_with("<context>") {
        text.split_once("</context>")
            .map_or("", |(_, after)| after.trim())
    } else {
        text
    }
}

fn transcript_user_text(content: &Value) -> String {
    if let Some(text) = content.as_str() {
        return user_text(text).to_owned();
    }
    let text: String = crate::config::list(content)
        .iter()
        .filter_map(|part| part["text"].as_str())
        .collect();
    user_text(&text).to_owned()
}

fn copy_session_entry(source: &Path, destination: &Path) -> Result<()> {
    let metadata = fs::symlink_metadata(source)?;
    if metadata.is_dir() {
        fs::create_dir(destination)?;
        for entry in source.read_dir()? {
            let entry = entry?;
            copy_session_entry(&entry.path(), &destination.join(entry.file_name()))?;
        }
    } else if metadata.is_file() {
        fs::copy(source, destination)?;
    }
    Ok(())
}

fn load_items(path: &Path) -> Result<Vec<Value>> {
    parse_items(&fs::read(path)?)
}

pub(crate) fn parse_items(raw: &[u8]) -> Result<Vec<Value>> {
    let mut value: Value = serde_json::from_slice(raw)?;
    let raw = if value.is_array() {
        value.as_array_mut()
    } else {
        value["items"].as_array_mut()
    };
    let items = raw
        .map(std::mem::take)
        .context("The transcript must contain an items array")?;
    ensure!(
        items.iter().all(Value::is_object),
        "Transcript items must be objects"
    );
    Ok(items)
}

pub(crate) fn valid_folder(path: &Path) -> Result<PathBuf> {
    let path = path
        .canonicalize()
        .with_context(|| format!("Cannot open folder {}", path.display()))?;
    ensure!(path.is_dir(), "Not a folder: {}", path.display());
    Ok(path)
}

pub(crate) fn conversation_title(text: &str) -> Option<String> {
    let line = text.lines().find(|line| !line.trim().is_empty())?;
    let line = line.trim();
    if line.chars().count() <= 80 {
        return Some(line.to_owned());
    }
    let cut: String = line.chars().take(79).collect();
    let cut = cut
        .rsplit_once(' ')
        .map(|(before, _)| before)
        .filter(|s| s.chars().count() > 40)
        .unwrap_or(&cut);
    Some(format!(
        "{}…",
        cut.trim_end_matches([' ', ',', ';', ':', '-'])
    ))
}

fn session_dirs(home: &Home) -> Result<Vec<Session>> {
    let root = home.path.join("sessions");
    if !root.try_exists()? {
        return Ok(vec![]);
    }
    let mut sessions = Vec::new();
    for entry in root.read_dir()? {
        let entry = entry?;
        if !entry.file_type()?.is_dir() {
            continue;
        }
        let Ok(id) = entry.file_name().into_string() else {
            continue;
        };
        if id.len() == 22
            && id.bytes().all(|b| b.is_ascii_hexdigit() || b == b'-')
            && entry.path().join("session.json").is_file()
        {
            sessions.push(Session {
                id,
                dir: entry.path(),
            });
        }
    }
    Ok(sessions)
}

fn summary(home: &Home, session: Session) -> Option<Summary> {
    let dir = &session.dir;
    let info = read_json(&dir.join("session.json")).ok()?;
    let cwd = PathBuf::from(str_at(&info, "cwd")?);
    let cfg = session.config_for(home.edition).ok()?;
    let project = match info.get("project") {
        None => Some(cwd.clone()),
        Some(p) => p.as_str().map(PathBuf::from),
    };
    let messages = read_json(&dir.join("messages.json")).ok();
    let last = messages
        .as_ref()
        .and_then(Value::as_array)
        .and_then(|v| v.last());
    let meta = dir.join(".state/meta.json");
    if last.is_none() && !read_json(&meta).is_ok_and(|v| v["turn"].as_u64().unwrap_or_default() > 0)
    {
        return None;
    }
    let asked = last
        .and_then(|m| m["time"].as_f64())
        .filter(|t| *t > 0.0)
        .unwrap_or_else(|| {
            // Older Rust sessions have no messages.json; avoid sorting by ID.
            fs::metadata(&meta)
                .or_else(|_| fs::metadata(dir.join("session.json")))
                .ok()
                .and_then(|m| m.modified().ok())
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .map_or(0.0, |d| d.as_secs_f64())
        });
    let title = str_at(&info, "title")
        .map(str::to_owned)
        .or_else(|| {
            let task = fs::read_to_string(dir.join("task.md")).ok()?;
            conversation_title(user_text(&task))
        })
        .or_else(|| {
            let items = session.items().ok()?;
            let first = items.iter().find(|row| row["role"] == "user")?;
            conversation_title(&transcript_user_text(&first["content"]))
        })
        .unwrap_or_default();
    // Never auto-continue in a different folder if old metadata has drifted.
    let cwd = str_at(&cfg, "workdir").map(PathBuf::from).unwrap_or(cwd);
    Some(Summary {
        id: session.id,
        cwd,
        title,
        project,
        asked,
        interactive: info["interactive"] == true,
    })
}

pub(crate) fn summaries(home: &Home) -> Result<Vec<Summary>> {
    let mut rows: Vec<_> = session_dirs(home)?
        .into_iter()
        .filter_map(|s| summary(home, s))
        .collect();
    rows.sort_by(|a, b| b.asked.total_cmp(&a.asked).then_with(|| b.id.cmp(&a.id)));
    Ok(rows)
}

pub(crate) fn for_cwd(home: &Home, cwd: &Path, interactive_only: bool) -> Result<Vec<Summary>> {
    Ok(summaries(home)?
        .into_iter()
        .filter(|s| s.cwd == cwd && (!interactive_only || s.interactive))
        .collect())
}

pub(crate) fn latest(home: &Home, cwd: &Path, interactive_only: bool) -> Result<Option<Session>> {
    Ok(for_cwd(home, cwd, interactive_only)?
        .into_iter()
        .next()
        .map(|row| Session {
            dir: home.path.join("sessions").join(&row.id),
            id: row.id,
        }))
}

pub(crate) fn select(home: &Home, cwd: &Path, prefix: Option<&str>) -> Result<Option<Session>> {
    let Some(prefix) = prefix.filter(|s| !s.is_empty()) else {
        return latest(home, cwd, true);
    };
    // Explicit IDs may refer to a newly created ACP session, even before a
    // first prompt. Enforce edition isolation before export or deletion too.
    let mut matches = session_dirs(home)?
        .into_iter()
        .filter(|s| s.id.starts_with(prefix));
    let session = matches
        .next()
        .with_context(|| format!("No session matches {prefix:?}"))?;
    ensure!(
        matches.next().is_none(),
        "Session prefix is ambiguous: {prefix:?}"
    );
    session.config_for(home.edition)?;
    Ok(Some(session))
}

pub(crate) fn atomic_write(path: &Path, bytes: &[u8]) -> Result<()> {
    let mut tmp = tempfile::NamedTempFile::new_in(path.parent().context("Path has no parent")?)?;
    #[cfg(windows)]
    crate::windows::private(tmp.path())?;
    tmp.write_all(bytes)?;
    tmp.as_file().sync_all()?;
    tmp.persist(path).map_err(|e| e.error)?;
    Ok(())
}

fn json_bytes(value: &Value) -> Result<Vec<u8>> {
    let mut bytes = serde_json::to_vec_pretty(value)?;
    bytes.push(b'\n');
    Ok(bytes)
}

pub(crate) fn atomic_json(path: &Path, value: &Value) -> Result<()> {
    atomic_write(path, &json_bytes(value)?)
}

pub(crate) struct FileLock(File);

impl Drop for FileLock {
    fn drop(&mut self) {
        // Closing alone can retain a lock in a concurrently forked child until it execs.
        let _ = self.0.unlock();
    }
}

pub(crate) fn lock_file(path: &Path, nonblocking: bool) -> Result<FileLock> {
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .open(path)?;
    #[cfg(windows)]
    if nonblocking {
        match file.try_lock() {
            Ok(()) => (),
            Err(std::fs::TryLockError::WouldBlock) => bail!("This session is already busy"),
            Err(std::fs::TryLockError::Error(err)) => return Err(err.into()),
        }
    } else {
        file.lock()?;
    }
    #[cfg(unix)]
    let flags = libc::LOCK_EX | if nonblocking { libc::LOCK_NB } else { 0 };
    #[cfg(unix)]
    if unsafe { libc::flock(file.as_raw_fd(), flags) } != 0 {
        let err = io::Error::last_os_error();
        if err.kind() == io::ErrorKind::WouldBlock {
            bail!("This session is already busy");
        }
        return Err(err.into());
    }
    Ok(FileLock(file))
}

pub(crate) fn git_root(cwd: &Path) -> Option<PathBuf> {
    let out = Command::new("git")
        .args(["-c", "core.fsmonitor=false", "rev-parse", "--show-toplevel"])
        .current_dir(cwd)
        .output()
        .ok()?;
    out.status
        .success()
        .then(|| PathBuf::from(String::from_utf8_lossy(&out.stdout).trim()))
}

pub(crate) fn trust(home: &Home, cwd: &Path) -> Result<bool> {
    Ok(project_trust(home, cwd)?.unwrap_or(false))
}

pub(crate) fn project_trust(home: &Home, cwd: &Path) -> Result<Option<bool>> {
    let path = home.path.join("config.json");
    if !path.try_exists()? {
        return Ok(None);
    }
    let key = git_root(cwd).unwrap_or_else(|| cwd.into());
    Ok(
        match read_json(&path)?["projects"][key.to_string_lossy().as_ref()].as_str() {
            Some("trusted") => Some(true),
            Some("untrusted") => Some(false),
            _ => None,
        },
    )
}

pub(crate) fn set_preference(home: &Home, key: &str, value: Value) -> Result<()> {
    update_settings(home, |cfg| {
        cfg.insert(key.into(), value);
        Ok(())
    })
}

pub(crate) fn update_settings(
    home: &Home,
    update: impl FnOnce(&mut serde_json::Map<String, Value>) -> Result<()>,
) -> Result<()> {
    let _lock = lock_file(&home.path.join("config.lock"), false)?;
    let path = home.path.join("config.json");
    let mut cfg = if path.try_exists()? {
        read_json(&path)?
    } else {
        json!({})
    };
    update(
        cfg.as_object_mut()
            .context("config.json must contain a JSON object")?,
    )?;
    atomic_json(&path, &cfg)
}

pub(crate) fn set_trust(home: &Home, cwd: &Path, trusted: bool) -> Result<()> {
    let _lock = lock_file(&home.path.join("config.lock"), false)?;
    let path = home.path.join("config.json");
    let mut config = if path.try_exists()? {
        read_json(&path)?
    } else {
        json!({})
    };
    ensure!(config.is_object(), "config.json must contain a JSON object");
    if config["projects"].is_null() {
        config["projects"] = json!({});
    }
    let projects = config["projects"]
        .as_object_mut()
        .context("projects must contain an object")?;
    let key = git_root(cwd).unwrap_or_else(|| cwd.into());
    projects.insert(
        key.to_string_lossy().into(),
        json!(if trusted { "trusted" } else { "untrusted" }),
    );
    atomic_json(&path, &config)
}

struct Skill {
    path: PathBuf,
    description: String,
    listed: bool,
}

// Only parse the descriptive front matter, never send a skill body at startup.
fn skill_fields(raw: &str) -> BTreeMap<String, String> {
    let mut fields = BTreeMap::<String, String>::new();
    let mut lines = raw.lines();
    if lines.next().map(str::trim) != Some("---") {
        return fields;
    }
    let mut key = String::new();
    for line in lines {
        if line.trim() == "---" {
            break;
        }
        if line.starts_with([' ', '\t'])
            && let Some(field) = fields.get_mut(&key)
        {
            field.push(' ');
            field.push_str(line.trim());
            continue;
        }
        let Some((name, value)) = line.split_once(':') else {
            continue;
        };
        key = name.trim().to_owned();
        if matches!(
            key.as_str(),
            "name" | "description" | "disable-model-invocation"
        ) {
            let value = match value.trim() {
                "|" | "|-" | ">" | ">-" => "",
                other => other.trim_matches(['"', '\'']),
            };
            fields.insert(key.clone(), value.to_owned());
        }
    }
    fields
}

fn skills(home: &Home, cwd: &Path, root: Option<&Path>, trusted: bool) -> BTreeMap<String, Skill> {
    let mut dirs = vec![home.path.join("skills")];
    if trusted {
        for base in root.filter(|path| *path != cwd).into_iter().chain([cwd]) {
            dirs.push(base.join(".agents/skills"));
            dirs.push(base.join(".freehand/skills"));
        }
    }
    let mut found = BTreeMap::new();
    for dir in dirs {
        let Ok(entries) = dir.read_dir() else {
            continue;
        };
        let mut paths: Vec<_> = entries.flatten().map(|entry| entry.path()).collect();
        paths.sort();
        for folder in paths {
            let path = folder.join("SKILL.md");
            if !path.is_file() {
                continue;
            }
            let mut prefix = Vec::new();
            if File::open(&path)
                .and_then(|f| f.take(32_000).read_to_end(&mut prefix))
                .is_err()
            {
                continue;
            }
            let text: String = String::from_utf8_lossy(&prefix)
                .chars()
                .take(8000)
                .collect();
            let fields = skill_fields(&text);
            let name = fields
                .get("name")
                .map(|s| s.trim())
                .filter(|n| !n.is_empty())
                .map(str::to_owned)
                .unwrap_or_else(|| {
                    folder
                        .file_name()
                        .unwrap_or_default()
                        .to_string_lossy()
                        .into_owned()
                });
            let description = fields
                .get("description")
                .map(|s| s.split_whitespace().collect::<Vec<_>>().join(" "))
                .unwrap_or_default();
            let listed = !fields.get("disable-model-invocation").is_some_and(|s| {
                matches!(s.trim().to_ascii_lowercase().as_str(), "true" | "yes" | "1")
            });
            found.insert(
                name,
                Skill {
                    path,
                    description: description.chars().take(500).collect(),
                    listed,
                },
            );
        }
    }
    found
}

pub(crate) fn skill_path(home: &Home, cwd: &Path, trusted: bool, name: &str) -> Option<PathBuf> {
    skills(home, cwd, git_root(cwd).as_deref(), trusted)
        .into_iter()
        .find(|(key, _)| key.eq_ignore_ascii_case(name))
        .map(|(_, skill)| skill.path)
}

fn append_mcp(out: &mut String, home: &Home) {
    let Ok(config) = read_json(&home.path.join("config.json")) else {
        return;
    };
    let Some(servers) = config["mcp_servers"].as_object() else {
        return;
    };
    let names: Vec<_> = servers
        .iter()
        .filter_map(|(name, spec)| {
            (name.len() <= 128
                && name
                    .as_bytes()
                    .first()
                    .is_some_and(u8::is_ascii_alphanumeric)
                && name
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"_.-".contains(&b))
                && (str_at(spec, "command").is_some() || str_at(spec, "url").is_some()))
            .then_some(name)
        })
        .collect();
    if names.is_empty() {
        return;
    }
    let Ok(exe) = std::env::current_exe() else {
        return;
    };
    let command = format!("'{}' mcp", exe.to_string_lossy().replace('\'', "'\\''"));
    out.push_str(&format!("<mcp_servers>\nMCP servers the person has set up, reached from bash: `{command} tools <server>` lists a server's tools, `{command} tools <server> <tool>` shows one with its input schema, and `{command} call <server> <tool> '<JSON arguments>'` calls it.\n"));
    for name in names {
        out.push_str(&format!("- {name}\n"));
    }
    out.push_str("</mcp_servers>\n");
}

pub(crate) fn context(home: &Home, cwd: &Path, cfg: &Value) -> String {
    let shell = std::env::var_os("SHELL")
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "sh".into());
    let shell = Path::new(&shell)
        .file_name()
        .unwrap_or_default()
        .to_string_lossy();
    let operating_system = if cfg!(target_os = "macos") {
        ("macOS", "sw_vers", "-productVersion")
    } else {
        ("Linux", "uname", "-r")
    };
    let version = Command::new(operating_system.1)
        .arg(operating_system.2)
        .output()
        .ok()
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_owned())
        .unwrap_or_default();
    let arch = if cfg!(all(target_os = "macos", target_arch = "aarch64")) {
        "arm64"
    } else {
        std::env::consts::ARCH
    };
    let date = timestamp(c"%Y-%m-%d");
    let root = git_root(cwd);
    let repo = root
        .as_ref()
        .map(|root| format!("\ngit repository: {}", root.display()))
        .unwrap_or_default();
    let os = operating_system.0;
    let mut out = format!(
        "<context>\n<environment>\ncwd: {}\nos: {os} {version} ({arch})\nshell: {shell} \
        (commands run in bash -lc)\ndate: {date}{repo}\n</environment>\n",
        cwd.display()
    );
    fn append(out: &mut String, path: &Path, tag: &str) {
        if path.is_file()
            && let Ok(raw) = fs::read(path)
        {
            let text = String::from_utf8_lossy(&raw);
            let display = path.display();
            let bounded = if let Some((end, _)) = text.char_indices().nth(40_000) {
                format!("{}\n…[truncated; full file: {display}]", &text[..end])
            } else {
                text.into_owned()
            };
            out.push_str(&format!(
                "<{tag} path=\"{display}\">\n{}\n</{tag}>\n",
                bounded.trim()
            ));
        }
    }
    append(&mut out, &home.path.join("AGENTS.md"), "user_instructions");
    if cfg["project_instructions"] == true {
        let root = root.as_deref().unwrap_or(cwd);
        let dirs: Vec<_> = cwd
            .ancestors()
            .take_while(|dir| dir.starts_with(root))
            .collect();
        for dir in dirs.into_iter().rev() {
            if let Some(path) = ["AGENTS.md", "CLAUDE.md"]
                .into_iter()
                .map(|f| dir.join(f))
                .find(|p| p.is_file())
            {
                append(&mut out, &path, "project_instructions");
            }
        }
    }
    let mut listed = skills(
        home,
        cwd,
        root.as_deref(),
        cfg["project_instructions"] == true,
    )
    .into_iter()
    .filter(|(_, s)| s.listed)
    .peekable();
    if listed.peek().is_some() {
        out.push_str("<skills>\nInstructions the person keeps for particular kinds of task, one file each. Read a file when your task matches its description.\n");
        for (name, skill) in listed {
            out.push_str(&format!(
                "- {name}: {} ({})\n",
                skill.description,
                skill.path.display()
            ));
        }
        out.push_str("</skills>\n");
    }
    append_mcp(&mut out, home);
    out.push_str("</context>\n\n");
    out
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[test]
    fn closing_lock_guard_releases_even_with_an_inherited_fd() -> Result<()> {
        let root = tempfile::tempdir()?;
        let path = root.path().join("session.lock");
        let first = lock_file(&path, true)?;
        let inherited = first.0.try_clone()?;
        assert!(lock_file(&path, true).is_err());
        drop(first);

        let second = lock_file(&path, true)?;
        drop(inherited);
        assert!(lock_file(&path, true).is_err());
        drop(second);
        let _third = lock_file(&path, true)?;
        Ok(())
    }

    #[test]
    fn refuses_large_context_when_switching_to_chatgpt_plan() -> Result<()> {
        let root = tempfile::tempdir()?;
        let home = Home::at(Edition::Darkmode, root.path())?;
        let cfg = json!({"harness_mode":"darkmode","provider":"openai-responses","auth":"api_key"});
        let session = Session::create(&home, None, cfg.clone(), "", Surface::Backend)?;
        fs::create_dir_all(session.dir.join(".state"))?;
        atomic_json(
            &session.dir.join(".state/meta.json"),
            &json!({"last_context_tokens":531960}),
        )?;
        let target = json!({"provider":"openai-responses","auth":"chatgpt","context_window":500000,"model":"gpt-6.1-sol"});
        assert!(
            session
                .switch_connection(&home, &cfg, &target, false)
                .unwrap_err()
                .to_string()
                .contains("context threshold")
        );
        assert_eq!(session.config()?["auth"], cfg["auth"]);
        Ok(())
    }

    #[test]
    fn replay_applies_rewind_before_text_and_tool_projection() -> Result<()> {
        let root = tempfile::tempdir()?;
        let home = Home::at(Edition::Darkmode, root.path())?;
        let session = Session::create(&home, None, json!({}), "", Surface::Backend)?;
        atomic_json(
            &session.dir.join("transcript.json"),
            &json!([{"role":"user","content":"stale"}]),
        )?;
        for (kind, fields) in [
            ("user", json!({"text":"context","context_only":true})),
            ("user", json!({"text":"A"})),
            ("user", json!({"text":"queued A","queued":true})),
            ("assistant", json!({"text":"first"})),
            ("user", json!({"text":"B"})),
            ("tool_call", json!({"tool":"bash"})),
            ("assistant", json!({"text":"second"})),
            ("rewind", json!({"users":1})),
            ("user", json!({"text":"C"})),
        ] {
            session.journal(&json!(1), kind, fields)?;
        }
        let history = session.history()?;
        assert_eq!(
            history
                .iter()
                .map(|(_, text)| text.as_str())
                .collect::<Vec<_>>(),
            ["A", "queued A", "first", "C"]
        );
        assert!(
            !session
                .history_events()?
                .iter()
                .any(|e| e["kind"] == "tool_call")
        );
        session.journal(&json!(2), "rewind", json!({"users":0}))?;
        assert!(session.history()?.is_empty());
        assert_eq!(
            user_text("<context>x</context>pasted </context> marker"),
            "pasted </context> marker"
        );
        assert_eq!(user_text("<context>incomplete"), "");
        Ok(())
    }

    #[test]
    fn latest_requires_matching_folder_edition_activity_and_surface() -> Result<()> {
        let root = tempfile::tempdir()?;
        let home = Home::at(Edition::Darkmode, root.path())?;
        let cwd = home.path.join("sub");
        fs::create_dir(&cwd)?;
        let create = |path: &Path, mode: &str, surface, asked| -> Result<Session> {
            let session =
                Session::create(&home, Some(path), json!({"harness_mode":mode}), "", surface)?;
            if asked > 0 {
                atomic_json(&session.dir.join("messages.json"), &json!([{"time":asked}]))?;
            }
            Ok(session)
        };
        let latest_user = create(&cwd, "darkmode", Surface::Terminal, 30)?;
        create(&cwd, "darkmode", Surface::Terminal, 10)?;
        create(&cwd, "darkmode", Surface::Terminal, 0)?;
        create(&home.path, "darkmode", Surface::Terminal, 90)?;
        let other = create(&cwd, "lightweight", Surface::Terminal, 80)?;
        let task = create(&cwd, "darkmode", Surface::Headless, 40)?;
        assert_eq!(latest(&home, &cwd, true)?.unwrap().id, latest_user.id);
        assert_eq!(latest(&home, &cwd, false)?.unwrap().id, task.id);
        assert_eq!(for_cwd(&home, &cwd, true)?.len(), 2);
        let err = select(&home, &cwd, Some(&other.id)).err().unwrap();
        assert!(err.to_string().contains("This is a lightweight session"));
        Ok(())
    }

    #[test]
    fn python_title_and_mixed_turn_records_survive_branching_and_backup_recovery() -> Result<()> {
        let root = tempfile::tempdir()?;
        let home = Home::at(Edition::Darkmode, root.path())?;
        let session = Session::create(&home, None, json!({}), "", Surface::Backend)?;
        let records = session.dir.join("messages.json");
        atomic_json(
            &records,
            &json!([{"time":1,"text":"first","items":0,"commit":"python"}]),
        )?;
        let first = json!({"role":"user","content":[{"type":"input_text","text":"<context>demo</context>\n你好"},{"text":42}]});
        let transcript = session.dir.join("transcript.json");
        atomic_json(&transcript, &json!([first]))?;
        assert_eq!(summaries(&home)?[0].title, "你好");
        assert_eq!(session.history()?[0].1, "你好");
        let branch = session.branch(&home)?;
        assert_eq!(
            read_json(&branch.dir.join("session.json"))?["title"],
            "你好 (branch)"
        );
        let _lock = session.lock()?;
        session.record_message("B", 2)?;
        let saved = read_json(&records)?;
        assert_eq!(saved[0]["commit"], "python");
        assert_eq!(saved[1]["items"], 2);
        assert_eq!(saved[1]["commit"], Value::Null);
        let mut meta = json!({});
        session.save_items(std::slice::from_ref(&first), &mut meta)?;
        fs::remove_file(&transcript)?;
        assert!(session.items().is_err());
        assert_eq!(session.last_good_items()?, [first]);
        Ok(())
    }

    #[test]
    fn context_lists_only_permitted_metadata() -> Result<()> {
        let root = tempfile::tempdir()?;
        let home = Home::at(Edition::Darkmode, &root.path().join("home"))?;
        let cwd = root.path().join("project");
        for (dir, data) in [
            (
                home.path.join("skills/local"),
                "description: >\n  public\n  summary",
            ),
            (
                home.path.join("skills/off"),
                "disable-model-invocation: YES",
            ),
            (cwd.join(".agents/skills/project"), "name: project-skill"),
        ] {
            fs::create_dir_all(&dir)?;
            fs::write(
                dir.join("SKILL.md"),
                format!("---\n{data}\n---\nnot part of the listing"),
            )?;
        }
        atomic_json(
            &home.path.join("config.json"),
            &json!({"mcp_servers":{
                "files":{"command":"not visible","env":{"KEY":"not visible"}}, "broken":{}
            }}),
        )?;
        let block = context(&home, &cwd, &json!({"project_instructions":false}));
        assert!(block.contains("- local: public summary"));
        assert!(block.contains("mcp tools <server>") && block.contains("- files\n"));
        for hidden in [
            "not visible",
            "- off:",
            "project-skill",
            "not part of the listing",
            "broken",
        ] {
            assert!(!block.contains(hidden));
        }
        assert!(skill_path(&home, &cwd, false, "off").is_some());
        assert!(skill_path(&home, &cwd, false, "project-skill").is_none());
        let trusted = context(&home, &cwd, &json!({"project_instructions":true}));
        assert!(trusted.contains("- project-skill:"));
        Ok(())
    }
}
