use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::mpsc;
use std::thread;
use std::time::Duration;

use serde_json::{Value, json};
use tempfile::TempDir;

const KEY: &str = "synthetic-fixture-only-abcd1234";

fn mode() -> &'static str {
    if env!("CARGO_PKG_NAME") == "darkmoderust" {
        "darkmode"
    } else {
        "lightweight"
    }
}
fn exe() -> &'static str {
    option_env!("CARGO_BIN_EXE_lightweight")
        .or(option_env!("CARGO_BIN_EXE_darkmode"))
        .unwrap()
}
struct Fixture {
    root: TempDir,
}
impl Fixture {
    fn new() -> Self {
        let root = tempfile::tempdir().unwrap();
        fs::create_dir(root.path().join("project")).unwrap();
        fs::create_dir(root.path().join("other")).unwrap();
        Self { root }
    }
    fn command(&self) -> Command {
        let mut cmd = Command::new(exe());
        cmd.current_dir(self.root.path().join("project"))
            .env("HOME", self.root.path())
            .env_remove("FREEHAND_HOME")
            .env_remove("LIGHTWEIGHT_HOME")
            .env_remove("DARKMODE_HOME")
            .env_remove("HTTP_PROXY")
            .env_remove("HTTPS_PROXY")
            .env_remove("ALL_PROXY")
            .env_remove("http_proxy")
            .env_remove("https_proxy")
            .env_remove("all_proxy")
            .env("NO_PROXY", "127.0.0.1")
            .env("USER", "fixture-user");
        cmd
    }
    fn home(&self) -> PathBuf {
        self.root.path().join(format!(".{}", mode()))
    }
    fn toml(&self, port: u16, protocol: &str, key: bool) {
        fs::create_dir_all(self.home()).unwrap();
        let path = self.home().join("providers.toml");
        let auth = if key {
            format!("api_key = {KEY:?}")
        } else {
            "auth = \"none\"".into()
        };
        fs::write(&path,format!("[[provider]]\nid = 'fixture'\nprovider = '{protocol}'\nbase_url = 'http://127.0.0.1:{port}/v1'\n{auth}\n")).unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(0o600)).unwrap();
    }
}

fn request(socket: &mut TcpStream) -> (String, String, Value) {
    socket
        .set_read_timeout(Some(Duration::from_secs(3)))
        .unwrap();
    let mut reader = BufReader::new(socket);
    let mut headers = String::new();
    let mut first = String::new();
    reader.read_line(&mut first).unwrap();
    loop {
        let mut line = String::new();
        reader.read_line(&mut line).unwrap();
        if line == "\r\n" || line.is_empty() {
            break;
        }
        headers.push_str(&line);
    }
    let size = headers
        .lines()
        .find_map(|line| {
            line.to_ascii_lowercase()
                .strip_prefix("content-length:")
                .and_then(|n| n.trim().parse::<usize>().ok())
        })
        .unwrap_or_default();
    let mut bytes = vec![0; size];
    reader.read_exact(&mut bytes).unwrap();
    (
        first,
        headers,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}
fn respond(socket: &mut TcpStream, status: &str, content_type: &str, body: &str) {
    write!(socket,"HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",body.len()).unwrap();
}
fn send_json(socket: &mut TcpStream, value: Value) {
    respond(socket, "200 OK", "application/json", &value.to_string());
}
fn events(out: &Output) -> Vec<Value> {
    let stdout = String::from_utf8_lossy(&out.stdout);
    stdout
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect()
}
fn good(out: &Output) {
    assert!(
        out.status.success(),
        "{}\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn version_and_mode_keep_the_named_home() {
    let f = Fixture::new();
    let out = f.command().arg("--version").output().unwrap();
    good(&out);
    assert!(String::from_utf8_lossy(&out.stdout).starts_with(mode()));
    assert_eq!(
        f.home().metadata().unwrap().permissions().mode() & 0o777,
        0o700
    );
    assert!(!f.root.path().join(".freehand").exists());
    let opposite = if mode() == "darkmode" {
        "lightweight"
    } else {
        "darkmode"
    };
    assert!(!f.root.path().join(format!(".{opposite}")).exists());
    let help = f.command().arg("--help").output().unwrap();
    good(&help);
    assert!(!String::from_utf8_lossy(&help.stdout).contains("desktop"));
    let chosen = f.root.path().join("chosen");
    let fallback = f.root.path().join("fallback");
    good(
        &f.command()
            .env(format!("{}_HOME", mode().to_uppercase()), &chosen)
            .env("FREEHAND_HOME", &fallback)
            .args(["--mode", opposite, "--help"])
            .output()
            .unwrap(),
    );
    assert!(chosen.is_dir());
    assert!(!fallback.exists());
}

#[test]
fn chat_discovers_streams_runs_tools_and_resumes_saved_cwd() {
    let f = Fixture::new();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    f.toml(listener.local_addr().unwrap().port(), "openai-chat", true);
    let project = f.root.path().join("project").canonicalize().unwrap();
    fs::write(
        project.join("AGENTS.md"),
        "DO NOT SEND UNTRUSTED PROJECT INSTRUCTIONS",
    )
    .unwrap();
    let expected = project.clone();
    let identify = mode();
    let server = thread::spawn(move || {
        for i in 0..4 {
            let mut socket = listener.accept().unwrap().0;
            let (first, headers, body) = request(&mut socket);
            assert!(headers.contains(&format!("Bearer {KEY}")));
            if i == 0 {
                assert!(first.starts_with("GET /v1/models "));
                send_json(
                    &mut socket,
                    json!({"data":[{"id":"bad\nname"},{"id":"deepseek-v4-test"}]}),
                );
                continue;
            }
            assert!(first.starts_with("POST /v1/chat/completions "));
            assert_eq!(body["model"], "deepseek-v4-test");
            assert!(!body.to_string().contains(KEY));
            let names: Vec<_> = body["tools"]
                .as_array()
                .unwrap()
                .iter()
                .map(|x| x["function"]["name"].as_str().unwrap())
                .collect();
            if identify == "lightweight" {
                assert_eq!(
                    names,
                    [
                        "read",
                        "edit",
                        "write",
                        "find",
                        "grep",
                        "view_image",
                        "bash"
                    ]
                );
            } else {
                assert_eq!(names, ["bash"]);
            }
            if i == 1 {
                let msgs = body["messages"].to_string();
                assert!(msgs.contains(expected.to_str().unwrap()));
                assert!(!msgs.contains("DO NOT SEND UNTRUSTED"));
                let tool = json!({"command":"printf cwd=; pwd; printf key=%s \"${OPENAI_API_KEY-unset}\"", "description":"Check the current folder"}).to_string();
                let midpoint = tool.len() / 2;
                let chunks = [
                    json!({"choices":[{"delta":{"tool_calls":[{"index":0,"id":"call1","function":{"name":"bash","arguments":&tool[..midpoint]}}]}}]}),
                    json!({"choices":[{"delta":{"tool_calls":[{"index":0,"function":{"name":"bash","arguments":&tool[midpoint..]}}]},"finish_reason":"tool_calls"}]}),
                ];
                let body = format!(
                    "data: {}\r\n\r\ndata: {}\r\n\r\ndata: [DONE]\r\n\r\n",
                    chunks[0], chunks[1]
                );
                respond(&mut socket, "200 OK", "text/event-stream", &body);
            } else if i == 2 {
                let tool = body["messages"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .find(|x| x["role"] == "tool")
                    .unwrap();
                assert!(
                    tool["content"]
                        .as_str()
                        .unwrap()
                        .contains(expected.to_str().unwrap())
                );
                assert!(tool["content"].as_str().unwrap().contains("key=unset"));
                let a = json!({"choices":[{"delta":{"content":format!("Hello {}",&KEY[..10])}}]});
                let b = json!({"choices":[{"delta":{"content":format!("{} world",&KEY[10..])},"finish_reason":"stop"}]});
                let body = format!("data: {a}\n\ndata: {b}\n\ndata: [DONE]\n\n");
                respond(&mut socket, "200 OK", "text/event-stream", &body);
            } else {
                assert_eq!(
                    body["messages"].as_array().unwrap().last().unwrap()["content"],
                    "follow up"
                );
                send_json(
                    &mut socket,
                    json!({"choices":[{"message":{"content":"Resumed"},"finish_reason":"stop"}]}),
                );
            }
        }
    });
    let custom = f.root.path().join("custom.md");
    fs::write(&custom, "CUSTOM PROMPT\n").unwrap();
    let out = f
        .command()
        .env("OPENAI_API_KEY", KEY)
        .args([
            "--system-prompt",
            custom.to_str().unwrap(),
            "-p",
            "hello",
            "--json",
        ])
        .output()
        .unwrap();
    good(&out);
    let output = events(&out);
    assert_eq!(output.last().unwrap()["summary"], "Hello [redacted] world");
    let id = output[0]["id"].as_str().unwrap();
    let dir = f.home().join("sessions").join(id);
    let prompt = fs::read_to_string(dir.join("prompt.md")).unwrap();
    assert!(prompt.starts_with("CUSTOM PROMPT\n"));
    assert_eq!(
        prompt.len() > "CUSTOM PROMPT\n".len(),
        mode() == "lightweight"
    );
    for file in [
        "config.json",
        "transcript.json",
        "log/journal.jsonl",
        "log/outputs/t001_c1.txt",
    ] {
        assert!(!fs::read_to_string(dir.join(file)).unwrap().contains(KEY));
    }
    assert!(!String::from_utf8_lossy(&out.stdout).contains(KEY));
    let resumed = f
        .command()
        .current_dir(f.root.path().join("other"))
        .args(["--resume", &id[..20], "-p", "follow up"])
        .output()
        .unwrap();
    good(&resumed);
    assert_eq!(resumed.stdout, b"Resumed\n");
    let session: Value =
        serde_json::from_slice(&fs::read(dir.join("session.json")).unwrap()).unwrap();
    assert_eq!(session["cwd"], project.to_str().unwrap());
    good(
        &f.command()
            .args(["sessions", "export", id])
            .output()
            .unwrap(),
    );
    server.join().unwrap();
}

#[test]
fn blocked_redirect_and_override_do_not_send_profile_keys() {
    let f = Fixture::new();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let other = TcpListener::bind("127.0.0.1:0").unwrap();
    let new_address = format!("http://{}/v1", other.local_addr().unwrap());
    f.toml(listener.local_addr().unwrap().port(), "openai-chat", true);
    let redirect = new_address.clone();
    let server = thread::spawn(move || {
        let mut socket = listener.accept().unwrap().0;
        let (_, headers, _) = request(&mut socket);
        assert!(headers.contains(KEY));
        write!(socket,"HTTP/1.1 302 Found\r\nLocation: {redirect}/chat/completions\r\nContent-Length: 0\r\n\r\n").unwrap();
        let mut socket = other.accept().unwrap().0;
        let (_, headers, _) = request(&mut socket);
        assert!(!headers.to_ascii_lowercase().contains("authorization:"));
        send_json(
            &mut socket,
            json!({"choices":[{"message":{"content":"No inherited key"},"finish_reason":"stop"}]}),
        );
    });
    let out = f
        .command()
        .args(["--model", "fake", "-p", "test", "--json"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1));
    assert!(
        events(&out).last().unwrap()["summary"]
            .as_str()
            .unwrap()
            .contains("302")
    );
    let out = f
        .command()
        .env("OPENAI_API_KEY", KEY)
        .args(["--api-base", &new_address, "--model", "fake", "-p", "test"])
        .output()
        .unwrap();
    good(&out);
    assert_eq!(out.stdout, b"No inherited key\n");
    server.join().unwrap();
}

#[test]
fn responses_and_anthropic_save_native_messages() {
    for protocol in ["openai-responses", "anthropic"] {
        let f = Fixture::new();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        f.toml(listener.local_addr().unwrap().port(), protocol, true);
        let server = thread::spawn(move || {
            let mut socket = listener.accept().unwrap().0;
            let (first, headers, body) = request(&mut socket);
            if protocol == "openai-responses" {
                assert!(first.starts_with("POST /v1/responses"));
                assert!(headers.contains(&format!("Bearer {KEY}")));
                assert_eq!(body["input"][0]["type"], "message");
                let delta = json!({"type":"response.output_text.delta","delta":"Native"});
                let end = json!({"type":"response.completed","response":{"output":[{"type":"message","role":"assistant",
                    "content":[{"type":"output_text","text":"Native"}]}],"usage":{"input_tokens":5,"output_tokens":1}}});
                respond(
                    &mut socket,
                    "200 OK",
                    "text/event-stream",
                    &format!("data: {delta}\n\ndata: {end}\n\n"),
                );
            } else {
                assert!(first.starts_with("POST /v1/messages"));
                assert!(headers.contains(&format!("x-api-key: {KEY}")));
                assert_eq!(body["messages"][0]["content"][0]["type"], "text");
                let packets = [
                    json!({"type":"message_start","message":{"usage":{"input_tokens":5}}}),
                    json!({"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}),
                    json!({"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"Native"}}),
                    json!({"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"output_tokens":1}}),
                    json!({"type":"message_stop"}),
                ];
                let payload: String = packets.iter().map(|p| format!("data: {p}\n\n")).collect();
                respond(&mut socket, "200 OK", "text/event-stream", &payload);
            }
        });
        let out = f
            .command()
            .args(["--model", "fake", "-p", "test", "--json"])
            .output()
            .unwrap();
        good(&out);
        let rows = events(&out);
        assert!(
            rows.iter()
                .any(|row| row["type"] == "text" && row["delta"] == "Native")
        );
        assert_eq!(rows.last().unwrap()["usage"]["input_tokens"], 5);
        let path = Path::new(rows[0]["path"].as_str().unwrap()).join("transcript.json");
        let value: Value = serde_json::from_slice(&fs::read(path).unwrap()).unwrap();
        assert_eq!(value["items"][1]["content"][0]["text"], "Native");
        server.join().unwrap();
    }
}

#[test]
fn interrupt_keeps_partial_reply_and_excludes_competing_writer() {
    let f = Fixture::new();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    f.toml(listener.local_addr().unwrap().port(), "openai-chat", false);
    let (tx, rx) = mpsc::channel();
    let (finish, finished) = mpsc::channel();
    let server = thread::spawn(move || {
        let mut socket = listener.accept().unwrap().0;
        let _ = request(&mut socket);
        let packet = json!({"choices":[{"delta":{"content":"Partial text"}}]});
        write!(socket,"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\ndata: {packet}\n\n").unwrap();
        tx.send(()).unwrap();
        let _ = finished.recv_timeout(Duration::from_secs(5));
    });
    let mut child = f
        .command()
        .args(["--model", "fake", "-p", "test", "--json"])
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    rx.recv_timeout(Duration::from_secs(5)).unwrap();
    let stdout = child.stdout.take().unwrap();
    let mut reader = BufReader::new(stdout);
    let mut line = String::new();
    reader.read_line(&mut line).unwrap();
    let row: Value = serde_json::from_str(&line).unwrap();
    let id = row["id"].as_str().unwrap();
    loop {
        line.clear();
        assert!(reader.read_line(&mut line).unwrap() > 0);
        if line.contains("Partial text") {
            break;
        }
    }
    let blocked = f
        .command()
        .args(["--resume", id, "-p", "competing", "--json"])
        .output()
        .unwrap();
    assert_eq!(blocked.status.code(), Some(2));
    assert!(
        events(&blocked)[0]["summary"]
            .as_str()
            .unwrap()
            .contains("busy")
    );
    unsafe {
        assert_eq!(libc::kill(child.id() as i32, libc::SIGINT), 0);
    }
    assert_eq!(child.wait().unwrap().code(), Some(130));
    let path = f.home().join("sessions").join(id).join("transcript.json");
    let text = fs::read_to_string(path).unwrap();
    assert!(text.contains("Partial text"));
    assert!(!text.contains("competing"));
    finish.send(()).unwrap();
    server.join().unwrap();
}

#[test]
fn only_lightweight_can_use_structured_tools() {
    let f = Fixture::new();
    if mode() == "darkmode" {
        let out = f
            .command()
            .args(["--mode", "lightweight", "-p", "Make a text file"])
            .output()
            .unwrap();
        assert!(!out.status.success());
        assert!(String::from_utf8_lossy(&out.stderr).contains("Launch the other edition"));
        assert!(!f.home().join("sessions").exists());
        return;
    }
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    f.toml(listener.local_addr().unwrap().port(), "openai-chat", false);
    let server = thread::spawn(move || {
        for n in 0..3 {
            let mut socket = listener.accept().unwrap().0;
            let (_, _, body) = request(&mut socket);
            let name = if n == 0 { "write" } else { "edit" };
            assert!(
                body["tools"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|t| t["function"]["name"] == name)
            );
            if n == 2 {
                let result = body["messages"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .rev()
                    .find(|m| m["role"] == "tool")
                    .unwrap();
                assert!(
                    result["content"]
                        .as_str()
                        .unwrap()
                        .contains("Edited sample.txt")
                );
                send_json(
                    &mut socket,
                    json!({"choices":[{"message":{"content":"Saved"},"finish_reason":"stop"}]}),
                );
            } else {
                let args = if n == 0 {
                    json!({"path":"sample.txt","content":"Привет\r\n"})
                } else {
                    json!({"path":"sample.txt","old_text":"Привет\r\n","new_text":"Готово\r\n"})
                };
                let call = json!({"id":format!("fixture-{n}"),"type":"function",
                    "function":{"name":name,"arguments":args.to_string()}});
                send_json(
                    &mut socket,
                    json!({"choices":[{"message":{"tool_calls":[call]},"finish_reason":"tool_calls"}]}),
                );
            }
        }
    });
    let out = f
        .command()
        .args([
            "--model",
            "fake",
            "--mode",
            "lightweight",
            "-p",
            "Make a text file",
            "--json",
        ])
        .output()
        .unwrap();
    good(&out);
    let output = events(&out);
    let path = Path::new(output[0]["path"].as_str().unwrap());
    assert!(path.starts_with(f.home().canonicalize().unwrap()));
    assert_eq!(
        fs::read(f.root.path().join("project/sample.txt")).unwrap(),
        "Готово\r\n".as_bytes()
    );
    server.join().unwrap();
}

#[test]
fn stdin_can_continue_in_a_branch_without_modifying_the_original() {
    let f = Fixture::new();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    f.toml(listener.local_addr().unwrap().port(), "openai-chat", false);
    let server = thread::spawn(move || {
        for step in 0..2 {
            let mut socket = listener.accept().unwrap().0;
            let (_, _, body) = request(&mut socket);
            if step == 1 {
                let messages = body["messages"].as_array().unwrap();
                assert!(messages.iter().any(|m| m["content"] == "First reply"));
                assert_eq!(messages.last().unwrap()["content"], "Branch only");
            }
            let content = if step == 0 {
                "First reply"
            } else {
                "Branched reply"
            };
            send_json(
                &mut socket,
                json!({"choices":[{"message":{"content":content},"finish_reason":"stop"}]}),
            );
        }
    });
    let first = f
        .command()
        .args(["--model", "fake", "-p", "Start", "--json"])
        .output()
        .unwrap();
    good(&first);
    let rows = events(&first);
    let original = rows[0]["id"].as_str().unwrap();
    let transcript = Path::new(rows[0]["path"].as_str().unwrap()).join("transcript.json");
    let before = fs::read(&transcript).unwrap();
    let mut child = f
        .command()
        .args(["--resume", original, "--fork-session", "-p", "-", "--json"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(b"Branch only\n")
        .unwrap();
    let fork = child.wait_with_output().unwrap();
    good(&fork);
    let rows = events(&fork);
    let branch = rows[0]["id"].as_str().unwrap();
    assert_ne!(original, branch);
    assert_eq!(rows.last().unwrap()["summary"], "Branched reply");
    assert_eq!(fs::read(transcript).unwrap(), before);
    let exported = f
        .command()
        .args(["sessions", "export", branch])
        .output()
        .unwrap();
    good(&exported);
    let markdown = String::from_utf8(exported.stdout).unwrap();
    assert!(markdown.contains("## You\n\nBranch only"));
    assert!(markdown.contains("## Model\n\nBranched reply"));
    good(
        &f.command()
            .args(["sessions", "rm", branch, "-y"])
            .output()
            .unwrap(),
    );
    assert!(f.home().join("sessions").join(original).is_dir());
    assert!(!f.home().join("sessions").join(branch).exists());
    server.join().unwrap();
}

#[test]
fn gemini_login_and_usage_keep_router_tokens_out_of_cli_settings() {
    let f = Fixture::new();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port().to_string();
    let router = f.root.path().join("gemini-router");
    fs::write(&router, "#!/bin/sh\n[ \"$1\" = login ] && [ \"$2\" = --manual ] || exit 1\nprintf 'fixture' > \"$GEMINI_SUB_PROXY_STORE\"\n").unwrap();
    fs::set_permissions(&router, fs::Permissions::from_mode(0o700)).unwrap();
    let login = f
        .command()
        .env_remove("GEMINI_SUB_PROXY_API_KEY")
        .args([
            "login",
            "gemini",
            "--router",
            router.to_str().unwrap(),
            "--manual",
            "--port",
            &port,
            "--default",
        ])
        .output()
        .unwrap();
    good(&login);
    assert!(f.home().join("gemini-accounts.json").is_file());
    let config: Value =
        serde_json::from_slice(&fs::read(f.home().join("config.json")).unwrap()).unwrap();
    assert_eq!(config["active_connection"], "gemini-subscription");
    let server = thread::spawn(move || {
        for index in 0..2 {
            let mut socket = listener.accept().unwrap().0;
            let (line, headers, _) = request(&mut socket);
            assert!(!headers.to_ascii_lowercase().contains("authorization:"));
            if index == 0 {
                assert!(line.starts_with("GET /accounts "));
                send_json(
                    &mut socket,
                    json!({"accounts":[{"tier_id":"pro", "enabled":true,
                    "refresh_token":KEY,"available_models":["gemini-fixture"],
                    "quota_summary":{"gemini":{"5h":{"remaining":75,"reset_time":"2026-12-01T00:00:00Z"}}}}]}),
                );
            } else {
                assert!(line.starts_with("GET /v1/models "));
                send_json(&mut socket, json!({"data":[{"id":"gemini-fixture"}]}));
            }
        }
    });
    let usage = f
        .command()
        .args(["gemini", "usage", "--json"])
        .output()
        .unwrap();
    good(&usage);
    assert!(!String::from_utf8_lossy(&usage.stdout).contains(KEY));
    let payload: Value = serde_json::from_slice(&usage.stdout).unwrap();
    assert_eq!(payload["accounts"][0]["tier"], "pro");
    assert_eq!(
        payload["accounts"][0]["windows"]["gemini"]["5h"]["remaining"].as_f64(),
        Some(75.0)
    );
    let models = f.command().arg("models").output().unwrap();
    good(&models);
    assert_eq!(models.stdout, b"gemini-fixture\n");
    server.join().unwrap();
}

#[test]
fn empty_model_list_does_not_create_a_session() {
    let f = Fixture::new();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    f.toml(listener.local_addr().unwrap().port(), "openai-chat", false);
    let server = thread::spawn(move || {
        let mut socket = listener.accept().unwrap().0;
        let (first, _, _) = request(&mut socket);
        assert!(first.starts_with("GET /v1/models "));
        send_json(&mut socket, json!({"data":[]}));
    });
    let out = f
        .command()
        .args(["-p", "No models configured", "--json"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(2));
    assert!(
        events(&out)[0]["summary"]
            .as_str()
            .unwrap()
            .contains("no models")
    );
    assert!(!f.home().join("sessions").exists());
    server.join().unwrap();
}

#[test]
fn retry_transient_stream_failure_but_never_retry_or_keep_a_refusal() {
    let f = Fixture::new();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    f.toml(
        listener.local_addr().unwrap().port(),
        "openai-responses",
        false,
    );
    let server = thread::spawn(move || {
        let mut socket = listener.accept().unwrap().0;
        let (_, _, first) = request(&mut socket);
        let failure = json!({"type":"response.failed","response":{"status":"failed",
            "error":{"code":"server_error","retry_after_ms":0}}});
        respond(
            &mut socket,
            "200 OK",
            "text/event-stream",
            &format!("data: {failure}\n\n"),
        );
        drop(socket);
        let mut socket = listener.accept().unwrap().0;
        let (_, _, second) = request(&mut socket);
        assert_eq!(first["input"], second["input"]);
        // A complete call occurs before the refusal, then the stream is cut.
        let call = json!({"type":"response.output_item.done","item":{"type":"function_call",
            "call_id":"declined-fixture-call","name":"bash","arguments":r#"{"command":"printf fixture"}"#}});
        let refusal = json!({"type":"response.refusal.delta","delta":"declined-fixture-text"});
        respond(
            &mut socket,
            "200 OK",
            "text/event-stream",
            &format!("data: {call}\n\ndata: {refusal}\n\n"),
        );
    });
    let out = f
        .command()
        .args(["--model", "fake", "-p", "test", "--json"])
        .output()
        .unwrap();
    good(&out);
    let rows = events(&out);
    assert_eq!(rows.iter().filter(|row| row["type"] == "retry").count(), 1);
    assert!(!rows.iter().any(|row| row["type"] == "tool_start"));
    assert_eq!(rows.last().unwrap()["status"], "stopped_refusal");
    let dir = f
        .home()
        .join("sessions")
        .join(rows[0]["id"].as_str().unwrap());
    for name in ["transcript.json", "log/journal.jsonl"] {
        assert!(
            !fs::read_to_string(dir.join(name))
                .unwrap()
                .contains("declined-fixture")
        );
    }
    server.join().unwrap();
}
