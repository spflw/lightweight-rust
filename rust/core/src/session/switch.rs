//! Keep a provider-native transcript on disk, even when changing its API format.
//! A small commit marker lets an interrupted conversion restore its exact input files.
use super::{Session, atomic_json, atomic_write, json_bytes, parse_items};
use crate::config::{Home, base, key_env, kind, str_at};
use crate::{auth, engine, hash, now, provider, random_hex, read_json};
use anyhow::{Context, Result, bail, ensure};
use serde_json::{Value, json};
use std::fs;
#[cfg(unix)]
use std::fs::DirBuilder;
use std::io;
#[cfg(unix)]
use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};

const PATHS: [&str; 4] = [
    "transcript.json",
    ".state/transcript.last_good.json",
    ".state/meta.json",
    "config.json",
];
type Snapshot = [Option<Vec<u8>>; PATHS.len()];
type Fingerprints = [Option<String>; PATHS.len()];

pub(super) fn same_route(a: &Value, b: &Value) -> bool {
    str_at(a, "connection_id").unwrap_or("current")
        == str_at(b, "connection_id").unwrap_or("current")
        && kind(a) == kind(b)
        && base(a) == base(b)
        && key_env(a) == key_env(b)
        && str_at(a, "auth").unwrap_or("auto") == str_at(b, "auth").unwrap_or("auto")
}

pub(super) fn pending(session: &Session) -> PathBuf {
    session.dir.join(".state/provider-switch.pending.json")
}

fn archive_dir(session: &Session, tag: &str) -> PathBuf {
    session.dir.join(".state/provider-history").join(tag)
}

fn optional(path: &Path) -> Result<Option<Vec<u8>>> {
    match fs::read(path) {
        Ok(data) => Ok(Some(data)),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(err.into()),
    }
}

fn capture(session: &Session) -> Result<Snapshot> {
    let mut snapshot = std::array::from_fn(|_| None);
    for (bytes, path) in snapshot.iter_mut().zip(PATHS) {
        *bytes = optional(&session.dir.join(path))?;
    }
    Ok(snapshot)
}

fn archive_file(root: &Path, path: &str) -> PathBuf {
    root.join(path.rsplit('/').next().expect("fixed file name"))
}

fn fingerprints(snapshot: &Snapshot) -> Fingerprints {
    snapshot.each_ref().map(|bytes| bytes.as_ref().map(hash))
}

fn receive_text(items: &[Value], target: &str) -> Vec<Value> {
    let mut out = Vec::new();
    for row in items {
        // Only visible message text is portable. This never evaluates, copies or
        // normalizes a provider-specific call, result, picture or reasoning item.
        if row["context_only"] == true || str_at(row, "type").is_some_and(|kind| kind != "message")
        {
            continue;
        }
        let role = str_at(row, "role").unwrap_or_default();
        let text = provider::text(&row["content"]);
        if let Some(item) = visible(role, &text, target) {
            out.push(item);
        }
    }
    out
}

fn visible(role: &str, text: &str, target: &str) -> Option<Value> {
    let text = if role == "user" && text.starts_with("<context>") {
        text.rsplit_once("</context>")
            .map_or("", |(_, after)| after.trim())
    } else {
        text
    };
    if text.trim().is_empty()
        || (role == "user"
            && (text.starts_with("[harness]")
                || text.starts_with("The conversation history before this point was compacted into")
                // Rust's local shell sharing bundled raw output with the next
                // prompt, and older Python sessions used the same text prefix.
                // There is no trustworthy delimiter separating it from a prompt.
                || text.starts_with("I ran this command myself:\n$ ")))
    {
        return None;
    }
    match role {
        "user" => Some(provider::user(target, text, &[])),
        "assistant" => Some(provider::partial(target, text)),
        _ => None,
    }
}

pub(super) fn transfer_text(
    session: &Session,
    home: &Home,
    source: &Value,
    target: &Value,
) -> Result<()> {
    let previous = capture(session)?;
    let saved: Value =
        serde_json::from_slice(previous[3].as_deref().context("Missing session config")?)?;
    ensure!(
        &saved == source,
        "The current chat's configuration changed. Reopen /models."
    );
    let to = kind(target);
    let mut context = if let Some(raw) = previous[0].as_ref().or(previous[1].as_ref()) {
        let items = parse_items(raw)
            .context("The saved transcript is invalid; repair it before switching API formats")?;
        let projected = receive_text(&items, to);
        ensure!(
            items.is_empty() || !projected.is_empty(),
            "There is no transferable text in the active context. Start a new chat instead."
        );
        projected
    } else {
        // Some older sessions only have a journal. Respect rewinds through the
        // same visible-history replay that renders the conversation.
        session
            .history_events()?
            .iter()
            .filter(|row| row["context_only"] != true)
            .filter_map(|row| visible(str_at(row, "kind")?, str_at(row, "text")?, to))
            .collect()
    };
    if context
        .first()
        .is_some_and(|row| row["role"] == "assistant")
    {
        // A transcript trimmed to its last assistant message still needs a first
        // user message when translated to Anthropic's Messages API.
        context.insert(0, provider::user(to, "Earlier conversation:", &[]));
    }
    if context.is_empty() && previous[0].is_none() && previous[1].is_none() {
        ensure!(
            capture(session)? == previous,
            "The chat changed during model selection. Try again."
        );
        return atomic_json(&session.dir.join("config.json"), target);
    }
    let context = Value::Array(context);
    if auth::plan_signs(home, target) {
        ensure!(
            engine::estimate(&context) < crate::config::compaction_threshold(target),
            "This chat is at the context threshold for ChatGPT Plan. Use /new or shorten this chat before switching."
        );
    }

    let raw = json_bytes(&json!({"items":context}))?;
    let mut meta = previous[2]
        .as_deref()
        .map(serde_json::from_slice)
        .transpose()?
        .unwrap_or_else(
            || json!({"turn":0,"t0":now(),"notes":[],"cost_usd":0.0,"cost_known":true}),
        );
    let state = meta.as_object_mut().context("Invalid session state")?;
    state.remove("compaction_usage");
    state.insert("transcript_sha".into(), json!(hash(&raw)));
    state.insert("transcript_edit_pending".into(), json!(false));
    state.insert("last_context_tokens".into(), json!(0));
    // Keep the user-visible session directory/ID. Do not share its previous
    // provider cache key or provider-side session identity across services.
    state.insert("session_id".into(), json!(random_hex::<16>()?));
    let next = [
        Some(raw.clone()),
        Some(raw),
        Some(json_bytes(&meta)?),
        Some(json_bytes(target)?),
    ];
    commit(session, &previous, &next)
}

fn stage(session: &Session, before: &Snapshot, after: &Snapshot) -> Result<PathBuf> {
    ensure!(
        capture(session)? == *before,
        "The chat changed during model selection. Try again."
    );
    let tag = random_hex::<12>()?;
    let root = archive_dir(session, &tag);
    #[cfg(windows)]
    crate::windows::private_dir(&root)?;
    #[cfg(unix)]
    DirBuilder::new()
        .mode(0o700)
        .recursive(true)
        .create(&root)?;
    for (path, data) in PATHS.iter().zip(before) {
        if let Some(data) = data {
            atomic_write(&archive_file(&root, path), data)?;
        }
    }
    atomic_json(
        &pending(session),
        &json!({
            "archive":tag, "before":fingerprints(before), "after":fingerprints(after)
        }),
    )?;
    Ok(root)
}

fn install_one(path: &Path, data: Option<&[u8]>) -> Result<()> {
    if let Some(data) = data {
        atomic_write(path, data)?;
    } else if let Err(err) = fs::remove_file(path)
        && err.kind() != io::ErrorKind::NotFound
    {
        return Err(err.into());
    }
    Ok(())
}

fn commit(session: &Session, before: &Snapshot, after: &Snapshot) -> Result<()> {
    let archive = stage(session, before, after)?;
    let attempt = || -> Result<()> {
        for (i, path) in PATHS.iter().enumerate() {
            if before[i] == after[i] {
                continue;
            }
            let path = session.dir.join(path);
            ensure!(
                optional(&path)? == before[i],
                "The chat changed during model selection. The new connection was not applied."
            );
            install_one(&path, after[i].as_deref())?;
        }
        fs::remove_file(pending(session))?;
        Ok(())
    };
    if let Err(err) = attempt() {
        recover(session).with_context(|| {
            format!(
                "Provider switch interrupted; original files saved in {}",
                archive.display()
            )
        })?;
        return Err(err);
    }
    Ok(())
}

/// Called under session.lock. Return to the old route on an uncommitted switch;
/// never overwrite an external edit to either version while recovering.
pub(super) fn recover(session: &Session) -> Result<()> {
    let marker = pending(session);
    if !marker.try_exists()? {
        return Ok(());
    }
    let intent = read_json(&marker)?;
    let tag = str_at(&intent, "archive")
        .filter(|s| s.len() == 24 && s.bytes().all(|b| b.is_ascii_hexdigit()))
        .context("Invalid saved provider switch")?;
    let (a, b): (Fingerprints, Fingerprints) = (
        serde_json::from_value(intent["before"].clone())?,
        serde_json::from_value(intent["after"].clone())?,
    );
    let root = archive_dir(session, tag);
    let current = capture(session)?;
    let current_fingerprints = fingerprints(&current);
    let mut before = std::array::from_fn(|_| None);
    for (i, path) in PATHS.iter().enumerate() {
        before[i] = optional(&archive_file(&root, path))?;
        ensure!(
            current_fingerprints[i] == a[i] || current_fingerprints[i] == b[i],
            "A chat file changed during an interrupted provider switch. Original files are saved in {}",
            root.display()
        );
    }
    ensure!(
        fingerprints(&before) == a,
        "The archived pre-switch chat files are unavailable"
    );
    for (i, path) in PATHS.iter().enumerate() {
        if current_fingerprints[i] != a[i] {
            let destination = session.dir.join(path);
            if optional(&destination)? != current[i] {
                bail!(
                    "A chat file changed during recovery. Original files are saved in {}",
                    root.display()
                );
            }
            install_one(&destination, before[i].as_deref())?;
        }
    }
    fs::remove_file(marker)?;
    Ok(())
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::config::{ANTHROPIC, CHAT, RESPONSES};
    use crate::{Edition, session::Surface};
    use std::os::unix::fs::PermissionsExt;

    fn fixture(edition: Edition) -> Result<(tempfile::TempDir, Home, Session, Value)> {
        let temp = tempfile::tempdir()?;
        let home = Home::at(edition, &temp.path().join("home"))?;
        let cfg = json!({"provider":RESPONSES,"model":"source","auth":"none",
            "connection_id":"source","api_base":"http://127.0.0.1:19000/v1","harness_mode":edition.name()});
        let session = Session::create(&home, None, cfg, "fixture", Surface::Terminal)?;
        fs::create_dir_all(session.dir.join(".state"))?;
        let mut meta = json!({"turn":1,"session_id":"fixture-original-provider-id","status":"idle","cost_usd":0.1});
        session.save_items(&[
            json!({"role":"user","type":"message","content":[
                {"type":"input_text","text":"<context>PRIVATE_INJECTED</context>\n\nfirst message"},
                {"type":"input_image","image_url":"data:image/png;base64,PRIVATE_IMAGE"}]}),
            json!({"type":"reasoning","encrypted_content":"PRIVATE_OPAQUE"}),
            json!({"type":"function_call","name":"read","call_id":"c","arguments":"PRIVATE_ARGS"}),
            json!({"type":"function_call_output","call_id":"c","output":"PRIVATE_STDOUT"}),
            json!({"role":"assistant","type":"message","content":[
                {"type":"output_text","text":"visible reply"}]}),
        ], &mut meta)?;
        atomic_json(&session.dir.join(".state/meta.json"), &meta)?;
        session.journal(
            &json!(1),
            "user",
            json!({"text":"forgotten from active context"}),
        )?;
        let saved = session.config()?;
        Ok((temp, home, session, saved))
    }

    fn destination(to: &str) -> Value {
        json!({"provider":to,"model":"destination","auth":"none",
            "connection_id":"different","api_base":"http://127.0.0.1:19001/v1"})
    }

    #[test]
    fn wire_change_archives_raw_context_and_keeps_only_portable_active_text() -> Result<()> {
        for (edition, to) in [(Edition::Darkmode, CHAT), (Edition::Lightweight, ANTHROPIC)] {
            let (_temp, home, session, source) = fixture(edition)?;
            let previous = capture(&session)?;
            let journal_path = session.dir.join("log/journal.jsonl");
            let journal = fs::read(&journal_path)?;
            let meta_path = session.dir.join("session.json");
            let session_info = fs::read(&meta_path)?;
            let target = destination(to);
            session.switch_connection(&home, &source, &target, true)?;
            assert_eq!(session.config()?["model"], target["model"]);
            assert_eq!(session.config()?["provider"], target["provider"]);
            assert_eq!(
                session.items()?,
                [
                    provider::user(to, "first message", &[]),
                    provider::partial(to, "visible reply"),
                ]
            );
            assert!(!pending(&session).exists());
            assert_eq!(fs::read(journal_path)?, journal);
            assert_eq!(fs::read(meta_path)?, session_info);
            let meta = read_json(&session.dir.join(".state/meta.json"))?;
            assert_eq!(meta["cost_usd"], 0.1);
            assert_ne!(meta["session_id"], "fixture-original-provider-id");
            let archives = session.dir.join(".state/provider-history");
            let mut list = archives.read_dir()?;
            let saved = list.next().unwrap()?.path();
            assert!(list.next().is_none());
            assert_eq!(fs::metadata(&saved)?.permissions().mode() & 0o777, 0o700);
            for (file, bytes) in PATHS.iter().zip(previous) {
                let path = archive_file(&saved, file);
                assert_eq!(fs::read(&path)?, bytes.unwrap());
                assert_eq!(fs::metadata(path)?.permissions().mode() & 0o777, 0o600);
            }
        }
        Ok(())
    }

    #[test]
    fn wrong_transfer_scope_or_invalid_history_leaves_session_intact() -> Result<()> {
        let (_temp, home, session, source) = fixture(Edition::Darkmode)?;
        let before = capture(&session)?;
        let target = destination(CHAT);
        assert!(
            session
                .switch_connection(&home, &source, &target, false)
                .is_err()
        );
        assert!(
            session
                .switch_connection(&home, &target, &target, true)
                .is_err()
        );
        assert_eq!(capture(&session)?, before);
        fs::write(session.dir.join("transcript.json"), b"[malformed")?;
        let before = capture(&session)?;
        let error = session
            .switch_connection(&home, &source, &target, true)
            .unwrap_err();
        assert!(error.to_string().contains("invalid"));
        assert_eq!(capture(&session)?, before);
        assert!(!pending(&session).exists());
        assert!(!session.dir.join(".state/provider-history").exists());
        Ok(())
    }

    #[test]
    fn interrupted_switch_rolls_back_before_a_reader_sees_mixed_files() -> Result<()> {
        let (_temp, _home, session, source) = fixture(Edition::Darkmode)?;
        let before = capture(&session)?;
        let mut next = before.clone();
        next[0] = Some(b"{\"items\":[{\"role\":\"user\",\"content\":\"new wire\"}]}".to_vec());
        next[3] = Some(json_bytes(&destination(CHAT))?);
        stage(&session, &before, &next)?;
        install_one(&session.dir.join(PATHS[0]), next[0].as_deref())?;
        install_one(&session.dir.join(PATHS[3]), next[3].as_deref())?;
        assert_eq!(session.config()?, source);
        assert_eq!(capture(&session)?, before);
        assert!(!pending(&session).exists());
        Ok(())
    }

    #[test]
    fn rollback_refuses_to_overwrite_an_external_edit() -> Result<()> {
        let (_temp, _home, session, _source) = fixture(Edition::Darkmode)?;
        let before = capture(&session)?;
        let mut next = before.clone();
        next[3] = Some(json_bytes(&destination(CHAT))?);
        stage(&session, &before, &next)?;
        let new = b"{\"items\":[{\"role\":\"user\",\"content\":\"external edit\"}]}";
        fs::write(session.dir.join(PATHS[0]), new)?;
        assert!(session.config().is_err());
        assert_eq!(fs::read(session.dir.join(PATHS[0]))?, new);
        assert!(pending(&session).exists());
        Ok(())
    }

    #[test]
    fn anthropic_projection_drops_nested_tool_results_and_compaction_summary() {
        let records = [
            json!({"role":"user","content":[
                {"type":"tool_result","content":[{"type":"text","text":"PRIVATE_TOOL_OUTPUT"}]},
                {"type":"text","text":"visible independent text"}]}),
            json!({"role":"assistant","content":[
                {"type":"thinking","thinking":"PRIVATE_THOUGHT","signature":"PRIVATE_SIGNATURE"},
                {"type":"text","text":"visible answer"}]}),
            json!({"role":"user","content":[{"type":"text","text":
                "The conversation history before this point was compacted into the following summary:\nPRIVATE_SUMMARY"}]}),
            json!({"role":"user","content":"I ran this command myself:\n$ command\nPRIVATE_SHELL\n\nnext prompt"}),
        ];
        assert_eq!(
            receive_text(&records, RESPONSES),
            [
                provider::user(RESPONSES, "visible independent text", &[]),
                provider::partial(RESPONSES, "visible answer"),
            ]
        );
    }

    #[test]
    fn local_model_pick_and_same_wire_switch_keep_native_transcript_bytes() -> Result<()> {
        let (_temp, home, session, _source) = fixture(Edition::Lightweight)?;
        let before = capture(&session)?;
        session.set_terminal_model(&home, "another-model")?;
        let current = session.config()?;
        assert_eq!(current["model"], "another-model");
        assert_eq!(capture(&session)?[..3], before[..3]);
        session.switch_connection(&home, &current, &destination(RESPONSES), false)?;
        assert_eq!(capture(&session)?[..3], before[..3]);
        assert!(!session.dir.join(".state/provider-history").exists());
        Ok(())
    }
}
