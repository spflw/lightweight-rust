//! Read-only, on-demand model discovery for the terminal catalog.
use std::collections::{BTreeSet, HashSet};
use std::time::Duration;

use anyhow::{Context, Result, ensure};
use futures_util::{StreamExt, stream};
use reqwest::Url;
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

use super::{
    Credential, DiscoveredModel, Gateway, Home, RESPONSES, Settings, base, base_url, chosen_models,
    key_env, kind, str_at, valid_secret,
};

const IN_FLIGHT: usize = 4;
const MAX_PROFILES: usize = 16;
const PER_PROFILE: Duration = Duration::from_secs(6);
const BATCH: Duration = Duration::from_secs(12);

pub(crate) struct CatalogResult {
    pub(crate) id: String,
    pub(crate) models: Result<Vec<DiscoveredModel>>,
}

fn effective_profile(settings: &Settings, home: &Home, id: &str) -> Result<Value> {
    settings.effective(home, &settings.profile_options(id)?, false)
}

fn route(cfg: &Value) -> Option<(Url, &str, &str, Option<&str>)> {
    Some((
        base_url(base(cfg)).ok()?,
        kind(cfg),
        str_at(cfg, "auth").unwrap_or("auto"),
        key_env(cfg),
    ))
}

fn supported(cfg: &Value) -> bool {
    let Some((url, protocol, auth, _)) = route(cfg) else {
        return false;
    };
    if url.as_str().len() > 4096 {
        return false;
    }
    match auth {
        "auto" | "none" | "api_key" => true,
        "chatgpt" => protocol == RESPONSES && url.as_str() == crate::auth::RESOURCE,
        _ => false,
    }
}

/// Return bounded, deterministic profile IDs without contacting any provider.
/// A preferred model is not a full catalog; a nonempty saved list is.
pub(crate) fn catalog_candidates(
    settings: &Settings,
    home: &Home,
    skip: &HashSet<String>,
) -> Vec<String> {
    let synthetic_current = !settings.raw["connections"]["current"]["config"].is_object();
    let qualifies = |id: &str| {
        let profile = &settings.profiles[id];
        if skip.contains(id)
            || !profile.models.is_empty()
            || !["provider", "api_base", "auth", "api_key_env"]
                .iter()
                .any(|field| str_at(&profile.cfg, field).is_some())
        {
            return false;
        }
        let Ok(cfg) = effective_profile(settings, home, id) else {
            return false;
        };
        if !supported(&cfg) {
            return false;
        }
        if id == "current" && synthetic_current {
            // Legacy flat config only has its own identity when active. Never
            // query a mirrored/synthetic alias in addition to its named route.
            if settings.active != id {
                return false;
            }
            if settings
                .profiles
                .keys()
                .filter(|other| *other != id)
                .any(|other| {
                    effective_profile(settings, home, other)
                        .is_ok_and(|other_cfg| route(&cfg) == route(&other_cfg))
                })
            {
                return false;
            }
        }
        true
    };
    settings
        .profiles
        .get_key_value(&settings.active)
        .map(|(id, _)| id)
        .into_iter()
        .chain(
            settings
                .profiles
                .keys()
                .filter(|id| **id != settings.active),
        )
        .filter(|id| qualifies(id))
        .take(MAX_PROFILES)
        .cloned()
        .collect()
}

fn catalog_credential(settings: &Settings, home: &Home, cfg: &Value) -> Result<Credential> {
    // A profile with a named key belongs to that credential even if it is
    // currently missing. In the aggregate view never fall back to another
    // authorization method simply because its sign-in is available.
    let bound_key =
        str_at(cfg, "auth").unwrap_or("auto") == "auto" && str_at(cfg, "api_key_env").is_some();
    if bound_key || !crate::auth::plan_signs(home, cfg) {
        return Ok(Credential {
            token: settings.api_key_credential(home, cfg)?,
            chatgpt: false,
        });
    }
    ensure!(
        base_url(base(cfg))?.as_str() == crate::auth::RESOURCE,
        "ChatGPT catalog discovery uses only the official endpoint"
    );
    // A catalog view must not refresh, register, or switch an account. If
    // there is no usable cached plan token, fail this profile locally.
    let cached = crate::auth::active_account(home)
        .filter(|acct| {
            acct["plan_usage"] == true
                && acct["expires_at"]
                    .as_f64()
                    .is_some_and(|at| at > crate::now())
        })
        .and_then(|acct| {
            str_at(&acct, "access_token")
                .filter(|s| valid_secret(s))
                .map(str::to_owned)
        })
        .context("No valid cached ChatGPT token; sign in or run an explicit connection check")?;
    Ok(Credential {
        token: Some(cached),
        chatgpt: true,
    })
}

async fn discover_one(
    settings: &Settings,
    home: &Home,
    id: &str,
    cancel: &CancellationToken,
) -> Result<Vec<DiscoveredModel>> {
    let mut cfg = effective_profile(settings, home, id)?;
    let url = base_url(base(&cfg))?;
    // Resolve credentials against the exact saved profile first. Then give the
    // HTTP client the parsed endpoint (including its configured path).
    let credential = catalog_credential(settings, home, &cfg)?;
    cfg["api_base"] = json!(url.as_str().trim_end_matches('/'));
    chosen_models(Gateway::new(&cfg, credential)?, cancel).await
}

/// One GET per eligible profile, bounded in-flight; results do not depend on
/// the order or success of other providers. No settings or caches are written.
pub(crate) async fn discover_catalog(
    settings: &Settings,
    home: &Home,
    cancel: &CancellationToken,
    skip: &HashSet<String>,
    mut deliver: impl FnMut(CatalogResult),
) {
    if cancel.is_cancelled() {
        return;
    }
    let ids = catalog_candidates(settings, home, skip);
    let mut remaining: BTreeSet<_> = ids.iter().cloned().collect();
    let load = stream::iter(ids).map(|id| async move {
        let models = tokio::time::timeout(PER_PROFILE, discover_one(settings, home, &id, cancel))
            .await
            .unwrap_or_else(|_| Err(anyhow::anyhow!("Model-list check timed out")));
        CatalogResult { id, models }
    });
    let mut requests = load.buffer_unordered(IN_FLIGHT);
    let deadline = tokio::time::sleep(BATCH);
    tokio::pin!(deadline);
    while !remaining.is_empty() {
        tokio::select! {
            biased;
            _ = cancel.cancelled() => return,
            result = requests.next() => {
                let Some(result) = result else { return };
                remaining.remove(&result.id);
                deliver(result);
            }
            _ = &mut deadline => {
                drop(requests);
                for id in remaining {
                    if cancel.is_cancelled() {
                        return;
                    }
                    deliver(CatalogResult {
                        id,
                        models: Err(anyhow::anyhow!("Model catalog check timed out")),
                    });
                }
                return;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Edition, backend, session};
    use std::fs;
    use std::io::{BufRead, BufReader, Write};
    use std::net::{TcpListener, TcpStream};
    use std::time::Instant;

    fn home(edition: Edition) -> (tempfile::TempDir, Home) {
        let temp = tempfile::tempdir().unwrap();
        let home = Home::at(edition, temp.path()).unwrap();
        (temp, home)
    }

    #[test]
    fn candidates_skip_implicit_and_duplicate_aliases_but_not_preferred_model() {
        let (_temp, home) = home(Edition::Darkmode);
        let settings = Settings::load(&home).unwrap();
        let skip = HashSet::new();
        assert!(catalog_candidates(&settings, &home, &skip).is_empty());
        let legacy = json!({
            "provider":"openai-chat", "api_base":"http://127.0.0.1:39101/v1/", "auth":"none",
            "connections":{
                "alias":{"config":{"provider":"openai-chat","auth":"none",
                    "api_base":"http://127.0.0.1:39101/v1","model":"preferred"}},
                "saved":{"config":{"provider":"openai-chat","auth":"none",
                    "api_base":"http://127.0.0.1:39102/v1"},"models":["saved-only"]},
                "unsupported":{"config":{"provider":"openai-chat","auth":"google",
                    "api_base":"http://127.0.0.1:39103/v1"}},
                "blank":{"config":{}},
            }
        });
        fs::write(home.path.join("config.json"), legacy.to_string()).unwrap();
        let settings = Settings::load(&home).unwrap();
        assert_eq!(catalog_candidates(&settings, &home, &skip), ["alias"]);
        let skip = HashSet::from(["alias".to_owned()]);
        assert!(catalog_candidates(&settings, &home, &skip).is_empty());
    }

    #[test]
    fn expired_plan_catalog_credentials_fail_offline_without_rotation() {
        let (_temp, home) = home(Edition::Lightweight);
        let cfg = json!({"provider":"openai-responses","auth":"chatgpt"});
        let settings = Settings::load(&home).unwrap();
        let path = home.path.join("auth.json");
        let mut auth = json!({
            "active":"fixture",
            "accounts":{"fixture":{
                "access_token":"fake-cached", "refresh_token":"fake-do-not-exchange",
                "expires_at":crate::now() - 10.0, "plan_usage":true,
            }},
        });
        fs::write(&path, auth.to_string()).unwrap();
        let err = catalog_credential(&settings, &home, &cfg)
            .err()
            .unwrap()
            .to_string();
        assert!(err.contains("No valid cached ChatGPT token") && !err.contains("fake-"));
        assert_eq!(fs::read_to_string(&path).unwrap(), auth.to_string());
        assert!(!home.path.join("auth.lock").exists());
        auth["accounts"]["fixture"]["expires_at"] = json!(crate::now() + 300.0);
        fs::write(&path, auth.to_string()).unwrap();
        assert!(catalog_credential(&settings, &home, &cfg).unwrap().chatgpt);
        assert_eq!(fs::read_to_string(path).unwrap(), auth.to_string());
        let configured_key = json!({
            "provider":"openai-responses","auth":"auto",
            "api_key_env":format!("UNSET_CATALOG_TEST_{}", crate::random_hex::<6>().unwrap()),
        });
        let err = catalog_credential(&settings, &home, &configured_key)
            .err()
            .unwrap()
            .to_string();
        assert!(err.contains("No API key") && !err.contains("fake-cached"));
    }

    #[test]
    fn catalog_candidates_are_capped_and_prioritize_the_active_profile() {
        let (_temp, home) = home(Edition::Darkmode);
        let connections = (0..=MAX_PROFILES)
            .map(|number| {
                let id = format!("fixture-{number:02}");
                let cfg = json!({"config":{
                    "provider":"openai-chat", "auth":"none",
                    "api_base":format!("http://127.0.0.1:39101/{number}/v1"),
                }});
                (id, cfg)
            })
            .collect::<serde_json::Map<String, Value>>();
        let active = format!("fixture-{MAX_PROFILES:02}");
        let config = json!({"connections":connections,"active_connection":active});
        fs::write(home.path.join("config.json"), config.to_string()).unwrap();
        let settings = Settings::load(&home).unwrap();
        let ids = catalog_candidates(&settings, &home, &HashSet::new());
        assert_eq!(ids.len(), MAX_PROFILES);
        assert_eq!(ids[0], active);
    }

    fn request(stream: &mut TcpStream) -> (String, String) {
        // Darwin/BSD can inherit the nonblocking flag from the listener.
        // Wait for the HTTP bytes, but never let a stalled fixture hang a run.
        stream.set_nonblocking(false).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let mut reader = BufReader::new(stream);
        let mut line = String::new();
        reader
            .read_line(&mut line)
            .expect("fixture did not receive an HTTP request line");
        let mut words = line.split_whitespace();
        assert_eq!(words.next(), Some("GET"));
        let path = words
            .next()
            .expect("fixture request has no path")
            .to_owned();
        let mut auth = String::new();
        loop {
            line.clear();
            if reader.read_line(&mut line).unwrap() == 0 || line.trim().is_empty() {
                break;
            }
            if let Some((header, value)) = line.split_once(':')
                && header.eq_ignore_ascii_case("authorization")
            {
                auth = value.trim().to_owned();
            }
        }
        (path, auth)
    }

    fn respond(stream: &mut TcpStream, status: &str, body: &str) {
        write!(
            stream,
            "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        )
        .unwrap();
        stream.flush().unwrap();
    }

    #[test]
    fn catalog_dispatches_independently_and_keeps_each_profiles_auth() {
        let (_temp, home) = home(Edition::Darkmode);
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let addr = listener.local_addr().unwrap();
        let (unblock, released) = std::sync::mpsc::channel();
        let server = std::thread::spawn(move || {
            let now = Instant::now();
            let mut sockets = std::collections::BTreeMap::new();
            // Neither endpoint replies until both requests have arrived.
            while sockets.len() < 2 && now.elapsed() < Duration::from_secs(4) {
                match listener.accept() {
                    Ok((mut client, _)) => {
                        let (path, auth) = request(&mut client);
                        let expected = match path.as_str() {
                            "/alpha/v1/models" => "Bearer fake-alpha",
                            "/beta/v1/models" => "Bearer fake-beta",
                            _ => panic!("unexpected catalog route"),
                        };
                        assert_eq!(auth, expected);
                        assert!(sockets.insert(path, client).is_none());
                    }
                    Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    Err(err) => panic!("fixture socket: {err}"),
                }
            }
            assert_eq!(
                sockets.len(),
                2,
                "model lists were not requested in parallel"
            );
            respond(
                sockets.get_mut("/beta/v1/models").unwrap(),
                "502 Bad Gateway",
                r#"{"error":{"message":"fake-beta"}}"#,
            );
            // Beta's failure must be delivered while Alpha is still running.
            released.recv_timeout(Duration::from_secs(3)).unwrap();
            respond(
                sockets.get_mut("/alpha/v1/models").unwrap(),
                "200 OK",
                r#"{"data":[{"id":"result-alpha"},{"id":"echo-fake-alpha"}]}"#,
            );
        });
        let providers = format!(
            r#"
[[provider]]
id = "alpha"
base_url = "http://{addr}/alpha/v1"
api_key = "fake-alpha"
model = "preferred"

[[provider]]
id = "beta"
base_url = "http://{addr}/beta/v1"
api_key = "fake-beta"

[[provider]]
id = "saved"
base_url = "http://{addr}/never/v1"
auth = "none"
models = ["saved-only"]
"#
        );
        let path = home.path.join("providers.toml");
        session::atomic_write(&path, providers.as_bytes()).unwrap();
        let settings = Settings::load(&home).unwrap();
        let mut seen = Vec::new();
        let cancel = CancellationToken::new();
        backend::runtime().unwrap().block_on(discover_catalog(
            &settings,
            &home,
            &cancel,
            &HashSet::new(),
            |result| {
                if result.id == "toml-beta" {
                    unblock.send(()).unwrap();
                }
                seen.push(result);
            },
        ));
        server.join().unwrap();
        assert_eq!(seen.len(), 2);
        assert_eq!(seen[0].id, "toml-beta");
        let err = seen[0].models.as_ref().err().unwrap().to_string();
        assert!(err.contains("502") && !err.contains("fake-"));
        assert_eq!(seen[1].id, "toml-alpha");
        let ids = seen[1].models.as_ref().unwrap();
        assert_eq!(ids.len(), 1);
        assert_eq!(ids[0].id, "result-alpha");
        assert_eq!(fs::read_to_string(path).unwrap(), providers);
        assert!(!home.path.join("config.json").exists());
    }

    #[test]
    fn cancelled_catalog_delivers_nothing_and_drops_in_flight_requests() {
        let (_temp, home) = home(Edition::Lightweight);
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let addr = listener.local_addr().unwrap();
        let cancel = CancellationToken::new();
        let from_fixture = cancel.clone();
        let (worker_finished, keep_response_pending) = std::sync::mpsc::channel();
        let server = std::thread::spawn(move || {
            let deadline = Instant::now() + Duration::from_secs(4);
            while Instant::now() < deadline {
                match listener.accept() {
                    Ok((mut client, _)) => {
                        assert_eq!(request(&mut client), ("/v1/models".into(), "".into()));
                        from_fixture.cancel();
                        // Keep the response pending to ensure cancellation, not
                        // completion, advances the worker.
                        keep_response_pending
                            .recv_timeout(Duration::from_secs(5))
                            .expect("catalog still waits for the response after cancellation");
                        return;
                    }
                    Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    Err(err) => panic!("fixture socket: {err}"),
                }
            }
            panic!("catalog request did not start");
        });
        let providers =
            format!("[[provider]]\nid = 'fixture'\nbase_url = 'http://{addr}/v1'\nauth = 'none'\n");
        fs::write(home.path.join("providers.toml"), providers).unwrap();
        let settings = Settings::load(&home).unwrap();
        backend::runtime().unwrap().block_on(discover_catalog(
            &settings,
            &home,
            &cancel,
            &HashSet::new(),
            |_| panic!("cancelled selects must not publish results"),
        ));
        worker_finished.send(()).unwrap();
        server.join().unwrap();
        assert!(!home.path.join("config.json").exists());
    }
}
