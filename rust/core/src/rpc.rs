use std::path::Path;
use std::process::Stdio;
use std::time::Duration;

use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};

pub(crate) const MAX_MESSAGE: usize = 16 * 1024 * 1024;

#[derive(Clone, Copy)]
pub(crate) enum Frame {
    Line,
    ContentLength,
}

pub(crate) struct Peer {
    child: Child,
    input: ChildStdin,
    output: BufReader<ChildStdout>,
    frame: Frame,
    id: u64,
    timeout: Duration,
}

pub(crate) fn command(exe: &str, args: &[String], cwd: &Path) -> Command {
    let mut cmd = Command::new(exe);
    cmd.args(args).current_dir(cwd).kill_on_drop(true);
    for (name, _) in std::env::vars_os() {
        let upper = name.to_string_lossy().to_ascii_uppercase();
        if ["KEY", "TOKEN", "SECRET", "PASSWORD"]
            .iter()
            .any(|s| upper.contains(s))
        {
            cmd.env_remove(name);
        }
    }
    cmd
}

impl Peer {
    pub(crate) fn open(mut command: Command, frame: Frame, timeout: Duration) -> Result<Self> {
        let mut child = command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .context("Could not start protocol subprocess")?;
        let input = child.stdin.take().context("No subprocess stdin")?;
        let output = BufReader::new(child.stdout.take().context("No subprocess stdout")?);
        Ok(Self {
            child,
            input,
            output,
            frame,
            id: 0,
            timeout,
        })
    }

    async fn send(&mut self, value: Value) -> Result<()> {
        let mut raw = serde_json::to_vec(&value)?;
        ensure!(raw.len() <= MAX_MESSAGE, "Protocol request exceeds 16 MiB");
        if matches!(self.frame, Frame::ContentLength) {
            let mut packed = format!("Content-Length: {}\r\n\r\n", raw.len()).into_bytes();
            packed.append(&mut raw);
            raw = packed;
        } else {
            raw.push(b'\n');
        }
        self.input.write_all(&raw).await?;
        self.input.flush().await?;
        Ok(())
    }

    pub(crate) async fn notify(&mut self, method: &str, params: Value) -> Result<()> {
        let timeout = self.timeout;
        tokio::time::timeout(
            timeout,
            self.send(json!({"jsonrpc":"2.0","method":method,"params":params})),
        )
        .await
        .context("Protocol notification timed out")?
    }

    pub(crate) async fn call(&mut self, method: &str, params: Value) -> Result<Value> {
        self.id += 1;
        let id = self.id;
        let frame = self.frame;
        let timeout = self.timeout;
        tokio::time::timeout(timeout, async {
            self.send(json!({"jsonrpc":"2.0","id":id,"method":method,"params":params}))
                .await?;
            loop {
                let msg = receive(&mut self.output, frame).await?;
                if msg["method"].is_string()
                    && let Some(id) = msg.get("id")
                {
                    self.send(json!({"jsonrpc":"2.0","id":id,
                        "error":{"code":-32601,"message":"Client method not supported"}}))
                        .await?;
                } else if msg["id"] == id {
                    return result(msg);
                }
            }
        })
        .await
        .context("Protocol request timed out")?
    }

    pub(crate) async fn close(mut self) {
        let _ = self.child.kill().await;
    }
}

pub(crate) fn result(mut msg: Value) -> Result<Value> {
    ensure!(msg["jsonrpc"] == "2.0", "Invalid JSON-RPC response");
    if !msg["error"].is_null() {
        anyhow::bail!(
            "Protocol request failed (JSON-RPC {})",
            msg["error"]["code"].as_i64().unwrap_or(-32603)
        );
    }
    msg.as_object_mut()
        .and_then(|obj| obj.remove("result"))
        .context("JSON-RPC response did not have a result")
}

async fn bounded_line(input: &mut (impl AsyncBufRead + Unpin), cap: usize) -> Result<Vec<u8>> {
    let mut line = Vec::new();
    input
        .take((cap + 1) as u64)
        .read_until(b'\n', &mut line)
        .await?;
    ensure!(!line.is_empty(), "Protocol subprocess closed the stream");
    ensure!(line.len() <= cap, "Protocol frame exceeds its size limit");
    Ok(line)
}

async fn receive(input: &mut (impl AsyncBufRead + Unpin), frame: Frame) -> Result<Value> {
    let bytes = match frame {
        Frame::Line => bounded_line(input, MAX_MESSAGE).await?,
        Frame::ContentLength => {
            let mut length = None;
            let mut headers = 0;
            loop {
                let raw = bounded_line(input, 8192).await?;
                headers += raw.len();
                ensure!(headers <= 8192, "LSP header block is too large");
                if raw == b"\r\n" || raw == b"\n" {
                    break;
                }
                let header = std::str::from_utf8(&raw)?;
                if let Some((name, value)) = header.split_once(':')
                    && name.eq_ignore_ascii_case("Content-Length")
                {
                    ensure!(length.is_none(), "Duplicate LSP Content-Length");
                    length = Some(value.trim().parse::<usize>()?);
                }
            }
            let size = length.context("Missing LSP Content-Length")?;
            ensure!(size <= MAX_MESSAGE, "LSP body exceeds 16 MiB");
            let mut body = vec![0; size];
            input.read_exact(&mut body).await?;
            body
        }
    };
    serde_json::from_slice(&bytes).context("Invalid JSON-RPC message")
}
