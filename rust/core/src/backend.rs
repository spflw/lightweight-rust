//! In-process backend for native interfaces. No GUI toolkit, local server or subprocess protocol is required.

use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, TryRecvError};
use std::time::Duration;

use anyhow::{Context, Result, ensure};
use serde_json::Value;
use tokio_util::sync::CancellationToken;

use crate::config::{Home, Settings, str_at};
use crate::engine::{self, Outcome, Turn};
use crate::session::{self, Session, Surface};
use crate::{Edition, read_json, tools};

pub use crate::config::Options as TurnOptions;

#[derive(Clone)]
pub struct Backend {
    home: Home,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Connection {
    pub id: String,
    pub name: String,
    pub models: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Connections {
    pub active: String,
    pub entries: Vec<Connection>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SessionInfo {
    pub id: String,
    pub project: Option<PathBuf>,
    pub workdir: PathBuf,
    pub title: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Role {
    User,
    Assistant,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Message {
    pub role: Role,
    pub text: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Conversation {
    pub session: SessionInfo,
    pub messages: Vec<Message>,
    pub connection: String,
    pub model: Option<String>,
    pub mode: Edition,
}

#[derive(Default)]
pub struct SendTurn {
    /// The folder for a new conversation. `None` means a private workspace, not the process cwd.
    pub project: Option<PathBuf>,
    /// The exact ID or unique prefix of a saved session. Its workdir and endpoint stay bound.
    pub session: Option<String>,
    pub options: TurnOptions,
    pub message: String,
    pub attachments: Vec<PathBuf>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TurnStatus {
    Replied,
    Interrupted,
    Failed,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TurnResult {
    pub session_id: String,
    pub status: TurnStatus,
    pub text: String,
    pub model: Option<String>,
}

#[derive(Debug)]
#[non_exhaustive]
pub enum Event {
    SessionOpened {
        id: String,
        resumed: bool,
    },
    ModelCall {
        turn: u64,
    },
    TextDelta(String),
    ReasoningDelta(String),
    ToolStarted {
        name: String,
        arguments: Value,
    },
    ToolFinished {
        name: String,
        result: String,
    },
    Retry {
        attempt: Option<u64>,
        delay: Option<Duration>,
        reason: String,
    },
    ContextEdited {
        restored: bool,
    },
    CompactionStarted,
    CompactionFinished,
    CompactionFailed(String),
}

#[derive(Debug)]
pub enum Update<T> {
    Event(Event),
    Finished(Result<T>),
}

/// Poll on the GUI thread or wait from a worker. Cancellation is asynchronous: wait for `Finished` before resuming.
pub struct Operation<T> {
    rx: Receiver<Update<T>>,
    cancel: CancellationToken,
}

impl<T> Operation<T> {
    pub fn cancel(&self) {
        self.cancel.cancel();
    }
    pub fn try_recv(&self) -> Result<Update<T>, TryRecvError> {
        self.rx.try_recv()
    }
    pub fn recv_timeout(&self, duration: Duration) -> Result<Update<T>, RecvTimeoutError> {
        self.rx.recv_timeout(duration)
    }
}

impl<T> Drop for Operation<T> {
    fn drop(&mut self) {
        self.cancel();
    }
}

impl Backend {
    pub fn open(edition: Edition) -> Result<Self> {
        Ok(Self {
            home: Home::open(edition)?,
        })
    }

    /// Use an explicit data directory without modifying process environment or any other edition home.
    pub fn open_at(edition: Edition, directory: &Path) -> Result<Self> {
        Ok(Self {
            home: Home::at(edition, directory)?,
        })
    }

    pub fn edition(&self) -> Edition {
        self.home.edition
    }

    pub fn connections(&self) -> Result<Connections> {
        let settings = Settings::load(&self.home)?;
        let entries = settings
            .profiles
            .into_iter()
            .map(|(id, profile)| Connection {
                id,
                name: profile.name,
                models: profile.models,
            })
            .collect();
        Ok(Connections {
            active: settings.active,
            entries,
        })
    }

    pub fn sessions(&self) -> Result<Vec<SessionInfo>> {
        Ok(session::summaries(&self.home)?
            .into_iter()
            .map(|row| SessionInfo {
                id: row.id,
                project: row.project,
                workdir: row.cwd,
                title: row.title,
            })
            .collect())
    }

    pub fn conversation(&self, id: &str) -> Result<Conversation> {
        let session = self.find(id)?;
        let config = session.config_for(self.home.edition)?;
        let meta = read_json(&session.dir.join("session.json"))?;
        let cwd =
            PathBuf::from(str_at(&meta, "cwd").context("Saved session has no working directory")?);
        let project = if meta.get("project").is_none() {
            Some(cwd.clone())
        } else {
            str_at(&meta, "project").map(PathBuf::from)
        };
        let history = session.history()?;
        let title = str_at(&meta, "title")
            .map(str::to_owned)
            .or_else(|| {
                history
                    .iter()
                    .find(|(role, _)| role == "user")
                    .and_then(|(_, text)| session::conversation_title(text))
            })
            .unwrap_or_default();
        let messages = history
            .into_iter()
            .map(|(role, text)| Message {
                role: if role == "user" {
                    Role::User
                } else {
                    Role::Assistant
                },
                text,
            })
            .collect();
        Ok(Conversation {
            session: SessionInfo {
                id: session.id,
                workdir: str_at(&config, "workdir").map(PathBuf::from).unwrap_or(cwd),
                project,
                title,
            },
            messages,
            connection: str_at(&config, "connection_id").unwrap_or("current").into(),
            model: str_at(&config, "model").map(str::to_owned),
            mode: Edition::from_config(&config["harness_mode"]),
        })
    }

    pub fn project_trusted(&self, path: &Path) -> Result<bool> {
        session::trust(&self.home, &session::valid_folder(path)?)
    }

    pub fn set_project_trust(&self, path: &Path, trusted: bool) -> Result<()> {
        session::set_trust(&self.home, &session::valid_folder(path)?, trusted)
    }

    pub fn discover_models(
        &self,
        options: TurnOptions,
        session: Option<String>,
    ) -> Result<Operation<Vec<String>>> {
        let backend = self.clone();
        worker("model discovery", move |cancel, _| {
            let resume = session.as_deref().map(|id| backend.find(id)).transpose()?;
            runtime()?.block_on(engine::offered_for(
                &backend.home,
                &options,
                resume.as_ref(),
                &cancel,
            ))
        })
    }

    pub fn send(&self, request: SendTurn) -> Result<Operation<TurnResult>> {
        ensure!(
            !request.message.trim().is_empty() || !request.attachments.is_empty(),
            "Enter a message or attach an image"
        );
        ensure!(request.attachments.len() <= 8, "Attach up to 8 images");
        let backend = self.clone();
        worker("conversation turn", move |cancel, tx| {
            let resume = request
                .session
                .as_deref()
                .map(|id| backend.find(id))
                .transpose()?;
            let images = request
                .attachments
                .iter()
                .map(|path| tools::load_image(path, 4_000_000))
                .collect::<Result<Vec<_>>>()?;
            let outcome = runtime()?.block_on(engine::run(
                Turn {
                    home: &backend.home,
                    project: request.project.as_deref(),
                    resume: resume.as_ref(),
                    options: &request.options,
                    surface: Surface::Backend,
                    message: &request.message,
                    images: &images,
                    cancel,
                },
                &mut |value| {
                    if let Some(event) = translate(&value) {
                        let _ = tx.send(Update::Event(event));
                    }
                },
            ))?;
            Ok(result(outcome))
        })
    }

    fn find(&self, id: &str) -> Result<Session> {
        ensure!(!id.is_empty(), "A session ID is required");
        session::select(&self.home, &self.home.path, Some(id))?.context("Session not found")
    }
}

pub(crate) fn runtime() -> Result<tokio::runtime::Runtime> {
    Ok(tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?)
}

fn worker<T: Send + 'static>(
    name: &str,
    run: impl FnOnce(CancellationToken, &mpsc::Sender<Update<T>>) -> Result<T> + Send + 'static,
) -> Result<Operation<T>> {
    let (tx, rx) = mpsc::channel();
    let cancel = CancellationToken::new();
    let token = cancel.clone();
    std::thread::Builder::new()
        .name(name.into())
        .spawn(move || {
            let result = run(token, &tx);
            let _ = tx.send(Update::Finished(result));
        })
        .with_context(|| format!("Cannot start {name}"))?;
    Ok(Operation { rx, cancel })
}

fn result(outcome: Outcome) -> TurnResult {
    TurnResult {
        session_id: outcome.session.id,
        status: match outcome.status.as_str() {
            "replied" | "done" => TurnStatus::Replied,
            "interrupted" => TurnStatus::Interrupted,
            _ => TurnStatus::Failed,
        },
        text: outcome.summary,
        model: outcome.model,
    }
}

fn translate(row: &Value) -> Option<Event> {
    let text = |key: &str| row[key].as_str().unwrap_or_default().to_owned();
    let name = || text("name");
    Some(match row["type"].as_str()? {
        "session" => Event::SessionOpened {
            id: text("id"),
            resumed: row["resumed"] == true,
        },
        "model_call" => Event::ModelCall {
            turn: row["turn"].as_u64()?,
        },
        "text" => Event::TextDelta(text("delta")),
        "reasoning" => Event::ReasoningDelta(text("delta")),
        "tool_start" => Event::ToolStarted {
            name: name(),
            arguments: row["args"].clone(),
        },
        "tool_end" => Event::ToolFinished {
            name: name(),
            result: text("result"),
        },
        "retry" => Event::Retry {
            attempt: row["attempt"].as_u64(),
            reason: text("reason"),
            delay: row["delay_s"]
                .as_f64()
                .and_then(|secs| Duration::try_from_secs_f64(secs).ok()),
        },
        "context_edit" => Event::ContextEdited {
            restored: row["restored"] == true,
        },
        "compaction_start" => Event::CompactionStarted,
        "compaction" => Event::CompactionFinished,
        "compaction_failed" => Event::CompactionFailed(text("error")),
        _ => return None,
    })
}
