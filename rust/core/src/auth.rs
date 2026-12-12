//! Sign in with ChatGPT (OAuth 2.0 + PKCE) and saved API keys in `<home>/auth.json`.
use std::collections::HashMap;
use std::fs;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::{IpAddr, TcpListener, TcpStream};
#[cfg(unix)]
use std::os::fd::AsRawFd;
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail, ensure};
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use clap::{Args, Subcommand};
use reqwest::Url;
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};

use crate::config::{
    ANTHROPIC, Home, RESPONSES, Settings, activate_profile, base, key_env, kind, str_at,
};
use crate::{VERSION, now, read_json, session};

pub(crate) const CONNECTION_ID: &str = "chatgpt-plan";
pub(crate) const RESOURCE: &str = "https://api.openai.com/v1";
const AGENT_NAME: &str = "Freehand";
const DYNAMIC_CLIENT_ID: &str = "dynamic_agent_client";
const PLAN_SCOPE: &str = "chatgpt.tokens.use.direct";
const SCOPE: &str = "openid profile email offline_access resource.invoke chatgpt.tokens.use.direct";
const CALLBACK_PATH: &str = "/auth/callback";
const DEFAULT_PORT: u16 = 1455;
const USAGE_URL: &str = "https://chatgpt.com/settings/usage";
const REFRESH_MARGIN_S: f64 = 300.0;
const TERMINAL_REFRESH_ERRORS: &[&str] = &[
    "invalid_grant",
    "invalid_refresh_token",
    "token_expired",
    "refresh_token_expired",
    "refresh_token_invalidated",
    "refresh_token_reused",
];

#[derive(Args, Default, Clone)]
pub(crate) struct ChatgptLoginArgs {
    /// Register another ChatGPT account instead of refreshing the active registration
    #[arg(long)]
    pub(crate) new_account: bool,
    /// Local callback port (default 1455)
    #[arg(long, default_value_t = DEFAULT_PORT)]
    pub(crate) port: u16,
    /// Print the sign-in URL instead of opening a browser
    #[arg(long)]
    pub(crate) no_browser: bool,
    /// Make ChatGPT plan the default connection for new sessions
    #[arg(long)]
    pub(crate) default: bool,
}

#[derive(Args, Clone)]
pub(crate) struct KeyLoginArgs {
    /// Save the key under this variable name instead of the provider default
    #[arg(long)]
    pub(crate) key_env: Option<String>,
    /// Make this provider the default for new sessions
    #[arg(long)]
    pub(crate) default: bool,
}

#[derive(Subcommand)]
pub(crate) enum LoginService {
    /// Sign in with your ChatGPT / Codex plan in the browser
    #[command(visible_alias = "codex")]
    Chatgpt(ChatgptLoginArgs),
    /// Sign in through the installed Gemini subscription router
    Gemini(crate::gemini::LoginArgs),
    /// Save an OpenAI API key into auth.json
    Openai(KeyLoginArgs),
    /// Save an Anthropic API key into auth.json
    Anthropic(KeyLoginArgs),
}

#[derive(Subcommand)]
pub(crate) enum LogoutService {
    /// Revoke and remove the ChatGPT / Codex sign-in
    #[command(visible_alias = "codex")]
    Chatgpt,
    /// Remove the saved OpenAI API key
    Openai {
        #[arg(long)]
        key_env: Option<String>,
    },
    /// Remove the saved Anthropic API key
    Anthropic {
        #[arg(long)]
        key_env: Option<String>,
    },
}

pub(crate) fn auth_base() -> String {
    std::env::var("FREEHAND_AUTH_BASE")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| "https://auth.openai.com".into())
        .trim_end_matches('/')
        .to_owned()
}

fn is_loopback(url: &Url) -> bool {
    url.host_str().is_some_and(|host| {
        host == "localhost"
            || host
                .trim_matches(['[', ']'])
                .parse::<IpAddr>()
                .is_ok_and(|ip| ip.is_loopback())
    })
}

fn http_client(url: &Url, timeout: Duration) -> Result<reqwest::Client> {
    let mut builder = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .user_agent(format!("freehand/{VERSION}"))
        .timeout(timeout);
    if is_loopback(url) {
        builder = builder.no_proxy();
    }
    builder.build().context("Could not initialize HTTP client")
}

fn form_body(fields: &[(&str, &str)]) -> String {
    let mut url = Url::parse("http://localhost/").expect("static URL");
    {
        let mut pairs = url.query_pairs_mut();
        for (k, v) in fields {
            pairs.append_pair(k, v);
        }
    }
    url.query().unwrap_or_default().to_owned()
}

fn error_code(body: &str) -> Option<String> {
    let data: Value = serde_json::from_str(body).ok()?;
    let obj = data.as_object()?;
    if let Some(err) = obj.get("error") {
        if let Some(map) = err.as_object() {
            return map
                .get("code")
                .or_else(|| map.get("type"))
                .and_then(Value::as_str)
                .map(str::to_owned);
        }
        if let Some(s) = err.as_str() {
            return Some(s.to_owned());
        }
    }
    obj.get("code").and_then(Value::as_str).map(str::to_owned)
}

async fn post_form(
    url_str: &str,
    fields: &[(&str, &str)],
    timeout: Duration,
) -> Result<(u16, String)> {
    let url = Url::parse(url_str).context("Invalid OAuth endpoint URL")?;
    ensure!(
        url.scheme() == "https" || is_loopback(&url),
        "OAuth endpoint requires HTTPS or loopback"
    );
    let client = http_client(&url, timeout)?;
    let resp = client
        .post(url)
        .header("Content-Type", "application/x-www-form-urlencoded")
        .header("Accept", "application/json")
        .body(form_body(fields))
        .send()
        .await
        .context("Could not reach OAuth server")?;
    let status = resp.status().as_u16();
    let body = resp.text().await.unwrap_or_default();
    Ok((status, body))
}

async fn get_json(url_str: &str, timeout: Duration) -> Result<Value> {
    let url = Url::parse(url_str).context("Invalid OAuth discovery URL")?;
    ensure!(
        url.scheme() == "https" || is_loopback(&url),
        "OAuth discovery requires HTTPS or loopback"
    );
    let client = http_client(&url, timeout)?;
    let resp = client
        .get(url)
        .header("Accept", "application/json")
        .send()
        .await
        .context("Could not reach OAuth discovery endpoint")?;
    ensure!(
        resp.status().is_success(),
        "OAuth discovery returned HTTP {}",
        resp.status().as_u16()
    );
    resp.json().await.context("Invalid OAuth discovery JSON")
}

fn lock_auth(home: &Home) -> Result<session::FileLock> {
    session::lock_file(&home.path.join("auth.lock"), false)
}

fn write_private(path: &Path, bytes: &[u8]) -> Result<()> {
    session::atomic_write(path, bytes)?;
    #[cfg(unix)]
    fs::set_permissions(path, fs::Permissions::from_mode(0o600))?;
    #[cfg(windows)]
    crate::windows::private(path)?;
    Ok(())
}

pub(crate) fn load(home: &Home) -> Result<Value> {
    let path = home.path.join("auth.json");
    let mut data = if path.try_exists()? {
        #[cfg(windows)]
        crate::windows::private(&path)?;
        read_json(&path)?
    } else {
        json!({})
    };
    let obj = data
        .as_object_mut()
        .context("auth.json must contain a JSON object")?;
    obj.entry("active").or_insert(Value::Null);
    ensure!(
        obj.entry("accounts")
            .or_insert_with(|| json!({}))
            .is_object(),
        "auth.json accounts must be an object; file left unchanged"
    );
    Ok(data)
}

fn save(home: &Home, data: &Value) -> Result<()> {
    let mut bytes = serde_json::to_vec_pretty(data)?;
    bytes.push(b'\n');
    write_private(&home.path.join("auth.json"), &bytes)
}

fn host_id(home: &Home) -> Result<String> {
    let path = home.path.join("host_id");
    if let Ok(text) = fs::read_to_string(&path) {
        let trimmed = text.trim();
        if trimmed.starts_with("urn:uuid:") {
            return Ok(trimmed.to_owned());
        }
    }
    let mut bytes = [0u8; 16];
    getrandom::fill(&mut bytes).map_err(|_| anyhow::anyhow!("Could not generate host ID"))?;
    bytes[6] = (bytes[6] & 0x0f) | 0x40;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    let uuid = format!(
        "urn:uuid:{:02x}{:02x}{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
        bytes[0],
        bytes[1],
        bytes[2],
        bytes[3],
        bytes[4],
        bytes[5],
        bytes[6],
        bytes[7],
        bytes[8],
        bytes[9],
        bytes[10],
        bytes[11],
        bytes[12],
        bytes[13],
        bytes[14],
        bytes[15]
    );
    write_private(&path, format!("{uuid}\n").as_bytes())?;
    Ok(uuid)
}

pub(crate) fn active_account(home: &Home) -> Option<Value> {
    let data = load(home).ok()?;
    let active = str_at(&data, "active")?;
    data["accounts"].get(active).cloned()
}

pub(crate) fn has_login(home: &Home) -> bool {
    active_account(home)
        .is_some_and(|acct| str_at(&acct, "refresh_token").is_some() && acct["plan_usage"] == true)
}

pub(crate) fn saved_api_keys(home: &Home) -> Vec<String> {
    let Ok(data) = load(home) else {
        return Vec::new();
    };
    data["api_keys"]
        .as_object()
        .map(|map| {
            map.iter()
                .filter(|(_, v)| v.as_str().is_some_and(|s| !s.is_empty()))
                .map(|(k, _)| k.clone())
                .collect()
        })
        .unwrap_or_default()
}

pub(crate) fn set_api_key(home: &Home, name: &str, value: Option<&str>) -> Result<bool> {
    let _lock = lock_auth(home)?;
    let mut data = load(home)?;
    let obj = data.as_object_mut().expect("auth.json object");
    let keys = obj
        .entry("api_keys")
        .or_insert_with(|| json!({}))
        .as_object_mut()
        .context("auth.json api_keys must be an object; file left unchanged")?;
    let changed = match value {
        None => keys.remove(name).is_some(),
        Some(secret) => {
            keys.insert(name.into(), json!(secret));
            true
        }
    };
    if changed {
        save(home, &data)?;
    }
    Ok(changed)
}

/// Whether the ChatGPT plan sign-in signs requests for *cfg* (mirrors Python `agent.plan_signs`).
pub(crate) fn plan_signs(home: &Home, cfg: &Value) -> bool {
    if kind(cfg) != RESPONSES {
        return false;
    }
    let mode = str_at(cfg, "auth").unwrap_or("auto");
    if mode != "auto" {
        return mode == "chatgpt";
    }
    if base(cfg) != RESOURCE {
        return false;
    }
    if let Some(env) = str_at(cfg, "api_key_env") {
        if env.starts_with("FREEHAND_TOML_") {
            return false;
        }
        if env != "OPENAI_API_KEY" {
            let from_env = std::env::var(env).ok().is_some_and(|s| !s.is_empty());
            let from_store = load(home)
                .ok()
                .and_then(|v| str_at(&v["api_keys"], env).map(str::to_owned))
                .is_some();
            if from_env || from_store {
                return false;
            }
        }
    }
    has_login(home)
}

fn clear_tokens(acct: &mut Map<String, Value>) {
    for key in ["access_token", "refresh_token", "id_token", "expires_at"] {
        acct.remove(key);
    }
}

fn apply_token_response(acct: &mut Map<String, Value>, token: &Value) -> Result<()> {
    let access = str_at(token, "access_token").context("Token response is missing access_token")?;
    let refresh =
        str_at(token, "refresh_token").context("Token response is missing refresh_token")?;
    let expires_in = token["expires_in"]
        .as_f64()
        .filter(|v| *v > 0.0)
        .context("Token response is missing expires_in")?;
    let scopes: Vec<String> = token["scope"]
        .as_str()
        .map(|s| s.split_whitespace().map(str::to_owned).collect())
        .filter(|v: &Vec<String>| !v.is_empty())
        .or_else(|| {
            acct.get("scopes").and_then(Value::as_array).map(|arr| {
                arr.iter()
                    .filter_map(Value::as_str)
                    .map(str::to_owned)
                    .collect()
            })
        })
        .unwrap_or_default();
    let plan_usage = scopes.iter().any(|s| s == PLAN_SCOPE);
    acct.insert("access_token".into(), json!(access));
    acct.insert("refresh_token".into(), json!(refresh));
    acct.insert(
        "token_type".into(),
        json!(str_at(token, "token_type").unwrap_or("Bearer")),
    );
    acct.insert("expires_at".into(), json!(now() + expires_in));
    acct.insert("scopes".into(), json!(scopes));
    acct.insert("plan_usage".into(), json!(plan_usage));
    acct.insert("saved_at".into(), json!(utc_iso8601()));
    if let Some(id_token) = str_at(token, "id_token") {
        acct.insert("id_token".into(), json!(id_token));
    }
    Ok(())
}

#[cfg(windows)]
fn utc_iso8601() -> String {
    crate::windows::stamp(c"%Y-%m-%dT%H:%M:%SZ", true)
}

#[cfg(unix)]
fn utc_iso8601() -> String {
    unsafe {
        let seconds = libc::time(std::ptr::null_mut());
        let mut utc = std::mem::zeroed();
        let mut buf = [0u8; 64];
        let count = if libc::gmtime_r(&seconds, &mut utc).is_null() {
            0
        } else {
            libc::strftime(
                buf.as_mut_ptr().cast(),
                buf.len(),
                c"%Y-%m-%dT%H:%M:%SZ".as_ptr(),
                &utc,
            )
        };
        String::from_utf8_lossy(&buf[..count]).into_owned()
    }
}

pub(crate) async fn access_token(home: &Home, force_refresh: bool) -> Result<String> {
    let acct = active_account(home)
        .filter(|a| str_at(a, "refresh_token").is_some())
        .with_context(|| {
            format!(
                "Not signed in with ChatGPT; run `{} login chatgpt`",
                home.edition.name()
            )
        })?;
    if !force_refresh
        && acct["expires_at"].as_f64().unwrap_or(0.0) - REFRESH_MARGIN_S > now()
        && let Some(token) = str_at(&acct, "access_token")
    {
        return Ok(token.to_owned());
    }
    let seen = str_at(&acct, "access_token").map(str::to_owned);
    let _lock = lock_auth(home)?;
    let mut data = load(home)?;
    let active = str_at(&data, "active")
        .map(str::to_owned)
        .with_context(|| {
            format!(
                "Not signed in with ChatGPT; run `{} login chatgpt`",
                home.edition.name()
            )
        })?;
    let current = data["accounts"]
        .get(&active)
        .and_then(Value::as_object)
        .filter(|a| a.get("refresh_token").and_then(Value::as_str).is_some())
        .with_context(|| {
            format!(
                "Not signed in with ChatGPT; run `{} login chatgpt`",
                home.edition.name()
            )
        })?;
    let fresh = current
        .get("expires_at")
        .and_then(Value::as_f64)
        .unwrap_or(0.0)
        - REFRESH_MARGIN_S
        > now();
    let current_access = current.get("access_token").and_then(Value::as_str);
    if fresh
        && (!force_refresh || current_access != seen.as_deref())
        && let Some(token) = current_access
    {
        return Ok(token.to_owned());
    }
    let client_id = current
        .get("client_id")
        .and_then(Value::as_str)
        .context("Missing OAuth client_id in auth.json")?
        .to_owned();
    let refresh_tok = current
        .get("refresh_token")
        .and_then(Value::as_str)
        .context("Missing refresh_token in auth.json")?
        .to_owned();
    let url = format!("{}/api/accounts/oauth/token", auth_base());
    let (status, body) = post_form(
        &url,
        &[
            ("grant_type", "refresh_token"),
            ("client_id", &client_id),
            ("refresh_token", &refresh_tok),
            ("resource", RESOURCE),
        ],
        Duration::from_secs(60),
    )
    .await?;
    if !(200..300).contains(&status) {
        let code = error_code(&body);
        if code
            .as_deref()
            .is_some_and(|c| TERMINAL_REFRESH_ERRORS.contains(&c))
        {
            if let Some(obj) = data["accounts"][&active].as_object_mut() {
                clear_tokens(obj);
            }
            save(home, &data)?;
            bail!(
                "The ChatGPT sign-in is no longer valid ({}); run `{} login chatgpt`",
                code.unwrap_or_default(),
                home.edition.name()
            );
        }
        bail!(
            "ChatGPT token refresh failed (HTTP {status}, {})",
            code.as_deref().unwrap_or("no error code")
        );
    }
    let token: Value = serde_json::from_str(&body).context("Invalid token refresh JSON")?;
    let acct_mut = data["accounts"][&active]
        .as_object_mut()
        .context("Account entry is not an object")?;
    apply_token_response(acct_mut, &token)?;
    let next = acct_mut["access_token"]
        .as_str()
        .context("Missing refreshed access_token")?
        .to_owned();
    save(home, &data)?;
    Ok(next)
}

fn jwt_claims(token: &str) -> Result<Value> {
    let payload = token
        .split('.')
        .nth(1)
        .context("Malformed ID token (missing payload)")?;
    let raw = URL_SAFE_NO_PAD
        .decode(payload)
        .or_else(|_| base64::engine::general_purpose::URL_SAFE.decode(payload))
        .context("Malformed ID token (invalid base64)")?;
    serde_json::from_slice(&raw).context("Malformed ID token (invalid JSON)")
}

fn check_id_token(id_token: &str, client_id: &str, nonce: &str) -> Result<Value> {
    let claims = jwt_claims(id_token)?;
    ensure!(
        claims["iss"].as_str() == Some(auth_base().as_str()),
        "ID token issuer does not match"
    );
    let aud_ok = match &claims["aud"] {
        Value::String(s) => s == client_id,
        Value::Array(arr) => arr.iter().any(|v| v.as_str() == Some(client_id)),
        _ => false,
    };
    ensure!(
        aud_ok,
        "ID token audience does not match the issued client ID"
    );
    ensure!(
        claims["exp"].as_f64().unwrap_or(0.0) >= now() - 60.0,
        "ID token has expired"
    );
    ensure!(
        claims["nonce"].as_str() == Some(nonce),
        "ID token nonce does not match this sign-in"
    );
    ensure!(str_at(&claims, "sub").is_some(), "ID token has no subject");
    Ok(claims)
}

fn random_b64url<const N: usize>() -> Result<String> {
    let mut bytes = [0u8; N];
    getrandom::fill(&mut bytes).map_err(|_| anyhow::anyhow!("Could not get random bytes"))?;
    Ok(URL_SAFE_NO_PAD.encode(bytes))
}

fn open_browser(url: &str) {
    let cmd = if cfg!(target_os = "macos") {
        ("open", vec![url])
    } else {
        ("xdg-open", vec![url])
    };
    let _ = Command::new(cmd.0)
        .args(cmd.1)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn();
}

fn write_http_page(stream: &mut TcpStream, status: &str, text: &str) {
    let body = format!(
        "<!doctype html><meta charset=utf-8><title>Freehand</title>\
         <body style='font-family:system-ui;padding:3em'><p>{text}</p></body>"
    );
    let _ = write!(
        stream,
        "HTTP/1.1 {status}\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    let _ = stream.flush();
}

fn wait_for_callback(
    listener: &TcpListener,
    state: &str,
    timeout: Duration,
) -> Result<HashMap<String, String>> {
    listener.set_nonblocking(true)?;
    let deadline = Instant::now() + timeout;
    loop {
        if Instant::now() >= deadline {
            bail!("Timed out waiting for the browser sign-in");
        }
        match listener.accept() {
            Ok((mut stream, _)) => {
                let _ = stream.set_nonblocking(false);
                let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
                let mut reader = BufReader::new(&mut stream);
                let mut line = String::new();
                if reader.read_line(&mut line).is_err() || line.is_empty() {
                    continue;
                }
                // Drain remaining request headers so browsers do not reset the connection.
                loop {
                    let mut hdr = String::new();
                    match reader.read_line(&mut hdr) {
                        Ok(0) | Err(_) => break,
                        Ok(_) if hdr == "\r\n" || hdr == "\n" => break,
                        Ok(_) => {}
                    }
                }
                let mut parts = line.split_whitespace();
                let method = parts.next().unwrap_or("");
                let target = parts.next().unwrap_or("");
                if method != "GET" {
                    write_http_page(&mut stream, "405 Method Not Allowed", "Method not allowed.");
                    continue;
                }
                let Ok(parsed) = Url::parse(&format!("http://127.0.0.1{target}")) else {
                    write_http_page(&mut stream, "400 Bad Request", "Invalid request.");
                    continue;
                };
                if parsed.path() != CALLBACK_PATH {
                    write_http_page(&mut stream, "404 Not Found", "Not found.");
                    continue;
                }
                let params: HashMap<String, String> = parsed
                    .query_pairs()
                    .map(|(k, v)| (k.into_owned(), v.into_owned()))
                    .collect();
                if params.get("state").map(String::as_str) != Some(state) {
                    write_http_page(
                        &mut stream,
                        "400 Bad Request",
                        "This sign-in link does not match the pending Freehand sign-in.",
                    );
                    continue;
                }
                if params.contains_key("error") {
                    write_http_page(
                        &mut stream,
                        "400 Bad Request",
                        "ChatGPT was not connected. You can close this window.",
                    );
                    return Ok(params);
                }
                if params.get("code").is_none_or(String::is_empty) {
                    write_http_page(
                        &mut stream,
                        "400 Bad Request",
                        "The callback did not contain an authorization code.",
                    );
                    let mut out = HashMap::new();
                    out.insert("error".into(), "missing_code".into());
                    return Ok(out);
                }
                write_http_page(
                    &mut stream,
                    "200 OK",
                    "Signed in. You can close this window and return to the terminal.",
                );
                return Ok(params);
            }
            Err(err) if err.kind() == io::ErrorKind::WouldBlock => {
                std::thread::sleep(Duration::from_millis(50));
            }
            Err(err) => return Err(err.into()),
        }
    }
}

pub(crate) fn login_chatgpt(home: &Home, args: ChatgptLoginArgs) -> Result<u8> {
    let hid = host_id(home)?;
    let existing = if args.new_account {
        None
    } else {
        active_account(home)
    };
    let existing_client = existing
        .as_ref()
        .and_then(|a| str_at(a, "client_id").map(str::to_owned));
    let reauth = existing_client.is_some();
    let client_id = existing_client.unwrap_or_else(|| DYNAMIC_CLIENT_ID.into());
    let verifier = random_b64url::<32>()?;
    let challenge = URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()));
    let state = random_b64url::<32>()?;
    let nonce = random_b64url::<32>()?;

    let listener = TcpListener::bind(("127.0.0.1", args.port)).or_else(|err| {
        if args.port == 0 {
            Err(err)
        } else {
            TcpListener::bind(("127.0.0.1", 0))
        }
    })?;
    let port = listener.local_addr()?.port();
    let redirect_uri = format!("http://127.0.0.1:{port}{CALLBACK_PATH}");

    let mut auth_url = Url::parse(&format!("{}/api/accounts/authorize", auth_base()))?;
    {
        let mut q = auth_url.query_pairs_mut();
        q.append_pair("client_id", &client_id)
            .append_pair("response_type", "code")
            .append_pair("redirect_uri", &redirect_uri)
            .append_pair("scope", SCOPE)
            .append_pair("resource", RESOURCE)
            .append_pair("state", &state)
            .append_pair("nonce", &nonce)
            .append_pair("code_challenge", &challenge)
            .append_pair("code_challenge_method", "S256")
            .append_pair("ext_agent_host_id", &hid);
        if reauth {
            if let Some(email) = existing.as_ref().and_then(|a| str_at(a, "email")) {
                q.append_pair("login_hint", email);
            }
        } else {
            q.append_pair("agent_name_hint", AGENT_NAME);
        }
    }

    let remote =
        std::env::var_os("SSH_CONNECTION").is_some() || std::env::var_os("SSH_TTY").is_some();
    if remote {
        eprintln!(
            "Remote session detected; forward port {port} if needed: ssh -L {port}:127.0.0.1:{port} ..."
        );
    }
    println!(
        "Continue with ChatGPT in your browser. If it does not open, visit:\n{}",
        auth_url.as_str()
    );
    let _ = io::stdout().flush();
    if !args.no_browser && !remote {
        open_browser(auth_url.as_str());
    }

    let timeout_s = std::env::var("FREEHAND_AUTH_TIMEOUT_S")
        .ok()
        .and_then(|s| s.parse::<u64>().ok())
        .unwrap_or(600);
    let callback = wait_for_callback(&listener, &state, Duration::from_secs(timeout_s))?;
    drop(listener);

    if let Some(err) = callback.get("error") {
        bail!("ChatGPT sign-in was not completed ({err})");
    }
    let issued = match callback.get("client_id").filter(|s| !s.is_empty()) {
        Some(returned) if reauth => {
            ensure!(
                returned == &client_id,
                "The callback returned a different client ID than this registration; not saved"
            );
            client_id.clone()
        }
        None if reauth => client_id.clone(),
        Some(returned) if returned != DYNAMIC_CLIENT_ID => returned.clone(),
        _ => bail!("Registration incomplete: the callback did not contain an issued client ID"),
    };
    let code = callback
        .get("code")
        .context("The callback did not contain an authorization code")?;
    let token_url = format!("{}/api/accounts/oauth/token", auth_base());
    let (status, body) = crate::backend::runtime()?.block_on(post_form(
        &token_url,
        &[
            ("grant_type", "authorization_code"),
            ("client_id", &issued),
            ("code", code),
            ("code_verifier", &verifier),
            ("redirect_uri", &redirect_uri),
            ("resource", RESOURCE),
        ],
        Duration::from_secs(60),
    ))?;
    if !(200..300).contains(&status) {
        let code = error_code(&body);
        bail!(
            "Code exchange failed (HTTP {status}, {}); run `{} login chatgpt` again",
            code.as_deref().unwrap_or("no error code"),
            home.edition.name()
        );
    }
    let token: Value = serde_json::from_str(&body).context("Invalid token response JSON")?;
    let id_token =
        str_at(&token, "id_token").context("Token response did not contain an ID token")?;
    let claims = check_id_token(id_token, &issued, &nonce)?;
    let subject = str_at(&claims, "sub")
        .context("ID token has no subject")?
        .to_owned();
    if reauth
        && existing
            .as_ref()
            .and_then(|a| str_at(a, "subject"))
            .is_some_and(|prev| prev != subject)
    {
        bail!(
            "Signed in as a different account; use `{} login chatgpt --new-account` to add it",
            home.edition.name()
        );
    }

    let (email, plan_usage, first) = {
        let _lock = lock_auth(home)?;
        let mut data = load(home)?;
        let accounts = data["accounts"]
            .as_object_mut()
            .expect("accounts is an object");
        let entry = accounts.entry(subject.clone()).or_insert_with(|| json!({}));
        let acct = entry
            .as_object_mut()
            .context("Account entry is not an object")?;
        let first = acct.get("client_id").and_then(Value::as_str).is_none();
        acct.insert("subject".into(), json!(subject));
        if let Some(email) = claims.get("email").and_then(Value::as_str) {
            acct.insert("email".into(), json!(email));
        }
        if let Some(iss) = claims.get("iss").and_then(Value::as_str) {
            acct.insert("issuer".into(), json!(iss));
        }
        acct.insert("client_id".into(), json!(issued));
        acct.insert("ext_agent_host_id".into(), json!(hid));
        apply_token_response(acct, &token)?;
        let plan_usage = acct.get("plan_usage") == Some(&Value::Bool(true));
        let email = acct.get("email").and_then(Value::as_str).map(str::to_owned);
        data["active"] = json!(subject);
        save(home, &data)?;
        (email, plan_usage, first)
    };

    println!(
        "Signed in with ChatGPT as {}.",
        email.as_deref().unwrap_or(&subject)
    );
    if !plan_usage {
        eprintln!(
            "Plan usage was not granted, so {} cannot use your ChatGPT plan with this sign-in. Run `{} login chatgpt` again and allow it.",
            home.edition.name(),
            home.edition.name()
        );
        return Ok(1);
    }
    session::update_settings(home, |settings| {
        let connections = settings.entry("connections").or_insert_with(|| json!({}));
        let connections = connections
            .as_object_mut()
            .context("connections must be an object")?;
        connections.insert(
            CONNECTION_ID.into(),
            json!({
                "name": "ChatGPT plan",
                "config": {"provider": RESPONSES, "auth": "chatgpt"}
            }),
        );
        if args.default {
            activate_profile(settings, CONNECTION_ID, false)?;
        }
        Ok(())
    })?;
    if first {
        println!(
            "\nYou're using your ChatGPT plan\nRequests count toward your ChatGPT plan usage. Check your usage at {USAGE_URL}\n"
        );
    }
    println!(
        "ChatGPT connection saved as `{CONNECTION_ID}`. Switch to it with `/model` or `--connection {CONNECTION_ID}`."
    );
    Ok(0)
}

pub(crate) fn setup_chatgpt(home: &Home, make_default: bool) -> Result<u8> {
    login_chatgpt(
        home,
        ChatgptLoginArgs {
            port: DEFAULT_PORT,
            default: make_default,
            ..ChatgptLoginArgs::default()
        },
    )
}

pub(crate) fn logout_chatgpt(home: &Home) -> Result<u8> {
    let _lock = lock_auth(home)?;
    let mut data = load(home)?;
    let Some(active) = str_at(&data, "active").map(str::to_owned) else {
        println!("Not signed in.");
        return Ok(0);
    };
    let Some(acct) = data["accounts"].get(&active).and_then(Value::as_object) else {
        println!("Not signed in.");
        return Ok(0);
    };
    let Some(refresh_tok) = acct
        .get("refresh_token")
        .and_then(Value::as_str)
        .map(str::to_owned)
    else {
        println!("Not signed in.");
        return Ok(0);
    };
    let client_id = acct
        .get("client_id")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    let rt = crate::backend::runtime()?;
    let mut revoked = false;
    for attempt in 0..3 {
        let discovery = format!("{}/.well-known/openid-configuration", auth_base());
        let ok = rt.block_on(async {
            let meta = get_json(&discovery, Duration::from_secs(15)).await?;
            let endpoint = str_at(&meta, "revocation_endpoint")
                .context("Missing revocation_endpoint")?
                .to_owned();
            let (status, _) = post_form(
                &endpoint,
                &[
                    ("token", &refresh_tok),
                    ("token_type_hint", "refresh_token"),
                    ("client_id", &client_id),
                ],
                Duration::from_secs(15),
            )
            .await?;
            Ok::<u16, anyhow::Error>(status)
        });
        match ok {
            Ok(status) if (200..300).contains(&status) => {
                revoked = true;
                break;
            }
            Ok(status) if status < 500 => break,
            _ => std::thread::sleep(Duration::from_secs(attempt + 1)),
        }
    }
    if let Some(obj) = data["accounts"][&active].as_object_mut() {
        clear_tokens(obj);
    }
    save(home, &data)?;
    if revoked {
        println!("Signed out; the refresh token was revoked.");
    } else {
        println!(
            "Signed out locally, but revocation could not be confirmed. To be sure, disconnect Freehand in ChatGPT Settings."
        );
    }
    Ok(0)
}

fn use_key_profile(home: &Home, provider: &str, selector: &str) -> Result<()> {
    let config = json!({"provider":provider,"auth":"api_key","api_key_env":selector});
    let label = if provider == ANTHROPIC {
        "Anthropic"
    } else {
        "OpenAI"
    };
    session::update_settings(home, |settings| {
        let profiles = settings
            .entry("connections")
            .or_insert_with(|| json!({}))
            .as_object_mut()
            .context("connections must be an object")?;
        // Never reuse a gateway, custom URL or a plan sign-in for an API key.
        let existing = profiles
            .iter()
            .find(|(id, entry)| {
                let cfg = &entry["config"];
                !id.starts_with("toml-")
                    && cfg["gateway"].is_null()
                    && kind(cfg) == provider
                    && base(cfg) == base(&config)
                    && key_env(cfg) == Some(selector)
                    && cfg["auth"] == "api_key"
            })
            .map(|(id, _)| id.clone());
        let id = if let Some(id) = existing {
            id
        } else {
            let id = crate::random_hex::<6>()?;
            profiles.insert(id.clone(), json!({"name":label,"config":config}));
            id
        };
        activate_profile(settings, &id, false)
    })?;
    println!("New sessions use {label}.");
    Ok(())
}

fn first_direct_login(home: &Home, provider: &str) -> Result<bool> {
    let settings = Settings::load(home)?;
    let Some(current) = settings.profiles.get(&settings.active) else {
        return Ok(false);
    };
    let cfg = &current.cfg;
    // Do not displace configured custom endpoints, gateways, TOML profiles
    // or other credentials just because the new key is the first saved one.
    Ok(settings.active == "current"
        && kind(cfg) != provider
        && matches!(kind(cfg), RESPONSES | ANTHROPIC)
        && cfg["api_base"].is_null()
        && cfg["gateway"].is_null()
        && settings.raw["gateway"].is_null()
        && cfg["api_key_env"].is_null()
        && cfg["auth"]
            .as_str()
            .is_none_or(|m| matches!(m, "auto" | "api_key"))
        && !has_login(home)
        && saved_api_keys(home).is_empty()
        && ["OPENAI_API_KEY", "ANTHROPIC_API_KEY"]
            .iter()
            .all(|key| std::env::var_os(key).is_none_or(|v| v.is_empty())))
}

pub(crate) fn login_api_key(
    home: &Home,
    provider: &str,
    default_env: &str,
    args: KeyLoginArgs,
) -> Result<u8> {
    let env_name = args.key_env.as_deref().unwrap_or(default_env);
    ensure!(
        !env_name.is_empty()
            && !env_name.starts_with("FREEHAND_TOML_")
            && env_name.len() <= 200
            && env_name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'_'),
        "Invalid --key-env name"
    );
    let secret = read_secret(&format!("Paste your {provider} API key ({env_name}): "))?;
    ensure!(!secret.is_empty(), "No API key entered.");
    ensure!(
        secret.len() <= 20_000 && secret.bytes().all(|b| (33..=126).contains(&b)),
        "The API key contains invalid characters or whitespace."
    );
    let make_default =
        args.default || (args.key_env.is_none() && first_direct_login(home, provider)?);
    set_api_key(home, env_name, Some(&secret))?;
    println!("Saved {env_name} in {}/auth.json.", home.path.display());
    if make_default {
        use_key_profile(home, provider, env_name)?;
    }
    Ok(0)
}

pub(crate) fn logout_api_key(home: &Home, label: &str, env_name: &str) -> Result<u8> {
    if set_api_key(home, env_name, None)? {
        println!("Removed the saved {label} API key ({env_name}).");
    } else {
        println!("No {label} API key ({env_name}) is saved.");
    }
    Ok(0)
}

fn read_secret(prompt: &str) -> Result<String> {
    use std::io::IsTerminal;
    let stdin = io::stdin();
    if !stdin.is_terminal() {
        let mut buf = String::new();
        stdin.lock().read_to_string(&mut buf)?;
        return Ok(buf.trim().to_owned());
    }
    eprint!("{prompt}");
    let _ = io::stderr().flush();
    #[cfg(windows)]
    return crate::windows::hidden_input(&stdin);
    #[cfg(unix)]
    {
        let fd = stdin.as_raw_fd();
        let mut old: libc::termios = unsafe { std::mem::zeroed() };
        let echo_disabled = unsafe { libc::tcgetattr(fd, &mut old) == 0 };
        if echo_disabled {
            let mut no_echo = old;
            no_echo.c_lflag &= !libc::ECHO;
            unsafe { libc::tcsetattr(fd, libc::TCSANOW, &no_echo) };
        }
        let mut line = String::new();
        let res = stdin.read_line(&mut line);
        if echo_disabled {
            unsafe { libc::tcsetattr(fd, libc::TCSANOW, &old) };
            eprintln!();
        }
        res?;
        Ok(line.trim().to_owned())
    }
}

pub(crate) fn status_lines(home: &Home) -> Vec<String> {
    let mut lines = Vec::new();
    if let Some(acct) = active_account(home)
        && str_at(&acct, "refresh_token").is_some()
    {
        let who = str_at(&acct, "email")
            .or_else(|| str_at(&acct, "subject"))
            .unwrap_or("unknown");
        lines.push(format!("ChatGPT sign-in: {who}"));
        if acct["plan_usage"] == true {
            let left = acct["expires_at"].as_f64().unwrap_or(0.0) - now();
            let state = if left > 0.0 {
                format!("valid for {} min", (left / 60.0) as i64)
            } else {
                "expired (refreshes automatically)".into()
            };
            lines.push(format!("ChatGPT token: {state} ({USAGE_URL})"));
        } else {
            lines.push("ChatGPT plan usage: not granted (re-run login)".into());
        }
    } else {
        lines.push(format!(
            "ChatGPT sign-in: not signed in (`{} login chatgpt`)",
            home.edition.name()
        ));
    }
    let saved = saved_api_keys(home);
    if !saved.is_empty() {
        lines.push(format!("Saved API keys: {}", saved.join(", ")));
    }
    lines
}

#[cfg(test)]
mod native_settings {
    use super::*;
    use crate::{Edition, config::Options};

    #[test]
    fn malformed_auth_maps_are_not_overwritten() {
        let temp = tempfile::tempdir().unwrap();
        let home = Home::at(Edition::Darkmode, temp.path()).unwrap();
        let path = home.path.join("auth.json");
        for bad in [r#"{"accounts":[]}"#, r#"{"api_keys":null}"#] {
            fs::write(&path, bad).unwrap();
            assert!(set_api_key(&home, "TEST_KEY", Some("synthetic")).is_err());
            assert_eq!(fs::read_to_string(&path).unwrap(), bad);
        }
    }

    #[test]
    fn explicit_default_updates_profile_and_flat_settings_without_replacing_current() {
        let temp = tempfile::tempdir().unwrap();
        let home = Home::at(Edition::Darkmode, temp.path()).unwrap();
        let path = home.path.join("config.json");
        let old = json!({"provider":RESPONSES,"api_base":"https://local.invalid/v1",
            "api_key_env":"PREVIOUS","auth":"none","model":"old","context_window":100});
        let mut settings = old.clone();
        settings["active_connection"] = json!("current");
        settings["connections"] = json!({"current":{"name":"Unchanged", "config":old}});
        settings["theme"] = json!("dark");
        fs::write(&path, settings.to_string()).unwrap();
        for (provider, key, address) in [
            (ANTHROPIC, "CUSTOM_KEY", "https://api.anthropic.com"),
            (RESPONSES, "OPENAI_API_KEY", RESOURCE),
            (ANTHROPIC, "CUSTOM_KEY", "https://api.anthropic.com"),
        ] {
            use_key_profile(&home, provider, key).unwrap();
            let reloaded = Settings::load(&home).unwrap();
            let cfg = reloaded
                .effective(&home, &Options::default(), false)
                .unwrap();
            assert_eq!(kind(&cfg), provider);
            assert_eq!(base(&cfg), address);
            assert_eq!(key_env(&cfg), Some(key));
            assert_eq!(cfg["auth"], "api_key");
            assert_ne!(cfg["model"], "old");
            assert_ne!(cfg["context_window"], 100);
            assert_eq!(reloaded.raw["connections"]["current"]["config"], old);
            assert_eq!(reloaded.raw["theme"], "dark");
            assert_eq!(reloaded.raw["api_key_env"], key);
            assert_eq!(reloaded.raw["provider"], provider);
            assert!(reloaded.raw["api_base"].is_null());
        }
        assert_eq!(
            read_json(&path).unwrap()["connections"]
                .as_object()
                .unwrap()
                .len(),
            3
        );
    }
}
