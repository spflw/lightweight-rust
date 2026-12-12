use std::collections::VecDeque;
#[cfg(unix)]
use std::fs::Permissions;
use std::fs::{self, File, Metadata, OpenOptions};
use std::io::{Read, Seek, Write};
#[cfg(unix)]
use std::os::fd::OwnedFd;
#[cfg(unix)]
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
#[cfg(unix)]
use std::os::unix::process::CommandExt;
#[cfg(windows)]
use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
#[cfg(windows)]
use std::os::windows::process::CommandExt;
use std::path::Path;
use std::process::{Command, ExitStatus, Stdio};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail, ensure};
use base64::Engine;
use globset::{GlobBuilder, GlobMatcher};
use regex::RegexBuilder;
use serde_json::{Value, json};
use similar::TextDiff;
#[cfg(unix)]
use tokio::io::{AsyncRead, AsyncReadExt};
use tokio_util::sync::CancellationToken;
use walkdir::WalkDir;

use crate::config::{Home, key_env, list, str_at};
use crate::provider::{Image, Stopped, redact};
use crate::{Edition, expand_home, read_json};

pub(crate) fn specs(mode: Edition) -> Vec<Value> {
    let data = if mode == Edition::Lightweight {
        include_str!("../assets/lightweight-tools.json")
    } else {
        include_str!("../assets/darkmode-tools.json")
    };
    let mut tools: Vec<Value> = serde_json::from_str(data).expect("embedded tool specifications");
    let bash = tools
        .iter_mut()
        .find(|tool| tool["name"] == "bash")
        .unwrap();
    let user = std::env::var("USER").unwrap_or_else(|_| "user".into());
    bash["description"] = bash["description"]
        .as_str()
        .unwrap()
        .replace("__NATIVE_TOOL_USER__", &user)
        .into();
    tools
}

pub(crate) struct Output {
    pub(crate) failed: bool,
    pub(crate) text: String,
    pub(crate) image: Option<Image>,
    evidence: Evidence,
}

enum Evidence {
    None,
    Bash {
        exit_code: Option<i32>,
        timed_out: bool,
    },
    Mutation {
        changed: bool,
    },
}

impl Output {
    fn text(text: String) -> Self {
        Self {
            text,
            image: None,
            failed: false,
            evidence: Evidence::None,
        }
    }

    fn mutation(text: String, changed: bool) -> Self {
        Self {
            evidence: Evidence::Mutation { changed },
            ..Self::text(text)
        }
    }

    pub(crate) fn annotate(&self, event: &mut Value) {
        match self.evidence {
            Evidence::None => (),
            Evidence::Bash {
                exit_code,
                timed_out,
            } => {
                event["exit_code"] = json!(exit_code);
                event["timed_out"] = json!(timed_out);
            }
            Evidence::Mutation { changed } => event["changed"] = json!(changed),
        }
    }
}

pub(crate) struct ToolContext<'a> {
    pub(crate) home: &'a Home,
    pub(crate) session: &'a Path,
    pub(crate) cwd: &'a Path,
    pub(crate) cfg: &'a Value,
    pub(crate) cancel: &'a CancellationToken,
    pub(crate) key: Option<&'a str>,
}

impl ToolContext<'_> {
    pub(crate) async fn run(
        &self,
        name: &str,
        args: Option<&Value>,
        number: (u64, usize),
    ) -> Result<Output> {
        if self.cancel.is_cancelled() {
            return Err(Stopped.into());
        }
        let result = self.run_inner(name, args, number).await;
        match result {
            Ok(mut output) => {
                output.text = redact(&output.text, self.key);
                Ok(output)
            }
            Err(error) if error.is::<Stopped>() => Err(error),
            Err(error) => Ok(Output {
                failed: true,
                text: redact(&format!("{name}: {error}"), self.key),
                image: None,
                evidence: Evidence::None,
            }),
        }
    }

    async fn run_inner(
        &self,
        name: &str,
        args: Option<&Value>,
        (turn, index): (u64, usize),
    ) -> Result<Output> {
        let args = args
            .filter(|a| a.is_object())
            .context("arguments must be a JSON object; nothing was run")?;
        if name == "bash" {
            return self.bash(args, turn, index).await;
        }
        ensure!(
            self.cfg["harness_mode"] == "lightweight",
            "tool is unavailable in darkmode"
        );
        let path = match name {
            "find" | "grep" => args["path"].as_str().unwrap_or("."),
            _ => required(args, "path")?,
        };
        let path = self.cwd.join(expand_home(Path::new(path)));
        // Canonicalizing a write destination would turn a symlink into an overwrite of its target.
        let path = if matches!(name, "write" | "edit") {
            path
        } else {
            path.canonicalize().unwrap_or(path)
        };
        let relative = path
            .strip_prefix(self.cwd)
            .unwrap_or(&path)
            .display()
            .to_string();
        let label = if relative.is_empty() { "." } else { &relative };
        match name {
            "read" => read(args, &path, label).map(Output::text),
            "write" => write(args, &path, label),
            "edit" => edit(args, &path, label),
            "find" => find(args, &path, label, self.cancel).map(Output::text),
            "grep" => grep(args, &path, self.cwd, label, self.cancel).map(Output::text),
            "view_image" => Ok(Output {
                failed: false,
                text: format!("Attached image {label} for inspection."),
                image: Some(load_image(&path, 20 * 1024 * 1024)?),
                evidence: Evidence::None,
            }),
            _ => bail!("unknown tool; nothing was run"),
        }
    }

    async fn bash(&self, args: &Value, turn: u64, index: usize) -> Result<Output> {
        let command = required(args, "command")?;
        let timeout = number(
            args,
            "timeout_s",
            self.cfg["bash_timeout_s"].as_u64().unwrap_or(120),
            1,
            86400,
        )?;
        // User hooks are never loaded from repository files or a session transcript.
        let path = self.home.path.join("config.json");
        let settings = if path.try_exists()? {
            read_json(&path)?
        } else {
            json!({})
        };
        ensure!(
            settings.is_object() && (settings["hooks"].is_null() || settings["hooks"].is_object()),
            "invalid hook settings; nothing was run"
        );
        let mut event = json!({
            "event": "pre_bash", "session": self.session.file_name().unwrap_or_default().to_string_lossy(),
            "cwd": self.cwd.to_string_lossy(), "command": command,
        });
        self.hooks(&settings["hooks"]["pre_bash"], &event, true)
            .await?;

        let dir = self.session.join("log/outputs");
        fs::create_dir_all(&dir)?;
        let output = dir.join(format!("t{turn:03}_c{index}.txt"));
        let t = Instant::now();
        #[cfg(unix)]
        let mut cmd = Command::new("bash");
        #[cfg(windows)]
        let mut cmd = crate::windows::bash()?;
        cmd.args(["-lc", command])
            .current_dir(self.cwd)
            .stdin(Stdio::null());
        self.shell_env(&mut cmd);
        let Captured {
            status,
            timed_out: killed,
            stdout,
            ..
        } = capture(cmd, self.cancel, Duration::from_secs(timeout), true)
            .await
            .context("Cannot run bash")?;
        let dur = t.elapsed().as_secs_f64();
        let mut sanitized = tempfile::NamedTempFile::new_in(output.parent().unwrap())?;
        writeln!(sanitized, "$ {}", redact(command, self.key))?;
        let text = redact(&String::from_utf8_lossy(&stdout), self.key);
        sanitized.write_all(text.as_bytes())?;
        sanitized.persist(&output).map_err(|e| e.error)?;
        event["event"] = json!("post_bash");
        event["exit_code"] = json!(status.code().unwrap_or(-1));
        event["duration_s"] = json!(dur);
        // Observational hooks must not fail the turn or change the exit status.
        let _ = self
            .hooks(&settings["hooks"]["post_bash"], &event, false)
            .await;
        if self.cancel.is_cancelled() {
            return Err(Stopped.into());
        }
        let cap = self.cfg["tool_output_max_chars"]
            .as_u64()
            .unwrap_or(40_000)
            .clamp(256, 4_000_000) as usize;
        let chars: Vec<_> = text.chars().collect();
        let text = if chars.len() > cap {
            let start: String = chars[..cap / 2].iter().collect();
            let end: String = chars[chars.len() - cap / 2..].iter().collect();
            format!(
                "{start}\n…[truncated; full output: {}]…\n{end}",
                output.display()
            )
        } else {
            text
        };
        let tail = if killed {
            format!("[killed after {timeout}s timeout]")
        } else if let Some(code) = status.code() {
            format!("[exit {code}, {dur:.1}s]")
        } else {
            format!("[process terminated, {dur:.1}s]")
        };
        let text = if text.trim().is_empty() {
            tail
        } else {
            format!("{}\n{tail}", text.trim_end_matches('\n'))
        };
        Ok(Output {
            text,
            failed: killed || !status.success(),
            image: None,
            evidence: Evidence::Bash {
                exit_code: status.code(),
                timed_out: killed,
            },
        })
    }

    async fn hooks(&self, value: &Value, event: &Value, blocking: bool) -> Result<()> {
        let entries = match value {
            Value::Null => return Ok(()),
            Value::Array(values) => values.as_slice(),
            single => std::slice::from_ref(single),
        };
        for entry in entries {
            let Some(command) = entry
                .as_str()
                .or_else(|| str_at(entry, "command"))
                .map(str::trim)
                .filter(|s| !s.is_empty())
            else {
                ensure!(!blocking, "invalid pre_bash hook; nothing was run");
                continue;
            };
            let timeout = entry["timeout_s"]
                .as_f64()
                .or_else(|| entry["timeout_s"].as_str().and_then(|v| v.parse().ok()))
                .filter(|t| t.is_finite())
                .unwrap_or(15.0)
                .clamp(1.0, 120.0);
            let mut stdin = tempfile::tempfile_in(&self.home.path)?;
            writeln!(stdin, "{event}")?;
            stdin.rewind()?;
            #[cfg(unix)]
            let mut action = Command::new("/bin/sh");
            #[cfg(windows)]
            let mut action = match crate::windows::bash() {
                Ok(command) => command,
                Err(err) if blocking => return Err(err.context("Cannot run pre_bash guard")),
                Err(_) => continue,
            };
            action
                .args(["-c", command])
                .current_dir(self.cwd)
                .stdin(stdin);
            self.shell_env(&mut action);
            let result =
                capture(action, self.cancel, Duration::from_secs_f64(timeout), false).await;
            if !blocking {
                continue;
            }
            let result = result.context("blocked by hook: pre_bash could not run")?;
            ensure!(
                !result.timed_out,
                "blocked by hook: hook timed out after {timeout}s"
            );
            if !result.status.success() {
                for bytes in [&result.stderr, &result.stdout] {
                    let output = String::from_utf8_lossy(bytes);
                    if !output.trim().is_empty() {
                        let reason = redact(output.trim(), self.key);
                        bail!("blocked by hook: {}", cut(&reason, 1000));
                    }
                }
                bail!("blocked by hook: {}", result.status);
            }
        }
        Ok(())
    }

    fn shell_env(&self, cmd: &mut Command) {
        let policy = &self.cfg["shell_environment_policy"];
        let inherit = str_at(policy, "inherit")
            .unwrap_or("all")
            .to_ascii_lowercase();
        let exclusions: Vec<_> = list(&policy["exclude"])
            .iter()
            .filter_map(Value::as_str)
            .filter_map(|s| glob(&s.to_ascii_uppercase()).ok())
            .collect();
        let include: Vec<_> = list(&policy["include_only"])
            .iter()
            .filter_map(Value::as_str)
            .filter_map(|s| glob(&s.to_ascii_uppercase()).ok())
            .collect();
        let reserved = |name: &str| {
            #[cfg(unix)]
            {
                key_env(self.cfg) == Some(name) || name.starts_with("FREEHAND_TOML_")
            }
            #[cfg(windows)]
            {
                key_env(self.cfg).is_some_and(|key| key.eq_ignore_ascii_case(name))
                    || name.to_ascii_uppercase().starts_with("FREEHAND_TOML_")
            }
        };
        cmd.env_clear();
        for (name, val) in std::env::vars_os() {
            let name_str = name.to_string_lossy();
            let upper = name_str.to_ascii_uppercase();
            let core = [
                "HOME", "LANG", "LC_ALL", "LC_CTYPE", "LOGNAME", "PATH", "SHELL", "TERM", "TMPDIR",
                "USER", "TZ",
            ];
            #[cfg(unix)]
            let is_core = core.contains(&name_str.as_ref());
            #[cfg(windows)]
            let is_core = core.contains(&upper.as_str())
                || [
                    "COMSPEC",
                    "SYSTEMROOT",
                    "WINDIR",
                    "USERPROFILE",
                    "TEMP",
                    "TMP",
                    "PATHEXT",
                    "SYSTEMDRIVE",
                ]
                .contains(&upper.as_str());
            let default_excluded = policy["ignore_default_excludes"] == false
                && ["KEY", "SECRET", "TOKEN"]
                    .iter()
                    .any(|word| upper.contains(word));
            if reserved(&name_str)
                || self
                    .key
                    .is_some_and(|key| val.to_string_lossy().contains(key))
                || inherit == "none"
                || (inherit == "core" && !is_core)
                || default_excluded
                || exclusions.iter().any(|g| g.is_match(&upper))
                || (!include.is_empty() && !include.iter().any(|g| g.is_match(&upper)))
            {
                continue;
            }
            cmd.env(name, val);
        }
        if let Some(set) = policy["set"].as_object() {
            for (key, val) in set {
                if let Some(val) = val
                    .as_str()
                    .filter(|v| !self.key.is_some_and(|secret| v.contains(secret)))
                    && !reserved(key)
                {
                    cmd.env(key, val);
                }
            }
        }
        cmd.env("FREEHAND_SESSION", self.session)
            .env("FREEHAND_HOME", &self.home.path)
            .env("FREEHAND_EDITION", self.home.edition.name());
    }
}

// Drain continuously even after the retention limit. A command can print an
// arbitrary amount of text but never accumulates an unbounded file or buffer.
#[derive(Default)]
struct Bounded {
    head: Vec<u8>,
    tail: VecDeque<u8>,
    omitted: u64,
}

impl Bounded {
    fn push(&mut self, data: &[u8], merged: bool) {
        let cap = if merged { 2_000_000 } else { 64 * 1024 };
        let take = (cap - self.head.len()).min(data.len());
        self.head.extend_from_slice(&data[..take]);
        let rest = &data[take..];
        if !merged || rest.is_empty() {
            return;
        }
        let drop = (self.tail.len() + rest.len()).saturating_sub(cap);
        self.omitted += drop as u64;
        self.tail.drain(..drop.min(self.tail.len()));
        self.tail.extend(&rest[rest.len().saturating_sub(cap)..]);
    }

    fn finish(mut self) -> Vec<u8> {
        if self.omitted != 0 {
            self.head
                .extend_from_slice(format!("\n…[{} bytes omitted]…\n", self.omitted).as_bytes());
        }
        self.head.extend(self.tail);
        self.head
    }

    #[cfg(unix)]
    async fn drain(
        &mut self,
        mut stream: impl AsyncRead + Unpin,
        merged: bool,
    ) -> std::io::Result<()> {
        let mut buf = vec![0; 32 * 1024];
        loop {
            let n = stream.read(&mut buf).await?;
            if n == 0 {
                return Ok(());
            }
            self.push(&buf[..n], merged);
        }
    }

    #[cfg(windows)]
    async fn drain(
        &mut self,
        mut stream: std::io::PipeReader,
        merged: bool,
    ) -> std::io::Result<()> {
        let mut buf = vec![0; 32 * 1024];
        loop {
            let Some(pending) = crate::windows::pipe_available(&stream)? else {
                return Ok(());
            };
            if pending == 0 {
                tokio::time::sleep(Duration::from_millis(5)).await;
                continue;
            }
            // Only this task reads the pipe. Reading no more than is already
            // queued avoids Tokio's non-cancellable Windows blocking reader.
            let cap = pending.min(buf.len());
            match stream.read(&mut buf[..cap]) {
                Ok(0) => return Ok(()),
                Ok(n) => self.push(&buf[..n], merged),
                Err(err) if err.kind() == std::io::ErrorKind::BrokenPipe => return Ok(()),
                Err(err) => return Err(err),
            }
            tokio::task::yield_now().await;
        }
    }
}

struct Captured {
    status: ExitStatus,
    timed_out: bool,
    stdout: Vec<u8>,
    stderr: Vec<u8>,
}

// The child owns a new process group. Cancel the group (not just the shell)
// if this future is dropped, interrupted or times out. Disarm once reaped.
#[cfg(unix)]
struct ProcessGroup(Option<u32>);
#[cfg(unix)]
impl ProcessGroup {
    fn kill(&mut self) {
        if let Some(pid) = self.0.take() {
            unsafe {
                libc::kill(-(pid as i32), libc::SIGKILL);
            }
        }
    }
}
#[cfg(unix)]
impl Drop for ProcessGroup {
    fn drop(&mut self) {
        self.kill();
    }
}

async fn capture(
    mut cmd: Command,
    cancel: &CancellationToken,
    timeout: Duration,
    merged: bool,
) -> Result<Captured> {
    if cancel.is_cancelled() {
        return Err(Stopped.into());
    }
    // A single pipe preserves stdout/stderr order for bash. Hooks need
    // separate streams so stderr takes priority for a refusal reason.
    let (reader, writer) = std::io::pipe()?;
    #[cfg(unix)]
    let reader = tokio::process::ChildStdout::from_std(std::process::ChildStdout::from(
        OwnedFd::from(reader),
    ))?;
    #[cfg(windows)]
    let mut stderr = None;
    if merged {
        cmd.stderr(writer.try_clone()?);
    } else {
        #[cfg(unix)]
        cmd.stderr(Stdio::piped());
        #[cfg(windows)]
        {
            let (err_read, err_write) = std::io::pipe()?;
            stderr = Some(err_read);
            cmd.stderr(err_write);
        }
    }
    cmd.stdout(writer);
    #[cfg(unix)]
    cmd.process_group(0);
    #[cfg(windows)]
    let mut group = {
        cmd.creation_flags(windows_sys::Win32::System::Threading::CREATE_SUSPENDED);
        crate::windows::ProcessGroup::new()?
    };
    let mut child = tokio::process::Command::from(cmd)
        .kill_on_drop(true)
        .spawn()?;
    #[cfg(unix)]
    let mut group = ProcessGroup(child.id());
    #[cfg(windows)]
    group.attach_and_start(&child)?;
    #[cfg(unix)]
    let stderr = child.stderr.take();
    let mut out = Bounded::default();
    let mut err = Bounded::default();
    let mut timed_out = false;
    let status = {
        let mut drains = std::pin::pin!(async {
            tokio::try_join!(out.drain(reader, merged), async {
                if let Some(stream) = stderr {
                    err.drain(stream, false).await?;
                }
                Ok::<_, std::io::Error>(())
            })
        });
        let mut deadline = std::pin::pin!(tokio::time::sleep(timeout));
        let mut drained = false;
        let status = loop {
            tokio::select! {
                biased;
                _ = cancel.cancelled() => {
                    group.kill();
                    child.wait().await?;
                    return Err(Stopped.into());
                },
                result = child.wait() => break result?,
                _ = &mut deadline => {
                    timed_out = true;
                    group.kill();
                    break child.wait().await?;
                },
                result = &mut drains, if !drained => {
                    result?;
                    drained = true;
                }
            }
        };
        #[cfg(unix)]
        {
            group.0 = None;
        }
        #[cfg(windows)]
        group.disarm();
        // A background descendant may keep a pipe open indefinitely.
        if !drained
            && let Ok(result) = tokio::time::timeout(Duration::from_millis(100), &mut drains).await
        {
            result?;
        }
        status
    };
    Ok(Captured {
        status,
        timed_out,
        stdout: out.finish(),
        stderr: err.finish(),
    })
}

fn required<'a>(args: &'a Value, key: &str) -> Result<&'a str> {
    args[key]
        .as_str()
        .with_context(|| format!("missing or invalid argument {key}; nothing was run"))
}

fn number(args: &Value, key: &str, default: u64, min: u64, max: u64) -> Result<u64> {
    let value = &args[key];
    if value.is_null() {
        return Ok(default.clamp(min, max));
    }
    let n = value
        .as_u64()
        .or_else(|| value.as_str().and_then(|s| s.trim().parse().ok()))
        .or_else(|| value.as_f64().filter(|f| *f >= 0.0).map(|f| f as u64))
        .with_context(|| format!("{key} must be an integer"))?;
    ensure!(
        (min..=max).contains(&n),
        "{key} must be between {min} and {max}"
    );
    Ok(n)
}

fn cut(text: &str, count: usize) -> &str {
    text.char_indices()
        .nth(count)
        .map_or(text, |(i, _)| &text[..i])
}

fn regular(path: &Path, max: u64) -> Result<Vec<u8>> {
    let meta = path.metadata()?;
    ensure!(meta.is_file(), "not a regular file");
    ensure!(meta.len() <= max, "file exceeds the {max}-byte limit");
    let mut buf = Vec::new();
    File::open(path)?.take(max + 1).read_to_end(&mut buf)?;
    ensure!(buf.len() as u64 <= max, "file exceeds the {max}-byte limit");
    Ok(buf)
}

pub(crate) fn load_image(path: &Path, max: u64) -> Result<Image> {
    let bytes = regular(path, max)?;
    let mime = if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        "image/png"
    } else if bytes.starts_with(b"\xff\xd8\xff") {
        "image/jpeg"
    } else if bytes.starts_with(b"GIF89a") || bytes.starts_with(b"GIF87a") {
        "image/gif"
    } else if bytes.starts_with(b"RIFF") && bytes.get(8..12) == Some(b"WEBP") {
        "image/webp"
    } else {
        bail!("not a supported image (PNG, JPEG, GIF, or WebP)");
    };
    Ok(Image {
        mime,
        base64: base64::engine::general_purpose::STANDARD.encode(bytes),
    })
}

fn read(args: &Value, path: &Path, label: &str) -> Result<String> {
    let offset = number(args, "offset", 1, 1, 10_000_000)? as usize;
    let limit = number(args, "limit", 200, 1, 2000)? as usize;
    if path.is_dir() {
        let mut entries: Vec<_> = path
            .read_dir()?
            .filter_map(Result::ok)
            .map(|e| {
                let dir = e.path().is_dir();
                let name = e.file_name().to_string_lossy().into_owned();
                (!dir, name)
            })
            .collect();
        entries.sort_by_key(|(file, name)| (*file, name.to_lowercase()));
        let mut out =
            format!("read: {label} is a directory (use `find` to search files). Top entries:\n");
        for (file, name) in entries.iter().take(50) {
            out.push_str(&format!("{name}{}\n", if *file { "" } else { "/" }));
        }
        if entries.len() > 50 {
            out.push_str(&format!("… and {} more entries", entries.len() - 50));
        }
        return Ok(out);
    }
    let bytes = regular(path, 64_000_000).with_context(|| format!("cannot read {label}"))?;
    ensure!(
        !bytes.iter().take(8192).any(|b| *b == 0),
        "{label} appears to be a binary file"
    );
    let text = String::from_utf8_lossy(&bytes);
    let lines: Vec<_> = text.lines().collect();
    let total = lines.len();
    if total == 0 {
        return Ok(format!("{label}: (empty file, 0 lines)"));
    }
    ensure!(
        offset <= total,
        "offset {offset} is past end of {label} ({total} lines)"
    );
    let mut end = offset - 1;
    let mut out = String::new();
    for (i, line) in lines.into_iter().enumerate().skip(offset - 1).take(limit) {
        let short = cut(line, 2000);
        let suffix = if short.len() != line.len() {
            format!(" …[+{} chars]", line[short.len()..].chars().count())
        } else {
            String::new()
        };
        let row = format!("\n{:>4} | {short}{suffix}", i + 1);
        if out.len() + row.len() > 40_000 {
            break;
        }
        out.push_str(&row);
        end = i + 1;
    }
    let footer = if end < total {
        format!(
            "\n[{} more lines; call read with offset={} to continue]",
            total - end,
            end + 1
        )
    } else {
        String::new()
    };
    Ok(format!(
        "File: {label} (lines {offset}-{end} of {total}){out}{footer}"
    ))
}

fn boolean(args: &Value, key: &str) -> Result<bool> {
    args.get(key)
        .map(|v| {
            v.as_bool()
                .with_context(|| format!("{key} must be a boolean"))
        })
        .transpose()
        .map(Option::unwrap_or_default)
}

#[cfg(windows)]
fn same_version(first: &Metadata, second: &Metadata) -> bool {
    second.is_file()
        && crate::windows::ordinary(second)
        && first.creation_time() == second.creation_time()
        && first.last_write_time() == second.last_write_time()
        && first.file_size() == second.file_size()
}

#[cfg(unix)]
fn same_version(first: &Metadata, second: &Metadata) -> bool {
    second.is_file()
        && first.dev() == second.dev()
        && first.ino() == second.ino()
        && first.len() == second.len()
        && (first.mtime(), first.mtime_nsec()) == (second.mtime(), second.mtime_nsec())
        && (first.ctime(), first.ctime_nsec()) == (second.ctime(), second.ctime_nsec())
}

struct ExistingFile {
    file: File,
    original: Metadata,
}

impl Drop for ExistingFile {
    fn drop(&mut self) {
        // A fork can keep this open file description alive until exec.
        let _ = self.file.unlock();
    }
}

impl ExistingFile {
    fn open(path: &Path, label: &str, observed: &Metadata) -> Result<Self> {
        ensure!(
            observed.is_file(),
            "{label} is not a regular file; no changes made"
        );
        let mut opts = OpenOptions::new();
        opts.read(true).write(true);
        #[cfg(unix)]
        opts.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
        #[cfg(windows)]
        opts.custom_flags(windows_sys::Win32::Storage::FileSystem::FILE_FLAG_OPEN_REPARSE_POINT);
        let file = opts
            .open(path)
            .with_context(|| format!("Cannot open {label} for editing; no changes made"))?;
        file.try_lock()
            .with_context(|| format!("{label} is busy; re-read it before retrying"))?;
        let original = file.metadata().inspect_err(|_| {
            let _ = file.unlock();
        })?;
        let locked = Self { file, original };
        ensure!(
            same_version(observed, &locked.original),
            "{label} changed; re-read it before retrying"
        );
        Ok(locked)
    }

    fn replace(self, path: &Path, label: &str, bytes: &[u8]) -> Result<()> {
        let parent = path.parent().context("Invalid path")?;
        let mut staged = tempfile::NamedTempFile::new_in(parent)?;
        staged.write_all(bytes)?;
        #[cfg(unix)]
        staged
            .as_file()
            .set_permissions(Permissions::from_mode(self.original.mode() & 0o777))?;
        staged.as_file().sync_all()?;
        ensure!(
            fs::symlink_metadata(path).is_ok_and(|meta| same_version(&self.original, &meta)),
            "{label} changed before writing; no changes made. Read it again before retrying"
        );
        #[cfg(unix)]
        staged.persist(path).map_err(|e| e.error)?;
        #[cfg(windows)]
        crate::windows::replace_existing(path, staged.path(), &self.file)?;
        Ok(())
    }
}

fn write(args: &Value, path: &Path, label: &str) -> Result<Output> {
    let text = required(args, "content")?;
    let overwrite = boolean(args, "overwrite")?;
    let existed = match fs::symlink_metadata(path) {
        Ok(meta) => {
            ensure!(
                meta.is_file(),
                "{label} is not a regular file; no changes made"
            );
            ensure!(
                overwrite,
                "{label} already exists; no changes made. Read it, then use edit or explicitly set overwrite=true"
            );
            ExistingFile::open(path, label, &meta)?.replace(path, label, text.as_bytes())?;
            true
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            let parent = path.parent().context("Invalid path")?;
            fs::create_dir_all(parent)?;
            #[cfg(unix)]
            let mut staged = tempfile::Builder::new()
                .permissions(Permissions::from_mode(0o666))
                .tempfile_in(parent)?;
            #[cfg(windows)]
            let mut staged = tempfile::NamedTempFile::new_in(parent)?;
            staged.write_all(text.as_bytes())?;
            staged.as_file().sync_all()?;
            // Even overwrite=true must not replace a path created after we observed it missing.
            match staged.persist_noclobber(path) {
                Ok(_) => (),
                Err(e) if e.error.kind() == std::io::ErrorKind::AlreadyExists => bail!(
                    "{label} appeared before writing; no changes made. Read it before retrying"
                ),
                Err(e) => return Err(e.error.into()),
            }
            false
        }
        Err(err) => return Err(err.into()),
    };
    Ok(Output::mutation(
        format!(
            "{} {label} ({} lines, {} bytes)",
            if existed { "Overwrote" } else { "Created" },
            text.lines().count(),
            text.len()
        ),
        true,
    ))
}

fn edit(args: &Value, path: &Path, label: &str) -> Result<Output> {
    let old = required(args, "old_text")?;
    let new = required(args, "new_text")?;
    let all = boolean(args, "replace_all")?;
    ensure!(
        !old.is_empty(),
        "old_text must not be empty; include exact surrounding text"
    );
    let observed = fs::symlink_metadata(path)
        .with_context(|| format!("Cannot find {label}; use write for new files"))?;
    let existing = ExistingFile::open(path, label, &observed)?;
    const MAX_TEXT: u64 = 64_000_000;
    ensure!(
        observed.len() <= MAX_TEXT,
        "file exceeds the {MAX_TEXT}-byte limit"
    );
    let mut bytes = Vec::new();
    (&existing.file)
        .take(MAX_TEXT + 1)
        .read_to_end(&mut bytes)?;
    ensure!(
        bytes.len() as u64 <= MAX_TEXT,
        "file exceeds the {MAX_TEXT}-byte limit"
    );
    ensure!(!bytes.contains(&0), "{label} is a binary file");
    let original = String::from_utf8(bytes).context("file is not UTF-8")?;
    let count = original.matches(old).count();
    if count == 0 {
        // Reveal only positions, not any file content, when suggesting recovery.
        let anchor = old.lines().map(str::trim).find(|line| !line.is_empty());
        let positions = original
            .lines()
            .enumerate()
            .filter(|(_, line)| Some(line.trim()) == anchor)
            .take(9)
            .map(|(i, _)| i + 1)
            .collect::<Vec<_>>();
        let hint = location_hint(&positions[..positions.len().min(8)], positions.len() > 8);
        bail!(
            "old_text not found in {label}; no changes made.{hint} Use read for exact whitespace and line endings"
        );
    }
    if count > 1 && !all {
        let mut previous = 0;
        let mut line = 1;
        let positions = original
            .match_indices(old)
            .take(8)
            .map(|(index, _)| {
                line += original.as_bytes()[previous..index]
                    .iter()
                    .filter(|b| **b == b'\n')
                    .count();
                previous = index;
                line
            })
            .collect::<Vec<_>>();
        let hint = location_hint(&positions, positions.len() < count);
        bail!(
            "old_text matched {count} times in {label}; no changes made.{hint} Include unique surrounding text."
        );
    }
    if old == new {
        return Ok(Output::mutation(
            format!("old_text and new_text are identical for {label}; no changes made"),
            false,
        ));
    }
    let size = original
        .len()
        .saturating_sub(count.saturating_mul(old.len()))
        .saturating_add(count.saturating_mul(new.len()));
    ensure!(
        size as u64 <= MAX_TEXT,
        "edit would exceed the {MAX_TEXT}-byte limit; no changes made"
    );
    let updated = original.replace(old, new);
    existing.replace(path, label, updated.as_bytes())?;
    let diff = TextDiff::from_lines(&original, &updated);
    let preview = diff
        .unified_diff()
        .context_radius(2)
        .header(&format!("a/{label}"), &format!("b/{label}"))
        .to_string();
    Ok(Output::mutation(
        format!(
            "Edited {label} ({count} replacement{})\n{}",
            if count == 1 { "" } else { "s" },
            preview.lines().take(80).collect::<Vec<_>>().join("\n")
        ),
        true,
    ))
}

fn location_hint(positions: &[usize], more: bool) -> String {
    let Some(first) = positions.first() else {
        return String::new();
    };
    let lines = positions
        .iter()
        .map(usize::to_string)
        .collect::<Vec<_>>()
        .join(", ");
    format!(
        " Candidate lines: {lines}{}. Start with read at offset={}.",
        if more { ", …" } else { "" },
        first.saturating_sub(2).max(1)
    )
}

fn glob(pattern: &str) -> Result<GlobMatcher> {
    Ok(GlobBuilder::new(pattern)
        .literal_separator(false)
        .build()?
        .compile_matcher())
}

fn entries(path: &Path) -> impl Iterator<Item = walkdir::DirEntry> + '_ {
    const SKIP: &[&str] = &[
        ".git",
        ".hg",
        ".svn",
        "node_modules",
        ".venv",
        "venv",
        "__pycache__",
        ".pytest_cache",
        ".mypy_cache",
        ".ruff_cache",
        ".tox",
        "dist",
        "build",
        ".next",
        ".nuxt",
        ".cache",
        "target",
        ".idea",
    ];
    WalkDir::new(path)
        .sort_by_file_name()
        .into_iter()
        .filter_entry(|e| {
            e.depth() == 0
                || !e.file_type().is_dir()
                || !SKIP.contains(&e.file_name().to_string_lossy().as_ref())
        })
        .filter_map(Result::ok)
}

fn matches(glob: &GlobMatcher, root: &Path, path: &Path) -> bool {
    glob.is_match(path.strip_prefix(root).unwrap_or(path))
        || path.file_name().is_some_and(|n| glob.is_match(n))
}

fn find(args: &Value, path: &Path, label: &str, cancel: &CancellationToken) -> Result<String> {
    ensure!(path.exists(), "path not found: {label}");
    let limit = number(args, "max_results", 100, 1, 500)? as usize;
    let pattern = args["pattern"].as_str().unwrap_or("*");
    let pattern = glob(pattern)?;
    let mut out = Vec::new();
    for entry in entries(path) {
        if cancel.is_cancelled() {
            return Err(Stopped.into());
        }
        let entry = entry.path();
        if (entry != path || path.is_file()) && matches(&pattern, path, entry) {
            let relative = entry
                .strip_prefix(path)
                .ok()
                .filter(|p| !p.as_os_str().is_empty())
                .unwrap_or(entry);
            out.push(relative.display().to_string());
            if out.len() > limit {
                break;
            }
        }
    }
    if out.is_empty() {
        return Ok(format!("No files found in {label}."));
    }
    Ok(capped(out, limit))
}

fn grep(
    args: &Value,
    path: &Path,
    cwd: &Path,
    label: &str,
    cancel: &CancellationToken,
) -> Result<String> {
    ensure!(path.exists(), "path not found: {label}");
    let limit = number(args, "max_results", 100, 1, 500)? as usize;
    let context = number(args, "context_lines", 0, 0, 10)? as usize;
    let pattern = required(args, "pattern")?;
    let regex = RegexBuilder::new(pattern)
        .case_insensitive(args["ignore_case"] == true)
        .build()?;
    let glob = args["glob"].as_str().map(glob).transpose()?;
    let mut out = Vec::new();
    'files: for entry in entries(path) {
        if cancel.is_cancelled() {
            return Err(Stopped.into());
        }
        let entry = entry.path();
        if glob.as_ref().is_some_and(|g| !matches(g, path, entry)) {
            continue;
        }
        let Ok(raw) = regular(entry, 2 * 1024 * 1024) else {
            continue;
        };
        if raw.iter().take(8192).any(|b| *b == 0) {
            continue;
        }
        let text = String::from_utf8_lossy(&raw);
        let lines: Vec<_> = text.lines().collect();
        let relative = entry.strip_prefix(cwd).unwrap_or(entry).display();
        let mut next_line = 0;
        for (index, line) in lines.iter().enumerate() {
            if !regex.is_match(line) {
                continue;
            }
            let lo = index.saturating_sub(context).max(next_line);
            let hi = (index + context + 1).min(lines.len());
            for (i, line) in lines.iter().enumerate().take(hi).skip(lo) {
                let sep = if regex.is_match(line) { ':' } else { '-' };
                out.push(format!("{relative}{sep}{}{sep}{}", i + 1, cut(line, 500)));
                if out.len() > limit {
                    break 'files;
                }
            }
            next_line = next_line.max(hi);
        }
    }
    if out.is_empty() {
        return Ok(format!("No matches for /{pattern}/ in {label}."));
    }
    Ok(capped(out, limit))
}

fn capped(mut rows: Vec<String>, limit: usize) -> String {
    let more = rows.len() > limit;
    rows.truncate(limit);
    let out = rows.join("\n");
    let clipped = cut(&out, 40_000);
    format!(
        "{clipped}{}",
        if more || clipped.len() != out.len() {
            format!("\n[results capped at max_results={limit}]")
        } else {
            String::new()
        }
    )
}

#[cfg(all(test, unix))]
mod native_settings {
    use super::*;

    fn context<'a>(
        home: &'a Home,
        cfg: &'a Value,
        cancel: &'a CancellationToken,
    ) -> ToolContext<'a> {
        ToolContext {
            home,
            session: &home.path,
            cwd: &home.path,
            cfg,
            cancel,
            key: Some("SYNTHETIC_SECRET"),
        }
    }

    #[test]
    fn write_is_create_only_under_contention_and_requires_explicit_overwrite() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let path = temp.path().join("nested/example.txt");
        let barrier = std::sync::Barrier::new(8);
        let winners: Vec<_> = std::thread::scope(|s| {
            let jobs = (0..8)
                .map(|writer| {
                    let path = &path;
                    let barrier = &barrier;
                    s.spawn(move || {
                        barrier.wait();
                        let content = format!("candidate {writer}");
                        write(&json!({"content":content}), path, "nested/example.txt")
                            .is_ok()
                            .then_some(content)
                    })
                })
                .collect::<Vec<_>>();
            jobs.into_iter()
                .filter_map(|job| job.join().unwrap())
                .collect()
        });
        assert_eq!(winners.len(), 1);
        assert_eq!(fs::read_to_string(&path)?, winners[0]);

        fs::set_permissions(&path, Permissions::from_mode(0o751))?;
        let invalid = write(
            &json!({"content":"new","overwrite":"true"}),
            &path,
            "example.txt",
        )
        .err()
        .unwrap();
        assert!(invalid.to_string().contains("overwrite must be a boolean"));
        assert_eq!(fs::read_to_string(&path)?, winners[0]);
        let out = write(
            &json!({"content":"new","overwrite":true}),
            &path,
            "example.txt",
        )?;
        assert!(out.text.starts_with("Overwrote"));
        assert_eq!(fs::read_to_string(&path)?, "new");
        assert_eq!(fs::metadata(&path)?.mode() & 0o777, 0o751);
        Ok(())
    }

    #[tokio::test(flavor = "current_thread")]
    async fn write_never_follows_the_final_symlink() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let home = Home::at(Edition::Lightweight, temp.path())?;
        let cfg = json!({"harness_mode":"lightweight"});
        let cancel = CancellationToken::new();
        let ctx = context(&home, &cfg, &cancel);
        let target = temp.path().join("untouched.txt");
        let alias = temp.path().join("alias.txt");
        std::os::unix::fs::symlink(&target, &alias)?;
        let args = json!({"path":"alias.txt","content":"new","overwrite":true});
        assert!(ctx.run("write", Some(&args), (1, 1)).await?.failed);
        assert!(!target.exists());
        fs::write(&target, "original")?;
        assert!(ctx.run("write", Some(&args), (1, 2)).await?.failed);
        assert_eq!(fs::read_to_string(target)?, "original");
        assert!(fs::symlink_metadata(alias)?.file_type().is_symlink());
        Ok(())
    }

    #[test]
    fn edit_suggests_only_matching_lines_and_leaves_file_intact() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let path = temp.path().join("example.txt");
        let original = "irrelevant secret\n    label\n\n    label\n";
        fs::write(&path, original)?;
        let stale = edit(
            &json!({"old_text":"label\nsibling","new_text":"new"}),
            &path,
            "example.txt",
        )
        .err()
        .unwrap()
        .to_string();
        let ambiguous = edit(
            &json!({"old_text":"    label","new_text":"new"}),
            &path,
            "example.txt",
        )
        .err()
        .unwrap()
        .to_string();
        for message in [&stale, &ambiguous] {
            assert!(message.contains("Candidate lines: 2, 4."));
            assert!(message.contains("read at offset=1"));
            assert!(!message.contains("irrelevant secret"));
        }
        assert_eq!(fs::read_to_string(&path)?, original);
        let args = json!({"old_text":"    label","new_text":"    label","replace_all":true});
        let mut receipt = json!({});
        edit(&args, &path, "example.txt")?.annotate(&mut receipt);
        assert_eq!(receipt, json!({"changed":false}));
        assert_eq!(fs::read_to_string(&path)?, original);
        let args = json!({"old_text":"    label","new_text":"    replaced","replace_all":true});
        edit(&args, &path, "example.txt")?.annotate(&mut receipt);
        assert_eq!(receipt, json!({"changed":true}));
        assert_eq!(
            fs::read_to_string(&path)?,
            original.replace("label", "replaced")
        );
        Ok(())
    }

    #[test]
    fn edit_releases_its_lock_before_a_shared_descriptor_closes() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let path = temp.path().join("example.txt");
        let original = "label\nlabel\n";
        fs::write(&path, original)?;
        let guard = ExistingFile::open(&path, "example.txt", &fs::symlink_metadata(&path)?)?;
        let inherited = guard.file.try_clone()?;
        let args = json!({"old_text":"label","new_text":"new"});
        let busy = edit(&args, &path, "example.txt").err().unwrap().to_string();
        assert!(busy.contains("is busy"), "{busy}");
        drop(guard);
        let ambiguous = edit(&args, &path, "example.txt").err().unwrap().to_string();
        assert!(ambiguous.contains("Candidate lines: 1, 2."), "{ambiguous}");
        assert_eq!(fs::read_to_string(path)?, original);
        drop(inherited);
        Ok(())
    }

    #[test]
    fn replacing_a_changed_target_refuses_without_clobbering() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let path = temp.path().join("example.txt");
        let newer = temp.path().join("user-edit.txt");
        fs::write(&path, "original")?;
        let baseline = ExistingFile::open(&path, "example.txt", &fs::symlink_metadata(&path)?)?;
        fs::write(&newer, "user edit")?;
        fs::rename(newer, &path)?;
        let error = baseline
            .replace(&path, "example.txt", b"stale")
            .unwrap_err()
            .to_string();
        assert!(error.contains("changed before writing"));
        assert_eq!(fs::read_to_string(path)?, "user edit");
        Ok(())
    }

    #[tokio::test(flavor = "current_thread")]
    async fn home_hook_enforced_before_command_and_post_hook_gets_exit_code() {
        let temp = tempfile::tempdir().unwrap();
        let home = Home::at(Edition::Darkmode, temp.path()).unwrap();
        let cancel = CancellationToken::new();
        let cfg = json!({"shell_environment_policy":{"inherit":"none",
            "set":{"HOME":home.path,"PATH":"/usr/bin:/bin"}}});
        let ctx = context(&home, &cfg, &cancel);
        let hooks = home.path.join("config.json");
        let args = json!({"command":"printf not-run > marker"});
        fs::write(
            &hooks,
            json!({"hooks":{"pre_bash":["true",
            {"command":"printf ignored; printf 'SYNTHETIC_SECRET denied' >&2; exit 2"}]}})
            .to_string(),
        )
        .unwrap();
        let result = ctx.run("bash", Some(&args), (1, 1)).await.unwrap();
        assert!(result.failed);
        assert!(matches!(result.evidence, Evidence::None));
        assert_eq!(result.text, "bash: blocked by hook: [redacted] denied");
        assert!(!home.path.join("marker").exists());
        fs::write(
            &hooks,
            json!({"hooks":{"pre_bash":"cat > checked",
                    "post_bash":"cat > recorded; exit 2"}})
            .to_string(),
        )
        .unwrap();
        let command = "printf one; printf two >&2; printf three; exit 7";
        let result = ctx
            .run("bash", Some(&json!({"command":command})), (1, 2))
            .await
            .unwrap();
        assert!(result.failed);
        let mut event = json!({});
        result.annotate(&mut event);
        assert_eq!(event, json!({"exit_code":7,"timed_out":false}));
        assert!(
            result.text.starts_with("onetwothree\n[exit 7,"),
            "{}",
            result.text
        );
        let pre = read_json(&home.path.join("checked")).unwrap();
        assert_eq!(pre["event"], "pre_bash");
        assert_eq!(pre["command"], command);
        let post = read_json(&home.path.join("recorded")).unwrap();
        assert_eq!(post["event"], "post_bash");
        assert_eq!(post["exit_code"], 7);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn blocking_hook_timeout_does_not_run_command() {
        let temp = tempfile::tempdir().unwrap();
        let home = Home::at(Edition::Darkmode, temp.path()).unwrap();
        let cfg = json!({"shell_environment_policy":{"inherit":"none"}});
        let cancel = CancellationToken::new();
        fs::write(
            home.path.join("config.json"),
            json!({"hooks":{"pre_bash":{"command":"/bin/sleep 10","timeout_s":1}}}).to_string(),
        )
        .unwrap();
        let out = context(&home, &cfg, &cancel)
            .run(
                "bash",
                Some(&json!({"command":"printf bad > marker"})),
                (2, 1),
            )
            .await
            .unwrap();
        assert!(
            out.failed && out.text.contains("hook timed out"),
            "{}",
            out.text
        );
        assert!(!home.path.join("marker").exists());
    }

    #[tokio::test(flavor = "current_thread")]
    async fn capture_keeps_both_ends_of_large_output_and_observes_cancellation() {
        let temp = tempfile::tempdir().unwrap();
        let tok = CancellationToken::new();
        let mut cmd = Command::new("/bin/sh");
        cmd.env_clear().current_dir(temp.path()).args([
            "-c",
            "printf A; /bin/dd if=/dev/zero bs=1000000 count=5 2>/dev/null; printf Z",
        ]);
        let out = capture(cmd, &tok, Duration::from_secs(8), true)
            .await
            .unwrap();
        assert!(out.status.success());
        assert_eq!(out.stdout[0], b'A');
        assert_eq!(out.stdout.last(), Some(&b'Z'));
        assert!(out.stdout.len() < 4_000_080);
        assert!(
            String::from_utf8_lossy(&out.stdout[2_000_000..2_000_060])
                .contains("1000002 bytes omitted")
        );
        let mut cmd = Command::new("/bin/sh");
        cmd.env_clear()
            .current_dir(temp.path())
            .args(["-c", "/bin/sleep 10; printf gone"]);
        let fire = tok.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(100)).await;
            fire.cancel();
        });
        let result = tokio::time::timeout(
            Duration::from_secs(3),
            capture(cmd, &tok, Duration::from_secs(20), true),
        )
        .await
        .unwrap();
        assert!(result.is_err_and(|e| e.is::<Stopped>()));
    }
}
