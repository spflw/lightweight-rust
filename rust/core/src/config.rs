use std::collections::BTreeMap;
#[cfg(unix)]
use std::fs::DirBuilder;
use std::fs::{self, File};
use std::io::Read;
#[cfg(unix)]
use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::LazyLock;
use std::time::Duration;

use anyhow::{Context, Result, bail, ensure};
use reqwest::Url;
use serde_json::{Map, Value, json};
use tokio_util::sync::CancellationToken;
use zeroize::Zeroize;

pub(crate) use crate::provider::DiscoveredModel;
use crate::provider::{Gateway, HttpError, MAX_DISCOVERED_MODELS, Stopped};
use crate::{Edition, expand_home, hash, read_json};

mod catalog;
pub(crate) use catalog::{CatalogResult, catalog_candidates, discover_catalog};

pub(crate) const RESPONSES: &str = "openai-responses";
pub(crate) const CHAT: &str = "openai-chat";
pub(crate) const ANTHROPIC: &str = "anthropic";
pub(crate) const CHATGPT_MODEL_WINDOWS: &str = "chatgpt-model-windows.json";

#[derive(Clone)]
pub(crate) struct Home {
    pub(crate) path: PathBuf,
    pub(crate) edition: Edition,
}

impl Home {
    pub(crate) fn open(edition: Edition) -> Result<Self> {
        let key = format!("{}_HOME", edition.name().to_uppercase());
        let path = [key.as_str(), "FREEHAND_HOME"]
            .into_iter()
            .find_map(|key| std::env::var_os(key).filter(|v| !v.is_empty()))
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(format!("~/.{}", edition.name())));
        Self::at(edition, &path)
    }

    pub(crate) fn at(edition: Edition, path: &Path) -> Result<Self> {
        let path = expand_home(path);
        ensure!(!path.starts_with("~"), "No home directory available");
        #[cfg(windows)]
        crate::windows::private_dir(&path)?;
        #[cfg(unix)]
        DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&path)
            .with_context(|| format!("Cannot create {} home", edition.name()))?;
        let path = path.canonicalize()?;
        #[cfg(unix)]
        {
            let permissions = fs::metadata(&path)?;
            ensure!(
                permissions.uid() == unsafe { libc::geteuid() },
                "The edition home must belong to you"
            );
            if permissions.mode() & 0o077 != 0 {
                fs::set_permissions(&path, fs::Permissions::from_mode(0o700))?;
            }
        }
        Ok(Self { path, edition })
    }
}

pub(crate) fn str_at<'a>(value: &'a Value, key: &str) -> Option<&'a str> {
    value
        .get(key)
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
}

pub(crate) fn list(value: &Value) -> &[Value] {
    value.as_array().map(Vec::as_slice).unwrap_or_default()
}

pub(crate) fn kind(cfg: &Value) -> &str {
    str_at(cfg, "provider").unwrap_or(RESPONSES)
}

fn official(kind: &str) -> Option<(&'static str, &'static str)> {
    match kind {
        RESPONSES => Some(("https://api.openai.com/v1", "OPENAI_API_KEY")),
        ANTHROPIC => Some(("https://api.anthropic.com", "ANTHROPIC_API_KEY")),
        _ => None,
    }
}

pub(crate) fn base(cfg: &Value) -> &str {
    str_at(cfg, "api_base")
        .or_else(|| official(kind(cfg)).map(|p| p.0))
        .unwrap_or("")
        .trim_end_matches('/')
}

pub(crate) fn base_url(raw: &str) -> Result<Url> {
    let url = Url::parse(raw).map_err(|_| anyhow::anyhow!("Set a valid HTTP(S) API base URL"))?;
    ensure!(
        matches!(url.scheme(), "http" | "https")
            && url.host().is_some()
            && url.username().is_empty()
            && url.password().is_none()
            && url.query().is_none()
            && url.fragment().is_none(),
        "Set an HTTP(S) base URL without credentials, query or fragment"
    );
    Ok(url)
}

pub(crate) fn is_loopback(url: &Url) -> bool {
    url.host_str() == Some("localhost")
        || url.host_str().is_some_and(|host| {
            host.trim_matches(['[', ']'])
                .parse::<std::net::IpAddr>()
                .is_ok_and(|ip| ip.is_loopback())
        })
}

pub(crate) fn model_ok(model: &str) -> bool {
    !model.is_empty()
        && model.chars().count() <= 1000
        && model.trim() == model
        && !model.chars().any(char::is_control)
}

pub(crate) fn display_char(ch: char) -> bool {
    !ch.is_control()
        && !matches!(
            ch,
            '\u{061c}' | '\u{200b}'..='\u{200f}' | '\u{2028}'..='\u{202e}'
                | '\u{2060}'..='\u{206f}' | '\u{feff}'
        )
}

/// Private input for a new OpenAI-compatible provider. Do not log or clone the draft.
pub(crate) struct ConnectDraft {
    pub(crate) name: String,
    pub(crate) id: String,
    pub(crate) base_url: String,
    pub(crate) key: Option<String>,
}

impl Drop for ConnectDraft {
    fn drop(&mut self) {
        self.key.zeroize();
    }
}

impl ConnectDraft {
    pub(crate) fn validate_name(&self) -> Result<()> {
        let name = self.name.trim();
        ensure!(
            (1..=80).contains(&name.chars().count()) && name.chars().all(display_char),
            "Use a profile name of 1–80 printable characters"
        );
        Ok(())
    }

    pub(crate) fn validate_id(&self, home: &Home) -> Result<()> {
        let id = self.id.trim();
        ensure!(
            id_ok(id),
            "Use a profile ID of 1–72 ASCII letters, digits, underscores or dashes"
        );
        let settings = Settings::load(home)?;
        ensure!(
            !settings.profiles.contains_key(id)
                && !settings.profiles.contains_key(&format!("toml-{id}")),
            "That connection ID already exists"
        );
        Ok(())
    }

    fn parsed_base(&self) -> Result<Url> {
        let input = self.base_url.trim();
        let (scheme, tail) = input
            .split_once("://")
            .context("Enter a full HTTP(S) API base URL, such as https://api.example.com/v1")?;
        ensure!(
            (scheme.eq_ignore_ascii_case("https") || scheme.eq_ignore_ascii_case("http"))
                && !input
                    .chars()
                    .any(|ch| ch.is_whitespace() || !display_char(ch) || ch == '\\')
                && !tail.split('/').next().unwrap_or_default().contains('@')
                && !tail.starts_with('/'),
            "Use an HTTP(S) base URL without whitespace, credentials, query or fragment"
        );
        base_url(input)
    }

    pub(crate) fn validate_base(&self) -> Result<()> {
        self.parsed_base().map(|_| ())
    }

    fn secret(&self) -> Option<&str> {
        self.key.as_deref().filter(|s| !s.is_empty())
    }

    pub(crate) fn validate_key(&self) -> Result<()> {
        let Some(key) = self.secret() else {
            return Ok(());
        };
        ensure!(
            valid_secret(key),
            "Invalid API key format: enter a single line of printable ASCII without spaces"
        );
        let url = self.parsed_base()?;
        ensure!(
            url.scheme() == "https" || is_loopback(&url),
            "An API key requires HTTPS or an intentional loopback endpoint"
        );
        ensure!(
            ![
                self.name.trim(),
                self.id.trim(),
                self.base_url.trim(),
                url.as_str()
            ]
            .iter()
            .any(|value| value.contains(key)),
            "Keep the API key only in the key field"
        );
        Ok(())
    }

    pub(crate) fn validate(&self, home: &Home) -> Result<()> {
        self.validate_name()?;
        self.validate_id(home)?;
        self.validate_base()?;
        self.validate_key()
    }

    fn connection(&self) -> Result<Value> {
        let url = self.parsed_base()?;
        Ok(json!({
            "provider":CHAT,
            "api_base":url.as_str().trim_end_matches('/'),
            "auth": if self.secret().is_some() { "api_key" } else { "none" }
        }))
    }

    pub(crate) async fn discover(
        &self,
        home: &Home,
        cancel: &CancellationToken,
    ) -> Result<Vec<DiscoveredModel>> {
        if cancel.is_cancelled() {
            return Err(Stopped.into());
        }
        self.validate(home)?;
        let gateway = Gateway::new(
            &self.connection()?,
            Credential {
                token: self.secret().map(str::to_owned),
                chatgpt: false,
            },
        )?;
        chosen_models(gateway, cancel).await
    }

    pub(crate) fn save(&self, home: &Home, models: &[DiscoveredModel]) -> Result<String> {
        self.validate(home)?;
        ensure!(
            !models.is_empty() && models.len() <= MAX_DISCOVERED_MODELS,
            "Discover at least one model before saving this connection"
        );
        let cfg = self.connection()?;
        let mut row = provider_row(self.name.trim(), &cfg)?;
        if let Some(key) = self.secret() {
            row.insert("api_key".into(), key.into());
        }
        let mut ids = Vec::new();
        for model in models {
            ensure!(
                model_ok(&model.id)
                    && model.id.chars().all(display_char)
                    && !self.secret().is_some_and(|s| model.id.contains(s)),
                "The provider returned an invalid model ID"
            );
            ids.push(toml::Value::String(model.id.clone()));
        }
        row.insert("models".into(), toml::Value::Array(ids));
        write_new_profile(home, self.id.trim(), row, true)
    }
}

pub(crate) async fn discover_profile(
    home: &Home,
    id: &str,
    cancel: &CancellationToken,
) -> Result<Vec<DiscoveredModel>> {
    let settings = Settings::load(home)?;
    let cfg = settings.effective(home, &settings.profile_options(id)?, false)?;
    let credential = tokio::select! {
        biased;
        _ = cancel.cancelled() => return Err(Stopped.into()),
        credential = settings.credential_async(home, &cfg) => credential?,
    };
    chosen_models(Gateway::new(&cfg, credential)?, cancel).await
}

async fn chosen_models(
    gateway: Gateway,
    cancel: &CancellationToken,
) -> Result<Vec<DiscoveredModel>> {
    let result = tokio::time::timeout(Duration::from_secs(20), gateway.discover_named(cancel))
        .await
        .context("Model-list check timed out")?;
    let models = match result {
        Err(err) if err.is::<HttpError>() => {
            let status = err.downcast_ref::<HttpError>().unwrap().status;
            match status {
                300..=399 => {
                    bail!("The provider redirected the model list; enter its final API base URL")
                }
                401 | 403 => {
                    bail!("The provider refused authorization (HTTP {status}); check the API key")
                }
                404 => bail!("The provider has no model list at this API base URL (HTTP 404)"),
                _ => return Err(err),
            }
        }
        other => other?,
    };
    if cancel.is_cancelled() {
        return Err(Stopped.into());
    }
    ensure!(!models.is_empty(), "The provider returned no usable models");
    Ok(models)
}

pub(crate) fn key_env(cfg: &Value) -> Option<&str> {
    let own = official(kind(cfg));
    str_at(cfg, "api_key_env").or_else(|| {
        own.filter(|(address, _)| *address == base(cfg))
            .map(|p| p.1)
    })
}

#[derive(Default, Clone)]
pub struct Options {
    pub mode: Option<Edition>,
    pub model: Option<String>,
    pub provider: Option<String>,
    pub api_base: Option<String>,
    pub api_key_env: Option<String>,
    pub effort: Option<String>,
    pub prompt: Option<String>,
    pub connection: Option<String>,
    /// Keep a pending terminal draft in its original auto-model state.
    #[doc(hidden)]
    pub ignore_saved_model: bool,
}

pub(crate) struct Profile {
    pub(crate) name: String,
    pub(crate) cfg: Value,
    pub(crate) models: Vec<String>,
    key: Option<String>,
    managed: bool,
}

pub(crate) struct Settings {
    pub(crate) raw: Value,
    pub(crate) profiles: BTreeMap<String, Profile>,
    pub(crate) active: String,
}

const PROFILE_MODEL_DEFAULTS: &str = "profile_model_defaults";

fn model_default_binding(cfg: &Value) -> Result<String> {
    let url = base_url(base(cfg))?;
    // Store only a route digest. In particular do not persist a provider
    // endpoint or any additional credential material for a model preference.
    let route = json!({
        "provider":kind(cfg),
        "endpoint":url.as_str().trim_end_matches('/'),
        "auth":str_at(cfg, "auth").unwrap_or("auto"),
        "selector":key_env(cfg),
    });
    Ok(hash(route.to_string()))
}

pub(crate) const CONNECTION_KEYS: &[&str] = &[
    "provider",
    "gateway",
    "model",
    "api_base",
    "auth",
    "api_key_env",
    "reasoning_effort",
    "request_extra",
    "context_window",
    "max_output_tokens",
    "model_options",
    "service_tier",
    "send_reasoning",
];
const OTHER_SETTINGS: &[&str] = &[
    "bash_timeout_s",
    "shell_environment_policy",
    "retry_budget_s",
    "request_max_retries",
    "stream_max_retries",
    "stream_idle_timeout_ms",
    "compaction",
    "progress_updates",
    "status_line",
    "max_turns",
    "max_cost_usd",
    "pricing_per_token",
    "stream",
    "tool_output_max_chars",
    "parallel_tool_calls",
    "prompt_cache_key",
];

pub(crate) struct Credential {
    pub(crate) token: Option<String>,
    pub(crate) chatgpt: bool,
}

pub(crate) enum CredentialStatus {
    Chatgpt,
    ApiKey,
    None,
}

impl Settings {
    pub(crate) fn load(home: &Home) -> Result<Self> {
        let path = home.path.join("config.json");
        let raw = if path.try_exists()? {
            read_json(&path)?
        } else {
            json!({})
        };
        ensure!(raw.is_object(), "config.json must contain a JSON object");
        ensure!(
            raw["connections"].is_null() || raw["connections"].is_object(),
            "connections must be an object"
        );
        let (default, mut profiles) = load_toml(&home.path.join("providers.toml"))?;
        if let Some(stored) = raw["connections"].as_object() {
            for (id, row) in stored {
                if id.starts_with("toml-") || !row["config"].is_object() {
                    continue;
                }
                let mut cfg = json!({});
                copy_fields(&mut cfg, &row["config"], CONNECTION_KEYS);
                profiles.insert(
                    id.clone(),
                    Profile {
                        name: str_at(row, "name").unwrap_or(id).into(),
                        cfg,
                        models: models(&row["models"]),
                        key: None,
                        managed: false,
                    },
                );
            }
        }
        let saved = str_at(&raw, "active_connection");
        // Preserve the selected ID. A removed provider must not silently route
        // new conversations to a different TOML profile or the public endpoint.
        let active = saved.or(default.as_deref()).unwrap_or("current").into();
        profiles.entry("current".into()).or_insert_with(|| {
            let mut cfg = json!({});
            if !saved.is_some_and(|id| id.starts_with("toml-")) {
                copy_fields(&mut cfg, &raw, CONNECTION_KEYS);
            }
            Profile {
                name: "Current / default".into(),
                cfg,
                models: vec![],
                key: None,
                managed: false,
            }
        });
        Ok(Self {
            raw,
            profiles,
            active,
        })
    }

    pub(crate) fn effective(
        &self,
        home: &Home,
        opts: &Options,
        interactive: bool,
    ) -> Result<Value> {
        let edition = home.edition;
        let id = opts.connection.as_deref().unwrap_or(&self.active);
        let profile = self
            .profiles
            .get(id)
            .context("The selected connection no longer exists")?;
        let mut cfg = json!({"connection_id":id, "auth":"auto", "reasoning_effort":"high"});
        copy_fields(&mut cfg, &self.raw, OTHER_SETTINGS);
        if !profile.cfg["gateway"].is_null()
            || (id == self.active && !self.raw["gateway"].is_null() && !profile.managed)
        {
            bail!("Gateway routing is not supported by the Rust port; select a direct connection");
        }
        let use_profile = opts
            .provider
            .as_deref()
            .is_none_or(|p| p == kind(&profile.cfg));
        if use_profile {
            copy_fields(&mut cfg, &profile.cfg, CONNECTION_KEYS);
        }
        if let Some(provider) = &opts.provider {
            cfg["provider"] = json!(provider);
        }
        cfg["provider"] = json!(kind(&cfg));
        if let Some(address) = &opts.api_base {
            if address.trim_end_matches('/') != base(&cfg) {
                cfg["api_key_env"] = Value::Null;
                cfg["auth"] = json!("auto");
            }
            cfg["api_base"] = json!(address);
        }
        ensure!(
            cfg["api_base"].is_null() || str_at(&cfg, "api_base").is_some(),
            "Invalid API base URL on the selected connection"
        );
        if !base(&cfg).is_empty() {
            cfg["api_base"] = json!(base(&cfg));
        }
        if let Some(key) = &opts.api_key_env {
            cfg["api_key_env"] = json!(key);
        }
        if let Some(model) = &opts.model {
            cfg["model"] = json!(model);
        } else if !opts.ignore_saved_model
            && let Some(model) = self.saved_default_model(&cfg)
        {
            if str_at(&cfg, "model").is_some_and(|old| old != model) {
                cfg["context_window"] = Value::Null;
            }
            cfg["model"] = json!(model);
        } else if str_at(&cfg, "model").is_none() && !(use_profile && profile.managed) {
            cfg["model"] = match kind(&cfg) {
                RESPONSES => json!("gpt-6.1-sol"),
                ANTHROPIC => json!("claude-opus-5-5"),
                _ => Value::Null,
            };
        }
        if let Some(effort) = &opts.effort {
            cfg["reasoning_effort"] = json!(effort);
        }
        ensure!(
            opts.mode.is_none_or(|mode| mode == edition),
            "Launch the other edition to use its mode"
        );
        cfg["harness_mode"] = json!(edition.name());
        if cfg.get("compaction").is_none() && edition == Edition::Lightweight {
            cfg["compaction"] = json!({"enabled":true});
        }
        if interactive {
            cfg["max_turns"] = Value::Null;
            cfg["reasoning_summary"] = json!("auto");
            if cfg.get("progress_updates").is_none() {
                cfg["progress_updates"] = json!(true);
            }
        }
        set_window(home, &mut cfg);
        validate(&cfg)?;
        Ok(cfg)
    }

    pub(crate) fn profile_options(&self, id: &str) -> Result<Options> {
        ensure!(self.profiles.contains_key(id), "No connection with that ID");
        Ok(Options {
            connection: Some(id.into()),
            ..Options::default()
        })
    }

    pub(crate) fn profile_indicator(&self, home: &Home, id: &str) -> Result<String> {
        let cfg = self.effective(home, &self.profile_options(id)?, false)?;
        let url = base_url(base(&cfg))?;
        let host = url.host_str().context("Connection address has no host")?;
        let endpoint = match url.port() {
            Some(port) => format!("{host}:{port}"),
            None => host.into(),
        };
        let source = if is_loopback(&url) {
            "Local"
        } else if crate::auth::plan_signs(home, &cfg) {
            "ChatGPT plan"
        } else {
            "API"
        };
        let readiness = match self.credential_status(home, &cfg) {
            Ok(CredentialStatus::Chatgpt | CredentialStatus::ApiKey) => "credentials ready",
            Ok(CredentialStatus::None) => "no key",
            Err(_) => "needs setup",
        };
        Ok(format!("{source} · {endpoint} · {readiness}"))
    }

    /// Activate a configured profile for new conversations, without moving any open session.
    pub(crate) fn make_default(&self, home: &Home, id: &str) -> Result<()> {
        self.profile_options(id)?;
        crate::session::update_settings(home, |raw| {
            // Revalidate against disk after acquiring the config lock, not the picker's snapshot.
            let latest = Self::load(home)?;
            let opts = latest.profile_options(id)?;
            latest.effective(home, &opts, false)?;
            activate_profile(raw, id, latest.profiles[id].managed)
        })
    }

    pub(crate) fn saved_default_model(&self, cfg: &Value) -> Option<&str> {
        let id = str_at(cfg, "connection_id")?;
        let prefs = self.raw.get(PROFILE_MODEL_DEFAULTS)?.get(id)?;
        let binding = model_default_binding(cfg).ok()?;
        if str_at(prefs, "binding") != Some(binding.as_str()) {
            return None;
        }
        str_at(prefs, "model").filter(|model| model_ok(model) && model.chars().all(display_char))
    }

    fn default_model_profile(&self, home: &Home, id: &str) -> Result<Value> {
        ensure!(
            id != "current"
                || self.active == id
                || self.raw["connections"]["current"]["config"].is_object(),
            "Choose a configured connection, not its implicit current alias"
        );
        let cfg = self.effective(home, &self.profile_options(id)?, false)?;
        let auth = str_at(&cfg, "auth").unwrap_or("auto");
        ensure!(
            matches!(auth, "auto" | "none" | "api_key")
                || (auth == "chatgpt" && kind(&cfg) == RESPONSES),
            "This connection needs a supported authentication method"
        );
        Ok(cfg)
    }

    /// Set the exact provider/model pair for future conversations. This is a
    /// private preference, not an edit to a configured provider or a session.
    pub(crate) fn make_default_model(&self, home: &Home, id: &str, model: &str) -> Result<()> {
        ensure!(
            model_ok(model) && model.chars().all(display_char),
            "Invalid model ID"
        );
        let binding = model_default_binding(&self.default_model_profile(home, id)?)?;
        crate::session::update_settings(home, |raw| {
            let latest = Self::load(home)?;
            let cfg = latest.default_model_profile(home, id)?;
            ensure!(
                model_default_binding(&cfg)? == binding,
                "The connection changed; reopen the model list and select it again"
            );
            let profile = &latest.profiles[id];
            ensure!(
                !profile
                    .key
                    .as_deref()
                    .is_some_and(|key| model.contains(key)),
                "Enter a model ID, not an API key"
            );
            activate_profile(raw, id, profile.managed)?;
            raw.entry(PROFILE_MODEL_DEFAULTS)
                .or_insert_with(|| json!({}))
                .as_object_mut()
                .context("profile_model_defaults must be an object; settings left unchanged")?
                .insert(id.into(), json!({"model":model, "binding":binding}));
            Ok(())
        })
    }

    pub(crate) fn needs_setup(&self, home: &Home) -> Result<bool> {
        if self.active != "current"
            || self.profiles.len() != 1
            || self.raw["connections"]["current"].is_object()
            || CONNECTION_KEYS
                .iter()
                .any(|key| self.raw.get(key).is_some())
        {
            return Ok(false);
        }
        let cfg = self.effective(home, &Options::default(), false)?;
        Ok(self.credential_status(home, &cfg).is_err())
    }

    pub(crate) fn saved_models(&self, cfg: &Value) -> Option<&[String]> {
        let profile = self.profiles.get(str_at(cfg, "connection_id")?)?;
        let matches = kind(cfg) == kind(&profile.cfg)
            && base(cfg) == base(&profile.cfg)
            && key_env(cfg) == key_env(&profile.cfg)
            && cfg["gateway"].is_null();
        (matches && !profile.models.is_empty()).then_some(&profile.models)
    }

    pub(crate) fn credential_status(&self, home: &Home, cfg: &Value) -> Result<CredentialStatus> {
        validate(cfg)?;
        if crate::auth::plan_signs(home, cfg) {
            ensure!(
                crate::auth::has_login(home),
                "Not signed in with ChatGPT; run `{} login chatgpt`",
                home.edition.name()
            );
            return Ok(CredentialStatus::Chatgpt);
        }
        Ok(match self.api_key_credential(home, cfg)? {
            Some(_) => CredentialStatus::ApiKey,
            None => CredentialStatus::None,
        })
    }

    pub(crate) async fn credential_async(&self, home: &Home, cfg: &Value) -> Result<Credential> {
        validate(cfg)?;
        if crate::auth::plan_signs(home, cfg) {
            let url = base_url(base(cfg))?;
            ensure!(
                base(cfg) == crate::auth::RESOURCE || is_loopback(&url),
                "ChatGPT sign-in tokens are only sent to https://api.openai.com/v1"
            );
            let token = crate::auth::access_token(home, false).await?;
            ensure!(
                valid_secret(&token),
                "The ChatGPT access token is empty, too long or contains invalid characters"
            );
            return Ok(Credential {
                token: Some(token),
                chatgpt: true,
            });
        }
        Ok(Credential {
            token: self.api_key_credential(home, cfg)?,
            chatgpt: false,
        })
    }

    fn api_key_credential(&self, home: &Home, cfg: &Value) -> Result<Option<String>> {
        match str_at(cfg, "auth").unwrap_or("auto") {
            "none" => return Ok(None),
            "api_key" | "auto" => (),
            "chatgpt" => bail!("ChatGPT sign-in requires provider = \"openai-responses\""),
            _ => bail!("This sign-in method is not yet supported; configure an API key instead"),
        }
        let selector = key_env(cfg);
        let key = if let Some(selector) = selector.filter(|s| s.starts_with("FREEHAND_TOML_")) {
            str_at(cfg, "connection_id")
                .and_then(|id| self.profiles.get(id))
                .and_then(|p| {
                    (cfg["gateway"].is_null()
                        && kind(cfg) == kind(&p.cfg)
                        && base(cfg) == base(&p.cfg)
                        && str_at(&p.cfg, "api_key_env") == Some(selector))
                    .then(|| p.key.clone())
                    .flatten()
                })
        } else if let Some(selector) = selector {
            let from_env = std::env::var(selector).ok().filter(|key| !key.is_empty());
            from_env.or_else(|| {
                let path = home.path.join("auth.json");
                read_json(&path)
                    .ok()
                    .and_then(|v| str_at(&v["api_keys"], selector).map(str::to_owned))
            })
        } else {
            None
        };
        if key.is_none() && (cfg["auth"] == "api_key" || selector.is_some()) {
            bail!(
                "No API key available for this connection; configure its key in providers.toml or its named variable"
            );
        }
        if let Some(key) = &key {
            ensure!(
                valid_secret(key),
                "The API key is empty, too long or contains invalid characters"
            );
            let url = base_url(base(cfg))?;
            ensure!(
                url.scheme() == "https" || is_loopback(&url),
                "An API key requires HTTPS or a loopback endpoint"
            );
        }
        Ok(key)
    }
}

// Keep Python's flat and Rust's named settings compatible. Managed TOML
// profiles already have a source of truth; never copy their fields/keys here.
pub(crate) fn activate_profile(
    settings: &mut Map<String, Value>,
    id: &str,
    managed: bool,
) -> Result<()> {
    let old: Map<String, Value> = CONNECTION_KEYS
        .iter()
        .filter_map(|&key| settings.remove(key).map(|value| (key.to_owned(), value)))
        .collect();
    let profiles = settings
        .entry("connections")
        .or_insert_with(|| json!({}))
        .as_object_mut()
        .context("connections must be an object")?;
    // Materialize the legacy current profile only when it is needed.
    if id == "current" {
        profiles
            .entry(id)
            .or_insert_with(|| json!({"name":"Current / default","config":old.clone()}));
    }
    if !old.is_empty()
        && !profiles
            .values()
            .any(|e| e["config"].as_object() == Some(&old))
    {
        let legacy = if profiles.contains_key("current") {
            crate::random_hex::<6>()?
        } else {
            "current".into()
        };
        profiles.insert(legacy, json!({"name":"Previous connection","config":old}));
    }
    ensure!(profiles.len() <= 100, "Too many saved connections");
    if !managed {
        let selected = profiles
            .get(id)
            .and_then(|row| row["config"].as_object())
            .context("Missing connection settings")?
            .clone();
        settings.extend(
            selected
                .into_iter()
                .filter(|(key, _)| CONNECTION_KEYS.contains(&key.as_str())),
        );
    }
    settings.insert("active_connection".into(), json!(id));
    Ok(())
}

// Regenerate these projections with scripts/rust-model-tables.py. Never
// contact a catalog service (or require Python) to build or run the CLI.
static PRICING: LazyLock<Value> = LazyLock::new(|| {
    serde_json::from_str(include_str!("../assets/pricing.json")).expect("model pricing")
});
static WINDOWS: LazyLock<Value> = LazyLock::new(|| {
    serde_json::from_str(include_str!("../assets/context-windows.json")).expect("context windows")
});
static CATALOG: LazyLock<Value> = LazyLock::new(|| {
    serde_json::from_str(include_str!("../assets/catalog-windows.json")).expect("model catalog")
});

fn base_model(model: &str) -> String {
    let name = model.split('@').next().unwrap_or(model);
    let bare = name.rsplit('/').next().unwrap_or(name);
    let slug = bare.split(':').next().unwrap_or(bare);
    let lower = slug.to_ascii_lowercase();
    if PRICING.get(&lower).is_some() {
        return lower;
    }
    for family in [
        "claude-",
        "gemini-",
        "deepseek-",
        "kimi-",
        "qwen",
        "glm-",
        "minimax-",
        "grok-",
    ] {
        if let Some(i) = lower.find(family) {
            return lower[i..].to_owned();
        }
    }
    PRICING
        .as_object()
        .unwrap()
        .keys()
        .filter(|key| {
            lower
                .strip_suffix(key.as_str())
                .is_some_and(|s| s.ends_with('-'))
        })
        .max_by_key(|key| key.len())
        .cloned()
        .unwrap_or_else(|| slug.to_owned())
}

fn valid_rates(rates: &Value) -> bool {
    let valid = |v: &Value| v.as_f64().is_some_and(|n| n.is_finite() && n >= 0.0);
    valid(&rates["input"])
        && valid(&rates["output"])
        && ["cached_input", "cache_write"]
            .iter()
            .all(|key| rates.get(*key).is_none_or(valid))
}

fn valid_pricing(rates: &Value) -> bool {
    valid_rates(rates)
        && rates.get("long").is_none_or(valid_rates)
        && rates.get("long_above").is_none_or(|v| v.as_u64().is_some())
}

pub(crate) fn pricing(home: &Home, cfg: &Value) -> Option<Value> {
    if !cfg["pricing_per_token"].is_null() {
        return valid_pricing(&cfg["pricing_per_token"]).then(|| cfg["pricing_per_token"].clone());
    }
    let model = str_at(cfg, "model")?;
    let bare = base_model(model);
    if let Some(rates) = PRICING.get(&bare) {
        return Some(rates.clone());
    }
    let cache = read_json(&home.path.join("models.json")).ok()?;
    [model, &bare, &bare.to_ascii_lowercase()]
        .into_iter()
        .map(|name| &cache["models"][name]["pricing"])
        .find(|rates| valid_pricing(rates))
        .cloned()
}

pub(crate) fn set_window(home: &Home, cfg: &mut Value) {
    if !cfg["context_window"].is_null() {
        return;
    }
    let Some(model) = str_at(cfg, "model") else {
        return;
    };
    let valid = |v: &Value| v.as_u64().filter(|n| (1..=100_000_000).contains(n));
    if crate::auth::plan_signs(home, cfg)
        && let Ok(catalog) = read_json(&home.path.join(CHATGPT_MODEL_WINDOWS))
        && let Some(window) = valid(&catalog[model])
    {
        cfg["context_window"] = json!(window);
        return;
    }
    let bare = base_model(model);
    let window = read_json(&home.path.join("models.json"))
        .ok()
        .and_then(|cache| valid(&cache["models"][model]["context_window"]))
        .or_else(|| valid(&WINDOWS[model]))
        .or_else(|| valid(&WINDOWS[&bare]))
        .or_else(|| valid(&WINDOWS[bare.to_ascii_lowercase()]))
        .or_else(|| valid(&CATALOG[model]))
        .or_else(|| valid(&CATALOG[&bare]));
    if let Some(window) = window {
        cfg["context_window"] = json!(window);
    }
}

pub(crate) fn compaction_budget(cfg: &Value, key: &str) -> Option<u64> {
    let options = &cfg["compaction"];
    let model_key = format!("{}/{}", kind(cfg), str_at(cfg, "model").unwrap_or_default());
    options["model_overrides"][&model_key][key]
        .as_u64()
        .or(options[key].as_u64())
}

pub(crate) fn compaction_threshold(cfg: &Value) -> u64 {
    let window = cfg["context_window"]
        .as_u64()
        .map(|n| {
            n.saturating_sub(compaction_budget(cfg, "reserve_tokens").unwrap_or(16384))
                .max(1)
        })
        .unwrap_or(u64::MAX);
    if cfg["compaction"]["enabled"] == true {
        window.min(compaction_budget(cfg, "threshold_tokens").unwrap_or(u64::MAX))
    } else {
        window
    }
}

fn copy_fields(out: &mut Value, from: &Value, keys: &[&str]) {
    for k in keys {
        if let Some(value) = from.get(k) {
            out[*k] = value.clone();
        }
    }
}

pub(crate) fn validate(cfg: &Value) -> Result<()> {
    // Includes resumed sessions: never silently convert a gateway to a direct connection.
    ensure!(
        cfg["gateway"].is_null(),
        "Gateway routing is not supported by the Rust port; select a direct connection"
    );
    if !cfg["max_cost_usd"].is_null() {
        ensure!(
            cfg["max_cost_usd"]
                .as_f64()
                .is_some_and(|n| n.is_finite() && n >= 0.0),
            "max_cost_usd must be a non-negative number or null"
        );
    }
    if !cfg["pricing_per_token"].is_null() {
        ensure!(
            valid_pricing(&cfg["pricing_per_token"]),
            "pricing_per_token needs non-negative per-token input and output rates"
        );
    }
    ensure!(
        matches!(kind(cfg), CHAT | RESPONSES | ANTHROPIC),
        "Unsupported model protocol; use openai-chat, openai-responses or anthropic"
    );
    base_url(base(cfg))?;
    if let Some(value) = cfg.get("model").filter(|v| !v.is_null()) {
        ensure!(value.as_str().is_some_and(model_ok), "Invalid model ID");
    }
    if let Some(value) = cfg.get("api_key_env").filter(|v| !v.is_null()) {
        ensure!(
            value.as_str().is_some_and(|s| !s.is_empty()
                && s.len() <= 200
                && s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')),
            "Invalid api_key_env name"
        );
    }
    Ok(())
}

fn valid_secret(key: &str) -> bool {
    !key.is_empty() && key.len() <= 20_000 && key.bytes().all(|b| (33..=126).contains(&b))
}

pub(crate) fn id_ok(id: &str) -> bool {
    (1..=72).contains(&id.len())
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
}

pub(crate) fn models(value: &Value) -> Vec<String> {
    let mut found = Vec::new();
    for model in list(value)
        .iter()
        .filter_map(Value::as_str)
        .filter(|s| model_ok(s))
    {
        if !found.iter().any(|s| s == model) {
            found.push(model.into());
        }
    }
    found
}

fn load_toml(path: &Path) -> Result<(Option<String>, BTreeMap<String, Profile>)> {
    let Some((text, private)) = read_provider_file(path)? else {
        return Ok((None, BTreeMap::new()));
    };
    parse_providers(&text, private)
}

fn read_provider_file(path: &Path) -> Result<Option<(String, bool)>> {
    let file = match File::open(path) {
        Ok(file) => file,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(err.into()),
    };
    let metadata = file.metadata()?;
    ensure!(metadata.is_file(), "providers.toml must be a regular file");
    const MAX: u64 = 4 * 1024 * 1024;
    ensure!(
        metadata.len() <= MAX,
        "providers.toml exceeds the 4 MiB limit"
    );
    let mut text = String::new();
    file.take(MAX + 1)
        .read_to_string(&mut text)
        .context("Cannot read providers.toml")?;
    ensure!(
        text.len() as u64 <= MAX,
        "providers.toml exceeds the 4 MiB limit"
    );
    #[cfg(unix)]
    let private = metadata.mode() & 0o077 == 0 && metadata.uid() == unsafe { libc::geteuid() };
    #[cfg(windows)]
    let private = crate::windows::check_owner(path, true)?;
    Ok(Some((text, private)))
}

pub(crate) fn add_provider(
    home: &Home,
    id: &str,
    name: &str,
    cfg: &Value,
    preserve_active: bool,
) -> Result<String> {
    ensure!(
        id_ok(id),
        "Use a profile ID of 1–72 letters, digits, underscores or dashes"
    );
    write_new_profile(home, id, provider_row(name, cfg)?, preserve_active)
}

fn provider_row(name: &str, cfg: &Value) -> Result<toml::Table> {
    ensure!(
        (1..=80).contains(&name.chars().count()) && name.chars().all(display_char),
        "Use a profile name of 1–80 printable characters"
    );
    validate(cfg)?;
    let mut row = toml::Table::new();
    row.insert("name".into(), name.into());
    for field in ["provider", "api_base", "model", "auth", "api_key_env"] {
        if let Some(value) = str_at(cfg, field) {
            row.insert(field.into(), value.into());
        }
    }
    Ok(row)
}

fn write_new_profile(
    home: &Home,
    id: &str,
    mut row: toml::Table,
    preserve_active: bool,
) -> Result<String> {
    // Add only; never overwrite another profile or replace a symlink.
    let _lock = crate::session::lock_file(&home.path.join("providers.lock"), false)?;
    let path = home.path.join("providers.toml");
    match fs::symlink_metadata(&path) {
        Ok(metadata) => {
            #[cfg(unix)]
            let owned = metadata.uid() == unsafe { libc::geteuid() };
            #[cfg(windows)]
            let owned = crate::windows::check_owner(&path, false)?;
            ensure!(
                metadata.is_file() && owned,
                "Refusing to replace providers.toml; it must be a regular file owned by you"
            );
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => (),
        Err(err) => return Err(err.into()),
    }
    let (text, private) = read_provider_file(&path)?.unwrap_or_default();
    let (previous_default, profiles) = parse_providers(&text, private)?;
    let full_id = format!("toml-{id}");
    ensure!(
        !profiles.contains_key(&full_id),
        "That connection ID already exists"
    );
    let mut table: toml::Table =
        toml::from_str(&text).map_err(|_| anyhow::anyhow!("Invalid TOML in providers.toml"))?;
    let prefix = if !table.contains_key("default")
        && let Some(previous) = previous_default
    {
        let value = toml::Value::String(previous.strip_prefix("toml-").unwrap_or(&previous).into());
        table.insert("default".into(), value.clone());
        toml::to_string(&toml::Table::from_iter([("default".into(), value)]))?
    } else {
        String::new()
    };
    let addition = if let Some(keyed) = table.get_mut("providers") {
        keyed
            .as_table_mut()
            .context("providers must be a table")?
            .insert(id.into(), toml::Value::Table(row.clone()));
        format!("\n[providers.{id}]\n{}", encode_provider_row(&row)?)
    } else {
        row.insert("id".into(), id.into());
        table
            .entry("provider")
            .or_insert_with(|| toml::Value::Array(Vec::new()))
            .as_array_mut()
            .context("Use a [[provider]] entry for each connection")?
            .push(toml::Value::Table(row.clone()));
        format!("\n[[provider]]\n{}", encode_provider_row(&row)?)
    };
    // Preserve user formatting and comments whenever an append is legal TOML
    // (the usual table/array syntax). Inline tables need semantic reserialization.
    let appended = format!("{prefix}{text}\n{addition}");
    let output = if toml::from_str::<toml::Table>(&appended).is_ok_and(|parsed| parsed == table) {
        appended
    } else {
        toml::to_string_pretty(&table)
            .map_err(|_| anyhow::anyhow!("Could not encode providers.toml"))?
    };
    ensure!(
        output.len() <= 4 * 1024 * 1024,
        "providers.toml exceeds the 4 MiB limit"
    );
    parse_providers(&output, true)?;
    if preserve_active && profiles.is_empty() {
        // A sole TOML profile becomes an implicit default. Keep the existing
        // non-TOML choice when the person chose to add without activating.
        crate::session::update_settings(home, |raw| {
            if raw
                .get("active_connection")
                .and_then(Value::as_str)
                .is_none()
            {
                raw.insert("active_connection".into(), json!("current"));
            }
            Ok(())
        })?;
    }
    crate::session::atomic_write(&path, output.as_bytes())?;
    Ok(full_id)
}

fn encode_provider_row(row: &toml::Table) -> Result<String> {
    toml::to_string(row).map_err(|_| anyhow::anyhow!("Could not encode provider settings"))
}

fn parse_providers(
    text: &str,
    private: bool,
) -> Result<(Option<String>, BTreeMap<String, Profile>)> {
    let data: Value =
        toml::from_str(text).map_err(|_| anyhow::anyhow!("Invalid TOML in providers.toml"))?;
    let table = data.as_object().context("Expected a TOML table")?;
    ensure!(
        table
            .keys()
            .all(|k| matches!(k.as_str(), "default" | "provider" | "providers"))
            && !(table.contains_key("provider") && table.contains_key("providers")),
        "Use 'default' with [[provider]] or [providers.<id>], not both"
    );
    let mut rows = Vec::new();
    if let Some(entries) = data.get("provider") {
        for row in entries
            .as_array()
            .context("Use a [[provider]] entry for each connection")?
        {
            let mut row = row
                .as_object()
                .context("Provider entry must be a table")?
                .clone();
            let id = row.remove("id").and_then(|id| id.as_str().filter(|s| id_ok(s)).map(str::to_owned))
                .context("Each provider needs an ID of 1–72 ASCII letters, digits, underscores or dashes")?;
            ensure!(
                row.remove("kind").is_none_or(|v| v == "chat"),
                "Only model connections are supported"
            );
            if let Some(base) = row.remove("base_url") {
                ensure!(
                    !row.contains_key("api_base"),
                    "Use base_url or api_base, not both"
                );
                row.insert("api_base".into(), base);
            }
            row.entry("provider").or_insert(json!(CHAT));
            ensure!(
                row.remove("chat_path")
                    .is_none_or(|p| p == "/chat/completions" && row["provider"] == CHAT),
                "chat_path is /chat/completions for openai-chat"
            );
            ensure!(
                row.remove("models_path").is_none_or(|p| p == "/models"),
                "models_path is /models"
            );
            rows.push((id, row));
        }
    } else if let Some(entries) = data.get("providers") {
        for (id, row) in entries.as_object().context("providers must be a table")? {
            ensure!(id_ok(id), "Invalid provider ID");
            rows.push((
                id.clone(),
                row.as_object()
                    .context("Provider entry must be a table")?
                    .clone(),
            ));
        }
    }
    ensure!(rows.len() <= 100, "Use at most 100 provider profiles");
    let mut profiles = BTreeMap::new();
    for (id, mut row) in rows {
        let key = row
            .remove("api_key")
            .map(|v| {
                v.as_str()
                    .filter(|s| valid_secret(s))
                    .map(str::to_owned)
                    .context("'api_key' must be a nonempty key without whitespace")
            })
            .transpose()?;
        if key.is_some() {
            ensure!(
                !row.contains_key("api_key_env"),
                "Use api_key or api_key_env, not both"
            );
            ensure!(
                row.get("auth")
                    .is_none_or(|v| v == "api_key" || v == "auto")
                    && row
                        .get("provider")
                        .is_none_or(|v| matches!(v.as_str(), Some(CHAT | RESPONSES | ANTHROPIC))),
                "Inline keys require API-key authentication"
            );
            ensure!(
                private,
                "providers.toml contains keys; make it private with chmod 600"
            );
            row.insert("auth".into(), json!("api_key"));
            row.insert(
                "api_key_env".into(),
                json!(format!("FREEHAND_TOML_{}", hash(&id)[..24].to_uppercase())),
            );
        }
        let name = match row.remove("name") {
            Some(v) => v
                .as_str()
                .map(str::trim)
                .filter(|s| (1..=80).contains(&s.chars().count()))
                .context("Provider name must be 1–80 characters")?
                .into(),
            None => id.clone(),
        };
        let model_list = models(&row.remove("models").unwrap_or_default());
        ensure!(
            row.keys().all(|k| matches!(
                k.as_str(),
                "provider" | "model" | "api_base" | "auth" | "api_key_env" | "reasoning_effort"
            )),
            "Unknown providers.toml setting"
        );
        normalize_profile(&mut row)?;
        let cid = format!("toml-{id}");
        ensure!(
            profiles
                .insert(
                    cid,
                    Profile {
                        name,
                        cfg: Value::Object(row),
                        models: model_list,
                        key,
                        managed: true
                    }
                )
                .is_none(),
            "Use unique provider IDs"
        );
    }
    let default = if let Some(id) = data.get("default") {
        let cid = format!(
            "toml-{}",
            id.as_str().context("default must be a provider ID")?
        );
        ensure!(
            profiles.contains_key(&cid),
            "default must name a provider defined in providers.toml"
        );
        Some(cid)
    } else if profiles.len() == 1 {
        profiles.keys().next().cloned()
    } else {
        None
    };
    Ok((default, profiles))
}

fn normalize_profile(row: &mut Map<String, Value>) -> Result<()> {
    let mut cfg = Value::Object(std::mem::take(row));
    for field in ["provider", "model", "api_base", "auth", "reasoning_effort"] {
        ensure!(
            cfg.get(field).is_none_or(Value::is_string),
            "Provider fields must be strings"
        );
    }
    if let Some(model) = cfg["model"].as_str() {
        cfg["model"] = json!(model.trim());
    }
    if cfg["model"] == "" {
        cfg.as_object_mut().unwrap().remove("model");
    }
    if matches!(kind(&cfg), CHAT | RESPONSES | ANTHROPIC) {
        validate(&cfg)?;
    }
    *row = cfg.as_object_mut().map(std::mem::take).unwrap();
    Ok(())
}

#[cfg(all(test, unix))]
mod native_settings {
    use super::*;

    #[test]
    fn saved_model_pairs_are_offline_provider_scoped_and_leave_sessions_unchanged() {
        let authored = r#"
# Keep my preferred models and key selectors.
default = "one"
[[provider]]
id = "one"
name = "First connection"
base_url = "http://127.0.0.1:39101/v1"
auth = "none"
model = "authored-one"
models = ["authored-one", "shared-id"]

[[provider]]
id = "two"
name = "Second connection"
base_url = "http://127.0.0.1:39102/v1"
api_key_env = "FIXTURE_SECOND_KEY"
model = "authored-two"
models = ["authored-two", "shared-id"]
"#;
        for edition in [Edition::Darkmode, Edition::Lightweight] {
            let temp = tempfile::tempdir().unwrap();
            let home = Home::at(edition, temp.path()).unwrap();
            let profiles = home.path.join("providers.toml");
            let user = home.path.join("config.json");
            fs::write(&profiles, authored).unwrap();
            fs::write(&user, r#"{"theme":"dark","mouse":false}"#).unwrap();
            let startup = Options::default();
            let settings = Settings::load(&home).unwrap();
            let original = settings.effective(&home, &startup, true).unwrap();
            let session = crate::session::Session::create(
                &home,
                None,
                original.clone(),
                "fixture",
                crate::session::Surface::Terminal,
            )
            .unwrap();
            let saved = fs::read(session.dir.join("config.json")).unwrap();

            settings
                .make_default_model(&home, "toml-one", "shared-id")
                .unwrap();
            let settings = Settings::load(&home).unwrap();
            let cfg = settings.effective(&home, &startup, true).unwrap();
            assert_eq!(cfg["connection_id"], "toml-one");
            assert_eq!(cfg["model"], "shared-id");
            assert_eq!(base(&cfg), "http://127.0.0.1:39101/v1");
            let mut other = settings.profile_options("toml-two").unwrap();
            assert_eq!(
                settings.effective(&home, &other, true).unwrap()["model"],
                "authored-two"
            );
            settings
                .make_default_model(&home, "toml-two", "shared-id")
                .unwrap();
            let settings = Settings::load(&home).unwrap();
            let cfg = settings.effective(&home, &startup, false).unwrap();
            assert_eq!(cfg["connection_id"], "toml-two");
            assert_eq!(cfg["model"], "shared-id");
            assert_eq!(base(&cfg), "http://127.0.0.1:39102/v1");
            other.model = Some("one-run".into());
            assert_eq!(
                settings.effective(&home, &other, false).unwrap()["model"],
                "one-run"
            );
            other.model = None;
            other.api_base = Some("http://127.0.0.1:39103/v1".into());
            assert_ne!(
                settings.effective(&home, &other, false).unwrap()["model"],
                "shared-id"
            );
            assert_eq!(fs::read(session.dir.join("config.json")).unwrap(), saved);
            assert_eq!(session.config().unwrap()["model"], "authored-one");

            settings.make_default(&home, "toml-one").unwrap();
            let settings = Settings::load(&home).unwrap();
            assert_eq!(
                settings.effective(&home, &startup, false).unwrap()["model"],
                "shared-id"
            );
            assert_eq!(settings.raw["theme"], "dark");
            assert_eq!(settings.raw["mouse"], false);
            assert_eq!(fs::read_to_string(&profiles).unwrap(), authored);
            assert_eq!(fs::metadata(user).unwrap().mode() & 0o077, 0);
        }
    }

    #[test]
    fn an_open_auto_draft_can_ignore_saved_model_without_disabling_future_defaults() {
        let temp = tempfile::tempdir().unwrap();
        let home = Home::at(Edition::Darkmode, temp.path()).unwrap();
        fs::write(
            home.path.join("providers.toml"),
            "[[provider]]\nid='vilao'\nname='vilao'\nbase_url='http://127.0.0.1:39101/v1'\nauth='none'\n",
        )
        .unwrap();
        let settings = Settings::load(&home).unwrap();
        let mut options = settings.profile_options("toml-vilao").unwrap();
        assert!(settings.effective(&home, &options, true).unwrap()["model"].is_null());
        settings
            .make_default_model(&home, "toml-vilao", "chosen-model")
            .unwrap();
        let settings = Settings::load(&home).unwrap();
        assert_eq!(
            settings.effective(&home, &options, true).unwrap()["model"],
            "chosen-model"
        );
        options.ignore_saved_model = true;
        assert!(settings.effective(&home, &options, true).unwrap()["model"].is_null());
    }

    #[test]
    fn stale_route_or_malformed_preference_does_not_replace_a_default() {
        let temp = tempfile::tempdir().unwrap();
        let home = Home::at(Edition::Lightweight, temp.path()).unwrap();
        let profiles = home.path.join("providers.toml");
        let config = home.path.join("config.json");
        let first = "[[provider]]\nid='one'\nbase_url='http://127.0.0.1:39101/v1'\n";
        fs::write(&profiles, first).unwrap();
        let invalid = r#"{"profile_model_defaults":17,"theme":"dark"}"#;
        fs::write(&config, invalid).unwrap();
        let settings = Settings::load(&home).unwrap();
        assert!(
            settings
                .make_default_model(&home, "toml-one", "known-model")
                .is_err()
        );
        assert_eq!(fs::read_to_string(&config).unwrap(), invalid);
        fs::write(&config, r#"{"theme":"dark"}"#).unwrap();
        let settings = Settings::load(&home).unwrap();
        settings
            .make_default_model(&home, "toml-one", "known-model")
            .unwrap();
        let saved = fs::read(&config).unwrap();
        let stale_picker = Settings::load(&home).unwrap();
        fs::write(&profiles, first.replace("39101", "39102")).unwrap();
        assert!(
            stale_picker
                .make_default_model(&home, "toml-one", "other-model")
                .is_err()
        );
        assert_eq!(fs::read(&config).unwrap(), saved);
        let settings = Settings::load(&home).unwrap();
        let cfg = settings
            .effective(&home, &Options::default(), true)
            .unwrap();
        assert!(cfg["model"].is_null());
        assert!(settings.saved_default_model(&cfg).is_none());
    }

    #[test]
    fn connect_checks_endpoint_and_key_without_writing_or_connecting() {
        let temp = tempfile::tempdir().unwrap();
        let home = Home::at(Edition::Darkmode, temp.path()).unwrap();
        let mut draft = ConnectDraft {
            id: "fixture".into(),
            name: "Fixture profile".into(),
            base_url: "http://127.0.0.1:8000/v1".into(),
            key: Some("fixture-secret".into()),
        };
        assert!(draft.validate(&home).is_ok());
        for invalid in [
            "http://example.invalid/v1",
            "https://user:pass@example.invalid/v1",
            "https://@example.invalid/v1",
            "https://example.invalid/v1#fragment",
            "https://example.invalid/v1?q=1",
        ] {
            draft.base_url = invalid.into();
            let err = draft.validate(&home).unwrap_err().to_string();
            assert!(!err.contains("fixture-secret") && !err.contains("pass@"));
        }
        draft.base_url = "https://example.invalid/v1".into();
        draft.key = Some("invalid key".into());
        assert!(
            draft
                .validate(&home)
                .unwrap_err()
                .to_string()
                .contains("key format")
        );
        assert!(home.path.read_dir().unwrap().next().is_none());
    }

    #[test]
    fn connect_persists_a_private_key_and_model_ids_without_changing_the_default() {
        let temp = tempfile::tempdir().unwrap();
        let home = Home::at(Edition::Darkmode, temp.path()).unwrap();
        let draft = ConnectDraft {
            id: "fixture".into(),
            name: "Fixture profile".into(),
            base_url: "http://127.0.0.1:8000/v1/".into(),
            key: Some("fixture-secret".into()),
        };
        let models = [DiscoveredModel {
            id: "example".into(),
            context_window: None,
        }];
        assert!(draft.save(&home, &[]).is_err());
        let id = draft.save(&home, &models).unwrap();
        let path = home.path.join("providers.toml");
        let initial = fs::read_to_string(&path).unwrap();
        assert!(initial.contains("api_key = \"fixture-secret\""));
        assert!(fs::metadata(&path).unwrap().mode() & 0o077 == 0);
        assert!(
            !fs::read_to_string(home.path.join("config.json"))
                .unwrap()
                .contains("fixture-secret")
        );
        let settings = Settings::load(&home).unwrap();
        assert_eq!(settings.active, "current");
        assert_eq!(settings.profiles[&id].models, ["example"]);
        let cfg = settings
            .effective(&home, &settings.profile_options(&id).unwrap(), false)
            .unwrap();
        assert_eq!(base(&cfg), "http://127.0.0.1:8000/v1");
        assert!(!cfg.to_string().contains("fixture-secret"));
        assert!(draft.save(&home, &models).is_err());
        assert_eq!(fs::read_to_string(path).unwrap(), initial);
    }

    #[test]
    fn add_keeps_named_profiles_comments_and_existing_default() {
        let temp = tempfile::tempdir().unwrap();
        let home = Home::at(Edition::Darkmode, temp.path()).unwrap();
        let path = home.path.join("providers.toml");
        let old_format = "# My profiles\n[providers.old]\nprovider = 'openai-chat'\napi_base = 'https://old.invalid/v1'\n";
        fs::write(&path, old_format).unwrap();
        let next = json!({"provider":CHAT,"api_base":"https://new.invalid/v1","auth":"none"});
        let id = add_provider(&home, "new", "New profile", &next, true).unwrap();
        let text = fs::read_to_string(&path).unwrap();
        assert!(text.contains(old_format));
        assert!(text.contains("[providers.new]"));
        let settings = Settings::load(&home).unwrap();
        assert_eq!(settings.active, "toml-old");
        assert_eq!(id, "toml-new");
        assert!(add_provider(&home, "old", "Duplicate", &next, true).is_err());
        assert_eq!(fs::read_to_string(path).unwrap(), text);
        settings.make_default(&home, &id).unwrap();
        let settings = Settings::load(&home).unwrap();
        assert_eq!(settings.active, "toml-new");
        assert_eq!(
            settings.profiles["toml-old"].cfg["api_base"],
            "https://old.invalid/v1"
        );
    }

    #[test]
    fn adding_first_toml_profile_can_keep_legacy_connection() {
        let temp = tempfile::tempdir().unwrap();
        let home = Home::at(Edition::Darkmode, temp.path()).unwrap();
        let path = home.path.join("config.json");
        let legacy =
            json!({"provider":ANTHROPIC,"api_base":"https://legacy.invalid","theme":"dark"});
        fs::write(&path, legacy.to_string()).unwrap();
        let next = json!({"provider":CHAT,"api_base":"https://next.invalid/v1","auth":"none"});
        let id = add_provider(&home, "new", "New profile", &next, true).unwrap();
        let settings = Settings::load(&home).unwrap();
        assert_eq!(settings.active, "current");
        assert_eq!(settings.raw["api_base"], legacy["api_base"]);
        settings.make_default(&home, &id).unwrap();
        let settings = Settings::load(&home).unwrap();
        assert_eq!(settings.active, id);
        assert_eq!(settings.raw["theme"], "dark");
        assert!(settings.raw.get("api_base").is_none());
        assert_eq!(
            settings.profiles["current"].cfg["api_base"],
            legacy["api_base"]
        );
    }

    #[test]
    fn add_does_not_replace_malformed_provider_document() {
        let temp = tempfile::tempdir().unwrap();
        let home = Home::at(Edition::Darkmode, temp.path()).unwrap();
        let path = home.path.join("providers.toml");
        let invalid = "provider = [";
        fs::write(&path, invalid).unwrap();
        let cfg = json!({"provider":CHAT,"api_base":"https://next.invalid/v1","auth":"none"});
        assert!(add_provider(&home, "new", "New profile", &cfg, true).is_err());
        assert_eq!(fs::read_to_string(path).unwrap(), invalid);
        assert!(!home.path.join("config.json").exists());
    }

    #[test]
    fn named_gateway_never_falls_through_to_direct_credentials() {
        let temp = tempfile::tempdir().unwrap();
        let home = Home::at(Edition::Darkmode, temp.path()).unwrap();
        let routed =
            json!({"provider":RESPONSES, "gateway":{"api_base":"https://gateway.invalid"}});
        fs::write(
            home.path.join("config.json"),
            json!({
                "active_connection":"proxy",
                "connections":{
                    "proxy":{"config":routed},
                    "direct":{"config":{"provider":ANTHROPIC}}
                }
            })
            .to_string(),
        )
        .unwrap();
        let settings = Settings::load(&home).unwrap();
        assert!(
            settings
                .effective(&home, &Options::default(), true)
                .is_err()
        );
        assert!(settings.credential_status(&home, &routed).is_err());
        let opts = Options {
            connection: Some("direct".into()),
            ..Default::default()
        };
        let direct = settings.effective(&home, &opts, false).unwrap();
        assert_eq!(base(&direct), "https://api.anthropic.com");
    }

    #[test]
    fn missing_active_profile_does_not_redirect_to_another_service() {
        let temp = tempfile::tempdir().unwrap();
        let home = Home::at(Edition::Darkmode, temp.path()).unwrap();
        fs::write(
            home.path.join("config.json"),
            r#"{"active_connection":"toml-gone"}"#,
        )
        .unwrap();
        fs::write(
            home.path.join("providers.toml"),
            "[[provider]]\nid='other'\nbase_url='https://example.invalid'\n",
        )
        .unwrap();
        let settings = Settings::load(&home).unwrap();
        assert!(
            settings
                .effective(&home, &Options::default(), false)
                .is_err()
        );
        let opts = Options {
            connection: Some("toml-other".into()),
            ..Default::default()
        };
        assert_eq!(
            base(&settings.effective(&home, &opts, false).unwrap()),
            "https://example.invalid"
        );
    }

    #[test]
    fn bundled_cached_and_configured_limits_in_priority_order() {
        let temp = tempfile::tempdir().unwrap();
        let home = Home::at(Edition::Darkmode, temp.path()).unwrap();
        let mut cfg = json!({"model":"gpt-4o-mini"});
        set_window(&home, &mut cfg);
        assert_eq!(cfg["context_window"], 128_000);
        assert_eq!(compaction_threshold(&cfg), 111_616);
        let mut prefixed = json!({"model":"my-gateway-claude-opus-5-5@version"});
        set_window(&home, &mut prefixed);
        assert_eq!(prefixed["context_window"], 1_000_000);
        assert_eq!(pricing(&home, &prefixed).unwrap()["input"], 4e-6);
        fs::write(home.path.join("models.json"), json!({
            "models":{"gpt-4o-mini":{"context_window":120000, "pricing":{"input":0.001,"output":0.002}}}
        }).to_string()).unwrap();
        let mut cached = json!({"model":"gpt-4o-mini"});
        set_window(&home, &mut cached);
        assert_eq!(cached["context_window"], 120_000);
        assert_eq!(pricing(&home, &cached).unwrap()["input"], 0.001);
        let explicit = json!({"model":"gpt-4o-mini","context_window":50000,"max_cost_usd":0.7,
                              "pricing_per_token":{"input":0.05, "output":0.07}});
        fs::write(home.path.join("config.json"), explicit.to_string()).unwrap();
        let cfg = Settings::load(&home)
            .unwrap()
            .effective(&home, &Options::default(), false)
            .unwrap();
        assert_eq!(cfg["context_window"], 50_000);
        assert_eq!(cfg["max_cost_usd"], 0.7);
        assert_eq!(pricing(&home, &cfg).unwrap(), explicit["pricing_per_token"]);
        assert!(validate(&json!({"pricing_per_token":{"input":-1, "output":0}})).is_err());
        assert!(validate(&json!({"max_cost_usd":"bad"})).is_err());
    }
}
