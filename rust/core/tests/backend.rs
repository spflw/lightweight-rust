use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::mpsc;
use std::thread;
use std::time::Duration;

use freehand_native::Edition;
use freehand_native::backend::{
    Backend, Event, Operation, Role, SendTurn, TurnOptions, TurnResult, TurnStatus, Update,
};
use serde_json::{Value, json};

const WAIT: Duration = Duration::from_secs(5);

fn request(socket: &mut TcpStream) -> (String, Value) {
    socket.set_read_timeout(Some(WAIT)).unwrap();
    let mut reader = BufReader::new(socket);
    let mut first = String::new();
    reader.read_line(&mut first).unwrap();
    let mut len = 0;
    loop {
        let mut h = String::new();
        reader.read_line(&mut h).unwrap();
        if h == "\r\n" || h.is_empty() {
            break;
        }
        if let Some(value) = h.to_ascii_lowercase().strip_prefix("content-length:") {
            len = value.trim().parse().unwrap();
        }
    }
    let mut bytes = vec![0; len];
    reader.read_exact(&mut bytes).unwrap();
    (first, serde_json::from_slice(&bytes).unwrap_or(Value::Null))
}

fn response(socket: &mut TcpStream, data: Value) {
    let body = data.to_string();
    write!(
        socket,
        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n",
        body.len()
    )
    .unwrap();
    write!(socket, "Connection: close\r\n\r\n{body}").unwrap();
}

fn finish<T>(operation: &Operation<T>) -> (T, Vec<Event>) {
    let mut events = Vec::new();
    loop {
        match operation.recv_timeout(WAIT).unwrap() {
            Update::Event(event) => events.push(event),
            Update::Finished(result) => return (result.unwrap(), events),
        }
    }
}

fn configured(edition: Edition) -> (tempfile::TempDir, Backend, TcpListener) {
    let root = tempfile::tempdir().unwrap();
    let backend = Backend::open_at(edition, root.path()).unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let endpoint = listener.local_addr().unwrap();
    fs::write(
        root.path().join("providers.toml"),
        format!("[[provider]]\nid = 'fake'\nbase_url = 'http://{endpoint}/v1'\n"),
    )
    .unwrap();
    (root, backend, listener)
}

#[test]
fn native_backend_discovers_sends_reopens_and_resumes_without_desktop_toolkits() {
    let (_root, backend, listener) = configured(Edition::Darkmode);
    let server = thread::spawn(move || {
        for i in 0..3 {
            let mut socket = listener.accept().unwrap().0;
            let (route, body) = request(&mut socket);
            if i == 0 {
                assert!(route.starts_with("GET /v1/models "));
                response(&mut socket, json!({"data":[{"id":"native-test"}]}));
            } else {
                assert!(route.starts_with("POST /v1/chat/completions "));
                assert_eq!(body["model"], "native-test");
                let prompt = body["messages"][0]["content"].as_str().unwrap();
                assert!(
                    prompt.contains("/transcript.json") && prompt.contains("an image_url part")
                );
                assert!(!prompt.contains("{transcript_path}"));
                assert!(prompt.contains("## Progress updates"));
                assert_eq!(body["tools"].as_array().unwrap().len(), 1);
                if i == 2 {
                    assert!(body["messages"].to_string().contains("Привет!"));
                }
                response(
                    &mut socket,
                    json!({"choices":[{"message":{"content":if i == 1 {"Привет!"} else {"Continuing"}},"finish_reason":"stop"}]}),
                );
            }
        }
    });
    let profile = backend.connections().unwrap();
    assert_eq!(profile.active, "toml-fake");
    let (models, _) = finish(
        &backend
            .discover_models(TurnOptions::default(), None)
            .unwrap(),
    );
    assert_eq!(models, ["native-test"]);
    let (first, events) = finish(
        &backend
            .send(SendTurn {
                message: "Отдельный чат\nстрока".into(),
                options: TurnOptions {
                    model: Some(models[0].clone()),
                    ..Default::default()
                },
                ..Default::default()
            })
            .unwrap(),
    );
    assert_eq!(first.status, TurnStatus::Replied);
    assert!(
        matches!(&events[0],Event::SessionOpened { id, resumed:false } if id == &first.session_id)
    );
    let summary = backend.sessions().unwrap().pop().unwrap();
    assert_eq!(summary.title, "Отдельный чат");
    assert!(summary.project.is_none() && summary.workdir.is_dir());
    let (second, events) = finish(
        &backend
            .send(SendTurn {
                session: Some(first.session_id.clone()),
                message: "Continue".into(),
                ..Default::default()
            })
            .unwrap(),
    );
    assert_eq!(second.session_id, first.session_id);
    assert!(matches!(
        &events[0],
        Event::SessionOpened { resumed: true, .. }
    ));
    let conversation = backend.conversation(&second.session_id).unwrap();
    assert_eq!(conversation.connection, "toml-fake");
    assert_eq!(conversation.messages.len(), 4);
    assert_eq!(conversation.messages.last().unwrap().role, Role::Assistant);
    assert_eq!(conversation.messages.last().unwrap().text, "Continuing");
    server.join().unwrap();
}

#[test]
fn operation_cancels_and_reports_only_after_saving_the_partial_reply() {
    let (_root, backend, listener) = configured(Edition::Lightweight);
    let (tx, finish_server) = mpsc::channel();
    let server = thread::spawn(move || {
        let mut socket = listener.accept().unwrap().0;
        let _ = request(&mut socket);
        let delta = json!({"choices":[{"delta":{"content":"Partial response"}}]});
        write!(
            socket,
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\n\r\ndata: {delta}\n\n"
        )
        .unwrap();
        let _ = finish_server.recv_timeout(WAIT);
    });
    let op = backend
        .send(SendTurn {
            message: "Start".into(),
            options: TurnOptions {
                model: Some("fake".into()),
                ..Default::default()
            },
            ..Default::default()
        })
        .unwrap();
    loop {
        match op.recv_timeout(WAIT).unwrap() {
            Update::Event(Event::TextDelta(delta)) => {
                assert_eq!(delta, "Partial response");
                break;
            }
            Update::Finished(result) => panic!("Operation ended too early: {result:?}"),
            _ => (),
        }
    }
    op.cancel();
    let (result, _): (TurnResult, _) = finish(&op);
    assert_eq!(result.status, TurnStatus::Interrupted);
    let saved = backend.conversation(&result.session_id).unwrap();
    assert_eq!(saved.messages.last().unwrap().text, "Partial response");
    tx.send(()).unwrap();
    server.join().unwrap();
}
