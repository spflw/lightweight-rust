mod commands;
mod connections;
mod terminal;

use std::fs;
use std::io::{self, IsTerminal, Read, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use anyhow::{Context, Result, ensure};
use clap::{Args, Parser, Subcommand};
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

use crate::backend::runtime;
use crate::config::{Home, Options, Settings};
use crate::engine::{self, Outcome, Turn};
use crate::provider::Stopped;
use crate::session::{self, Session, Surface};
use crate::{Edition, VERSION, expand_home};

#[derive(Parser)]
#[command(version = VERSION, about = "An agent harness that leaves the decisions to the model.", disable_help_subcommand = true)]
struct Cli {
    /// Run one task without the interactive UI; '-' reads it from standard input
    #[arg(
        short = 'p',
        long,
        value_name = "TASK",
        allow_hyphen_values = true,
        conflicts_with = "message"
    )]
    print: Option<String>,
    /// Print JSON events on stdout, including the final result
    #[arg(long, requires = "print")]
    json: bool,
    /// Continue the most recently used conversation in this directory
    #[arg(short = 'c', long = "continue")]
    latest: bool,
    /// Resume a session by exact ID or unique prefix
    #[arg(long, num_args = 0..=1, default_missing_value = "", value_name = "SESSION")]
    resume: Option<String>,
    /// Continue in a copy of the session, leaving the original unchanged
    #[arg(long, visible_alias = "fork-session", requires = "continuation")]
    fork: bool,
    #[command(flatten)]
    options: OptionArgs,
    #[command(subcommand)]
    command: Option<Action>,
    /// First message of an interactive session
    message: Option<String>,
}

#[derive(Args, Default)]
pub(crate) struct OptionArgs {
    /// Model ID for this session
    #[arg(long)]
    model: Option<String>,
    /// Model protocol: openai-responses, anthropic or openai-chat
    #[arg(long)]
    provider: Option<String>,
    /// API base URL
    #[arg(long)]
    api_base: Option<String>,
    /// Environment variable holding the API key
    #[arg(long)]
    api_key_env: Option<String>,
    /// Reasoning effort for this session
    #[arg(long, value_parser = ["none", "low", "medium", "high", "xhigh", "max"])]
    effort: Option<String>,
    /// Toolset and prompt mode (does not change the edition home)
    #[arg(long, value_enum)]
    mode: Option<Edition>,
    /// Replace the base prompt; Lightweight keeps its separate tool instructions
    #[arg(long, value_name = "FILE")]
    system_prompt: Option<String>,
    /// Select a configured connection by ID
    #[arg(long, value_name = "ID")]
    connection: Option<String>,
}

impl OptionArgs {
    pub(crate) fn options(self) -> Result<Options> {
        let prompt = self
            .system_prompt
            .map(|raw| {
                let path = raw.trim().trim_start_matches('@').trim();
                ensure!(!path.is_empty(), "System prompt file path is empty.");
                let path = expand_home(Path::new(path));
                fs::read_to_string(&path)
                    .with_context(|| format!("Cannot read system prompt file: {}", path.display()))
            })
            .transpose()?;
        Ok(Options {
            model: self.model,
            provider: self.provider,
            api_base: self.api_base,
            api_key_env: self.api_key_env,
            effort: self.effort,
            mode: self.mode,
            prompt,
            connection: self.connection,
            ignore_saved_model: false,
        })
    }
}

#[derive(Subcommand)]
enum Action {
    /// Sign in with ChatGPT / Codex (default), Gemini, or save an OpenAI / Anthropic API key
    Login {
        #[command(flatten)]
        chatgpt: crate::auth::ChatgptLoginArgs,
        #[command(subcommand)]
        service: Option<crate::auth::LoginService>,
    },
    /// Revoke the ChatGPT sign-in or remove a saved API key
    Logout {
        #[command(subcommand)]
        service: Option<crate::auth::LogoutService>,
    },
    /// Manage the local Gemini subscription router
    Gemini {
        #[command(subcommand)]
        action: crate::gemini::Action,
    },
    /// List configured MCP servers or call a tool explicitly
    Mcp {
        #[command(subcommand)]
        action: Option<crate::mcp::Action>,
    },
    /// Serve the Agent Client Protocol over stdio
    Acp,
    /// Query a local language server
    Lsp(crate::lsp::Action),
    /// List the models of the selected connection
    Models,
    /// List, add, test or choose a default connection
    Connections {
        #[command(subcommand)]
        action: Option<connections::Action>,
    },
    /// Show the current connection and whether a key is available
    Status,
    /// Check local settings without contacting a provider
    Doctor,
    /// Show or set whether this project's instructions are included in new sessions
    Trust {
        #[arg(value_parser = ["show", "allow", "deny"], default_value = "show")]
        action: String,
    },
    /// List, export or delete saved sessions
    Sessions {
        #[arg(value_parser = ["list", "export", "rm"], default_value = "list")]
        action: String,
        id: Option<String>,
        #[arg(long)]
        all: bool,
        #[arg(long, default_value_t = 30)]
        limit: usize,
        #[arg(short, long)]
        output: Option<PathBuf>,
        #[arg(long)]
        html: bool,
        #[arg(short, long)]
        yes: bool,
    },
}

pub fn main(edition: Edition) -> ExitCode {
    use clap::{ArgGroup, CommandFactory, FromArgMatches};
    let home = match Home::open(edition) {
        Ok(home) => home,
        Err(err) => return fail(err, false),
    };
    let name = edition.name();
    let args = Cli::command()
        .name(name)
        .bin_name(name)
        .group(
            ArgGroup::new("continuation")
                .args(["latest", "resume"])
                .multiple(true),
        )
        .get_matches();
    let cli = Cli::from_arg_matches(&args).unwrap_or_else(|err| err.exit());
    let json_out = cli.json;
    match run(&home, cli) {
        Ok(code) => code.into(),
        Err(err) => fail(err, json_out),
    }
}

pub(crate) fn fail(err: anyhow::Error, json_out: bool) -> ExitCode {
    if err.is::<Stopped>() {
        return 130.into();
    }
    eprintln!("{err:#}");
    if json_out {
        println!(
            "{}",
            json!({"type":"result","status":"error","summary":err.to_string()})
        );
    }
    2.into()
}

fn run(home: &Home, cli: Cli) -> Result<u8> {
    let cwd = std::env::current_dir()?.canonicalize()?;
    let options = cli.options.options()?;
    ensure!(
        options.mode.is_none_or(|mode| mode == home.edition),
        "Launch the other edition to use its mode"
    );
    match cli.command {
        Some(Action::Login { chatgpt, service }) => {
            return match service {
                None => crate::auth::login_chatgpt(home, chatgpt),
                Some(crate::auth::LoginService::Chatgpt(args)) => {
                    crate::auth::login_chatgpt(home, args)
                }
                Some(crate::auth::LoginService::Gemini(args)) => crate::gemini::login(home, args),
                Some(crate::auth::LoginService::Openai(args)) => crate::auth::login_api_key(
                    home,
                    crate::config::RESPONSES,
                    "OPENAI_API_KEY",
                    args,
                ),
                Some(crate::auth::LoginService::Anthropic(args)) => crate::auth::login_api_key(
                    home,
                    crate::config::ANTHROPIC,
                    "ANTHROPIC_API_KEY",
                    args,
                ),
            };
        }
        Some(Action::Logout { service }) => {
            return match service {
                None | Some(crate::auth::LogoutService::Chatgpt) => {
                    crate::auth::logout_chatgpt(home)
                }
                Some(crate::auth::LogoutService::Openai { key_env }) => {
                    crate::auth::logout_api_key(
                        home,
                        "OpenAI",
                        key_env.as_deref().unwrap_or("OPENAI_API_KEY"),
                    )
                }
                Some(crate::auth::LogoutService::Anthropic { key_env }) => {
                    crate::auth::logout_api_key(
                        home,
                        "Anthropic",
                        key_env.as_deref().unwrap_or("ANTHROPIC_API_KEY"),
                    )
                }
            };
        }
        Some(Action::Gemini { action }) => return crate::gemini::run(home, action),
        Some(Action::Mcp { action }) => {
            return crate::mcp::run(home, &cwd, action.unwrap_or(crate::mcp::Action::List));
        }
        #[cfg(unix)]
        Some(Action::Acp) => return crate::acp::run(home, options),
        #[cfg(windows)]
        Some(Action::Acp) => anyhow::bail!("ACP stdio is not supported in this Windows preview."),
        Some(Action::Lsp(action)) => return crate::lsp::run(&cwd, action),
        Some(Action::Models) => {
            for model in discover(home, None, &options)? {
                println!("{model}");
            }
            return Ok(0);
        }
        Some(Action::Connections { action }) => return connections::run(home, action),
        Some(Action::Status | Action::Doctor) => {
            show_settings(home, &options)?;
            return Ok(0);
        }
        Some(Action::Trust { action }) => {
            if action != "show" {
                session::set_trust(home, &cwd, action == "allow")?;
            }
            println!(
                "{}",
                if session::trust(home, &cwd)? {
                    "trusted"
                } else {
                    "not trusted"
                }
            );
            return Ok(0);
        }
        Some(Action::Sessions {
            action,
            id,
            all,
            limit,
            output,
            html,
            yes,
        }) => {
            if action == "list" {
                let rows: Vec<_> = session::summaries(home)?
                    .into_iter()
                    .filter(|row| all || row.cwd == cwd)
                    .take(limit)
                    .collect();
                if rows.is_empty() {
                    println!(
                        "{}",
                        if all {
                            "No sessions yet."
                        } else {
                            "No sessions here yet."
                        }
                    );
                }
                for row in rows {
                    let where_ = if all {
                        format!("  {}", row.cwd.display())
                    } else {
                        String::new()
                    };
                    println!("{}  {}{}", row.id, row.title, where_);
                }
                return Ok(0);
            }
            let id = id
                .as_deref()
                .filter(|id| !id.is_empty())
                .context("Specify a session ID")?;
            let selected = session::select(home, &cwd, Some(id))?.context("No matching session")?;
            selected.config_for(home.edition)?;
            if action == "export" {
                let html = html
                    || output
                        .as_deref()
                        .and_then(Path::extension)
                        .and_then(|ext| ext.to_str())
                        .is_some_and(|e| matches!(e.to_ascii_lowercase().as_str(), "html" | "htm"));
                let text = export(&selected, html)?;
                if let Some(path) = output {
                    fs::write(&path, text)?;
                    println!("Exported to {}", path.display());
                } else {
                    print!("{text}");
                }
            } else {
                if !yes {
                    print!("Delete session {}? [y/N] ", selected.id);
                    io::stdout().flush()?;
                    let mut answer = String::new();
                    io::stdin().read_line(&mut answer)?;
                    if !answer.trim().eq_ignore_ascii_case("y") {
                        return Ok(1);
                    }
                }
                selected.remove(home)?;
                println!("Deleted {}", selected.id);
            }
            return Ok(0);
        }
        None => (),
    }
    let task = cli
        .print
        .map(|mut task| -> Result<String> {
            if task.trim() == "-" {
                task.clear();
                io::stdin().read_to_string(&mut task)?;
            }
            ensure!(
                !task.trim().is_empty(),
                "No task: give it after -p, or use `-p -` and write it to standard input."
            );
            Ok(task)
        })
        .transpose()?;
    let mut selected = if let Some(id) = cli.resume.as_deref().filter(|id| !id.is_empty()) {
        session::select(home, &cwd, Some(id))?
    } else if cli.latest || cli.resume.is_some() {
        if task.is_none() && !cli.latest {
            terminal::pick_session(home, &cwd)?
        } else {
            let selected = session::latest(home, &cwd, task.is_none())?;
            if selected.is_none() {
                eprintln!("No earlier session in this directory; starting a new one.");
            }
            selected
        }
    } else {
        None
    };
    if cli.fork {
        let src = selected.as_ref().context("No session to fork")?;
        src.config_for(home.edition)?;
        selected = Some(src.branch(home)?);
    }
    if let Some(task) = task {
        let out = run_turn(
            home,
            &cwd,
            selected.as_ref(),
            &options,
            Surface::Headless,
            task.trim(),
            &mut |e| {
                if cli.json {
                    println!("{e}");
                    let _ = io::stdout().flush();
                } else if e["type"] == "tool_start" {
                    eprintln!("{}", tool_activity(&e));
                }
            },
        )?;
        let code = exit_status(&out);
        if !cli.json && !out.summary.is_empty() {
            if code == 0 {
                println!("{}", out.summary);
            } else {
                eprintln!("{}", out.summary);
            }
        }
        Ok(code)
    } else {
        if home.edition == Edition::Darkmode
            && selected.is_none()
            && io::stdin().is_terminal()
            && io::stdout().is_terminal()
            && options.connection.is_none()
            && options.provider.is_none()
            && options.api_base.is_none()
            && options.api_key_env.is_none()
            && Settings::load(home)?.needs_setup(home)?
        {
            match connections::wizard(home, true)? {
                Some(0) => (),
                other => return Ok(other.unwrap_or(0)),
            }
        }
        terminal::run(home, &cwd, selected, options, cli.message)
    }
}

fn show_settings(home: &Home, options: &Options) -> Result<()> {
    let settings = Settings::load(home)?;
    let cfg = settings.effective(home, options, false)?;
    let id = cfg["connection_id"].as_str().unwrap_or("current");
    let connection = settings.profiles.get(id).map_or(id, |p| p.name.as_str());
    println!(
        "{} {VERSION}\nHome: {}\nConnection: {connection}\nProvider: {}\nModel: {}",
        home.edition.label(),
        home.path.display(),
        crate::config::kind(&cfg),
        cfg["model"].as_str().unwrap_or("Auto model")
    );
    match settings.credential_status(home, &cfg) {
        Ok(crate::config::CredentialStatus::Chatgpt) => {
            println!("Using ChatGPT plan sign-in. Usage: https://chatgpt.com/settings/usage");
        }
        Ok(crate::config::CredentialStatus::ApiKey) => println!("API key configured"),
        Ok(crate::config::CredentialStatus::None) => println!("No API key required"),
        Err(err) => println!("Credentials: {err}"),
    }
    for line in crate::auth::status_lines(home) {
        println!("{line}");
    }
    Ok(())
}

async fn interruptible<F, Fut, T>(run: F) -> Result<T>
where
    F: FnOnce(CancellationToken) -> Fut,
    Fut: std::future::Future<Output = T>,
{
    let cancel = CancellationToken::new();
    #[cfg(unix)]
    let mut interrupt = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::interrupt())?;
    #[cfg(windows)]
    let mut interrupt = tokio::signal::windows::ctrl_c()?;
    let job = run(cancel.clone());
    tokio::pin!(job);
    loop {
        tokio::select! { out = &mut job => return Ok(out), _ = interrupt.recv() => cancel.cancel() }
    }
}

fn discover(home: &Home, selected: Option<&Session>, options: &Options) -> Result<Vec<String>> {
    runtime()?.block_on(interruptible(|cancel| async move {
        engine::offered_for(home, options, selected, &cancel).await
    }))?
}

fn run_turn(
    home: &Home,
    cwd: &Path,
    resume: Option<&Session>,
    options: &Options,
    surface: Surface,
    message: &str,
    emit: &mut dyn FnMut(Value),
) -> Result<Outcome> {
    let expanded = if message.starts_with('/') {
        let (dir, trusted) = if let Some(saved) = resume {
            let cfg = saved.config_for(home.edition)?;
            (
                saved.working_dir(&cfg)?,
                cfg["project_instructions"] == true,
            )
        } else {
            (cwd.to_owned(), session::trust(home, cwd)?)
        };
        commands::expand(home, &dir, trusted, message)
    } else {
        None
    };
    let message = expanded.as_deref().unwrap_or(message);
    runtime()?.block_on(interruptible(|cancel| {
        engine::run(
            Turn {
                home,
                project: Some(cwd),
                resume,
                options,
                surface,
                message,
                images: &[],
                cancel,
            },
            emit,
        )
    }))?
}

fn exit_status(out: &Outcome) -> u8 {
    match out.status.as_str() {
        "error" | "stopped_usage_limit" => 1,
        "interrupted" => 130,
        _ => 0,
    }
}

fn tool_activity(e: &Value) -> &str {
    e["args"]["description"]
        .as_str()
        .or(e["name"].as_str())
        .unwrap_or_default()
}

fn export(selected: &Session, html: bool) -> Result<String> {
    let history = selected.history()?;
    let heading = |role: &str| if role == "user" { "You" } else { "Model" };
    if html {
        let mut out = format!(
            "<!doctype html><meta charset=\"utf-8\"><title>Freehand session {}</title>\n",
            selected.id
        );
        let escape = |text: &str| {
            text.replace('&', "&amp;")
                .replace('<', "&lt;")
                .replace('>', "&gt;")
        };
        for (role, text) in history {
            out.push_str(&format!(
                "<h2>{}</h2><pre>{}</pre>\n",
                heading(&role),
                escape(&text)
            ));
        }
        Ok(out)
    } else {
        let mut out = format!("# Freehand session `{}`\n\n", selected.id);
        for (role, text) in history {
            out.push_str(&format!("## {}\n\n{text}\n\n", heading(&role)));
        }
        Ok(out)
    }
}
