use std::io::{self, IsTerminal, Write};

use anyhow::{Result, ensure};
use clap::Subcommand;
use serde_json::json;

use super::{interruptible, runtime};
use crate::config::{self, ANTHROPIC, CHAT, Home, RESPONSES, Settings, base_url, is_loopback};

#[derive(Subcommand)]
pub(super) enum Action {
    /// List profile IDs and local readiness, without making a network request
    List,
    /// Add a connection interactively
    Setup,
    /// Check only this profile's live model-list endpoint (does not send a prompt)
    Test { id: String },
    /// Use this profile, optionally with a specific model, for new conversations
    Default { id: String, model: Option<String> },
}

pub(super) fn run(home: &Home, action: Option<Action>) -> Result<u8> {
    match action.unwrap_or(Action::List) {
        Action::List => {
            let settings = Settings::load(home)?;
            for (id, profile) in &settings.profiles {
                let tag = if *id == settings.active {
                    " · default"
                } else {
                    ""
                };
                let state = settings
                    .profile_indicator(home, id)
                    .unwrap_or_else(|_| "not available".into());
                let id = safe(id);
                let name = safe(&profile.name);
                println!("{id}  {name}  {state}{tag}");
            }
            if !settings.profiles.contains_key(&settings.active) {
                println!("Default profile {} is missing.", safe(&settings.active));
            }
            Ok(0)
        }
        Action::Setup => {
            ensure!(
                io::stdin().is_terminal() && io::stdout().is_terminal(),
                "Connection setup needs an interactive terminal; see providers.toml for non-interactive configuration"
            );
            Ok(wizard(home, false)?.unwrap_or(0))
        }
        Action::Test { id } => {
            test(home, &id)?;
            Ok(0)
        }
        Action::Default { id, model } => {
            let settings = Settings::load(home)?;
            if let Some(model) = model {
                settings.make_default_model(home, &id, &model)?;
                println!(
                    "Default for new conversations: {} ({})",
                    safe(&model),
                    safe(&id)
                );
            } else {
                settings.make_default(home, &id)?;
                println!("Default for new conversations: {}.", safe(&id));
            }
            Ok(0)
        }
    }
}

fn safe(value: &str) -> String {
    value
        .chars()
        .filter(|ch| config::display_char(*ch))
        .collect()
}

fn read(prompt: &str) -> Result<Option<String>> {
    print!("{prompt}");
    io::stdout().flush()?;
    let mut line = String::new();
    if io::stdin().read_line(&mut line)? == 0 {
        return Ok(None);
    }
    Ok(Some(line.trim().into()))
}

fn read_or(label: &str, fallback: &str) -> Result<Option<String>> {
    Ok(read(&format!("{label} [{fallback}]: "))?.map(|answer| {
        if answer.is_empty() {
            fallback.into()
        } else {
            answer
        }
    }))
}

fn yes(answer: Option<String>) -> bool {
    answer.is_some_and(|s| s.eq_ignore_ascii_case("y") || s.eq_ignore_ascii_case("yes"))
}

pub(super) fn wizard(home: &Home, first_run: bool) -> Result<Option<u8>> {
    println!("Choose a connection for {}:", home.edition.name());
    if first_run {
        println!(
            "This becomes the default for new conversations. No request is sent until you choose."
        );
    }
    println!("  1. Sign in with ChatGPT / Codex");
    println!("  2. Local OpenAI-compatible server");
    println!("  3. Custom API endpoint");
    println!("  4. Exit without setup");
    let local = loop {
        let choice = read("Connection [1–4]: ")?;
        match choice.as_deref() {
            None | Some("" | "4" | "q") => return Ok(None),
            Some("1") => {
                let activate = first_run || yes(read("Default for new conversations? [y/N]: ")?);
                return crate::auth::setup_chatgpt(home, activate).map(Some);
            }
            Some("2") => break true,
            Some("3") => break false,
            _ => println!("Choose 1, 2, 3 or 4."),
        }
    };
    let protocol = if local {
        CHAT
    } else {
        println!("  1. Chat Completions (OpenAI-compatible)");
        println!("  2. OpenAI Responses");
        println!("  3. Anthropic Messages");
        match read_or("API protocol (1–3)", "1")?.as_deref() {
            Some("1") => CHAT,
            Some("2") => RESPONSES,
            Some("3") => ANTHROPIC,
            None => return Ok(None),
            _ => anyhow::bail!("Choose an API protocol from 1 to 3"),
        }
    };
    let address = if local {
        read_or("Base URL", "http://127.0.0.1:11434/v1")?
    } else {
        read("Full HTTP(S) API base URL: ")?
    };
    let Some(address) = address.filter(|s| !s.is_empty()) else {
        return Ok(None);
    };
    let url = base_url(&address)?;
    if local {
        ensure!(
            is_loopback(&url),
            "For a remote host, use Custom API endpoint"
        );
    }
    let Some(model) = read("Model ID (Enter to discover when needed): ")? else {
        return Ok(None);
    };
    let selector = if local {
        String::new()
    } else {
        let Some(selector) = read("API key variable name, not the key (Enter for no key): ")?
        else {
            return Ok(None);
        };
        ensure!(
            !selector.starts_with("FREEHAND_TOML_"),
            "Use your own environment variable for the API key"
        );
        ensure!(
            selector.is_empty() || url.scheme() == "https" || is_loopback(&url),
            "An API key requires HTTPS or a loopback endpoint"
        );
        selector
    };
    let settings = Settings::load(home)?;
    let fallback_name = if local { "Local model" } else { "Custom API" };
    let Some(name) = read_or("Profile name", fallback_name)? else {
        return Ok(None);
    };
    let seed = if local { "local" } else { "custom" };
    let mut next_id = seed.to_owned();
    for suffix in 2..=101 {
        if !settings.profiles.contains_key(&format!("toml-{next_id}")) {
            break;
        }
        next_id = format!("{seed}-{suffix}");
    }
    let Some(id) = read_or("Profile ID", &next_id)? else {
        return Ok(None);
    };
    let mut cfg = json!({
        "provider":protocol,
        "api_base":url.as_str().trim_end_matches('/'),
        "auth":if selector.is_empty() {"none"} else {"api_key"}
    });
    if !model.is_empty() {
        cfg["model"] = json!(model);
    }
    if !selector.is_empty() {
        cfg["api_key_env"] = json!(selector);
    }
    let activate = first_run || yes(read("Default for new conversations? [y/N]: ")?);
    let id = config::add_provider(home, &id, &name, &cfg, !activate)?;
    println!("Saved profile {id} in providers.toml.");
    if activate {
        Settings::load(home)?.make_default(home, &id)?;
        println!("Default for new conversations: {id}.");
    }
    if yes(read(&format!("Test {id} now (model list only)? [y/N]: "))?)
        && let Err(err) = test(home, &id)
    {
        eprintln!("Connection test failed: {err}. The profile is saved.");
    }
    Ok(Some(0))
}

fn test(home: &Home, id: &str) -> Result<()> {
    let models = runtime()?.block_on(interruptible(|cancel| async move {
        config::discover_profile(home, id, &cancel).await
    }))??;
    let count = models.len();
    println!("{}: live model list returned {count} model(s).", safe(id));
    Ok(())
}
