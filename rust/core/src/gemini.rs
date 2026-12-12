//! Sign-in and subscription metadata via a local Gemini subscription router.
use std::ffi::OsString;
use std::path::PathBuf;
use std::process::Command;
use std::time::Duration;

use anyhow::{Context, Result, ensure};
use clap::{Args, Subcommand};
use reqwest::Url;
use serde_json::{Value, json};

use crate::config::{Home, Settings, base};
use crate::session;

const ID: &str = "gemini-subscription";
const KEY: &str = "GEMINI_SUB_PROXY_API_KEY";

#[derive(Args)]
pub(crate) struct LoginArgs {
    #[arg(long)]
    pub(crate) router: Option<PathBuf>,
    #[arg(long)]
    pub(crate) manual: bool,
    #[arg(long, default_value_t = 8317, value_parser = clap::value_parser!(u16).range(1..))]
    pub(crate) port: u16,
    #[arg(long)]
    pub(crate) default: bool,
}

#[derive(Subcommand)]
pub(crate) enum Action {
    /// Run the installed router in the foreground, bound to loopback
    Serve {
        #[arg(long)]
        router: Option<PathBuf>,
    },
    /// Show detected plans, five-hour and weekly quotas, and available models
    Usage {
        #[arg(long)]
        json: bool,
    },
}

fn router(home: &Home, override_path: Option<PathBuf>) -> Command {
    let exe = override_path
        .map(PathBuf::into_os_string)
        .or_else(|| std::env::var_os("FREEHAND_GEMINI_ROUTER"))
        .unwrap_or_else(|| OsString::from("gemini-sub-proxy"));
    let mut command = Command::new(exe);
    command.env(
        "GEMINI_SUB_PROXY_STORE",
        home.path.join("gemini-accounts.json"),
    );
    command
}

pub(crate) fn login(home: &Home, action: LoginArgs) -> Result<u8> {
    let LoginArgs {
        router: program,
        manual,
        port,
        default,
    } = action;
    let mut command = router(home, program);
    command.arg("login");
    if manual {
        command.arg("--manual");
    }
    let status = command
        .status()
        .context("Cannot start gemini-sub-proxy; set FREEHAND_GEMINI_ROUTER or --router")?;
    if !status.success() {
        return Ok(1);
    }
    let mut config =
        json!({"provider":"openai-chat", "api_base":format!("http://127.0.0.1:{port}/v1")});
    if std::env::var_os(KEY).is_some_and(|value| !value.is_empty()) {
        config["api_key_env"] = json!(KEY);
    } else {
        config["auth"] = json!("none");
    }
    session::update_settings(home, |settings| {
        let connections = settings.entry("connections").or_insert_with(|| json!({}));
        let connections = connections
            .as_object_mut()
            .context("connections must be an object")?;
        connections.insert(
            ID.into(),
            json!({"name":"Gemini subscription", "config":config}),
        );
        if default {
            settings.insert("active_connection".into(), json!(ID));
        }
        Ok(())
    })?;
    println!(
        "Gemini connection saved. Start the router with `{} gemini serve`.",
        home.edition.name()
    );
    Ok(0)
}

pub(crate) fn run(home: &Home, action: Action) -> Result<u8> {
    let settings = Settings::load(home)?;
    let profile = settings
        .profiles
        .get(ID)
        .context("Sign in with `login gemini` first")?;
    let url = Url::parse(base(&profile.cfg)).context("Invalid Gemini router address")?;
    ensure!(
        url.scheme() == "http"
            && url.host_str() == Some("127.0.0.1")
            && url.path() == "/v1"
            && url.username().is_empty()
            && url.password().is_none()
            && url.query().is_none()
            && url.fragment().is_none(),
        "The Gemini subscription router must use http://127.0.0.1:PORT/v1"
    );
    match action {
        Action::Serve { router: program } => {
            let port = url
                .port_or_known_default()
                .context("Invalid Gemini router port")?;
            let status = router(home, program)
                .args(["serve", "--addr", &format!("127.0.0.1:{port}")])
                .status()
                .context("Cannot start gemini-sub-proxy; set FREEHAND_GEMINI_ROUTER or --router")?;
            Ok(u8::from(!status.success()))
        }
        Action::Usage { json } => {
            let usage = crate::backend::runtime()?.block_on(async {
                let cred = settings.credential_async(home, &profile.cfg).await?;
                fetch(url, cred.token.as_deref()).await
            })?;
            if json {
                println!("{}", serde_json::to_string_pretty(&usage)?);
            } else {
                for account in crate::config::list(&usage["accounts"]) {
                    let tier = account["tier"].as_str().unwrap_or("unknown");
                    let label = if account["enabled"] == false {
                        "disabled"
                    } else if account["cooling"] == true {
                        "cooling down"
                    } else {
                        "enabled"
                    };
                    println!("Gemini · {} · {label}", safe(tier));
                    if let Some(buckets) = account["windows"].as_object() {
                        for (name, bucket) in buckets {
                            for window in ["5h", "weekly"] {
                                if let Some(percent) = bucket[window]["remaining"].as_f64() {
                                    let reset = bucket[window]["reset_time"]
                                        .as_str()
                                        .map(|s| format!(" · resets {}", safe(s)))
                                        .unwrap_or_default();
                                    println!(
                                        "  {} {window}: {percent:.1}% remaining{reset}",
                                        safe(name)
                                    );
                                }
                            }
                        }
                    }
                    let models = crate::config::models(&account["available_models"]);
                    if !models.is_empty() {
                        println!("  Models: {}", models.join(", "));
                    }
                }
                if crate::config::list(&usage["accounts"]).is_empty() {
                    println!("No Gemini accounts reported by the router.");
                }
            }
            Ok(0)
        }
    }
}

async fn fetch(mut url: Url, key: Option<&str>) -> Result<Value> {
    const MAX: usize = 2_000_000;
    url.set_path("/accounts");
    let client = reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(10))
        .build()?;
    let mut request = client.get(url);
    if let Some(key) = key {
        request = request.bearer_auth(key);
    }
    let mut response = request
        .send()
        .await
        .context("Cannot reach the local Gemini router")?;
    ensure!(
        response.status().is_success(),
        "Gemini router returned HTTP {}",
        response.status().as_u16()
    );
    let mut data = Vec::new();
    while let Some(chunk) = response.chunk().await? {
        ensure!(
            data.len().saturating_add(chunk.len()) <= MAX,
            "Gemini account response is too large"
        );
        data.extend_from_slice(&chunk);
    }
    let raw: Value = serde_json::from_slice(&data).context("Invalid Gemini account response")?;
    let rows = raw["accounts"]
        .as_array()
        .context("Missing Gemini accounts")?;
    let accounts: Vec<_> = rows.iter().map(|account| {
        let mut windows = serde_json::Map::new();
        if let Some(buckets) = account["quota_summary"].as_object() {
            for (name, bucket) in buckets {
                let mut values = serde_json::Map::new();
                for window in ["5h", "weekly"] {
                    if let Some(percent) = bucket[window]["remaining"].as_f64().filter(|p| (0.0..=100.0).contains(p)) {
                        values.insert(window.into(), json!({"remaining":percent,
                            "reset_time":bucket[window]["reset_time"].as_str().map(safe)}));
                    }
                }
                if !values.is_empty() { windows.insert(safe(name), json!(values)); }
            }
        }
        json!({"tier":account["tier_id"].as_str().map(safe), "enabled":account["enabled"].as_bool(),
            "cooling":account["cooling"].as_bool(), "windows":windows,
            "available_models":crate::config::models(&account["available_models"])})
    }).collect();
    Ok(json!({"accounts":accounts}))
}

fn safe(s: &str) -> String {
    s.chars().filter(|c| !c.is_control()).take(200).collect()
}
