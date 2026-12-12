//! Store turn checkpoints in a private Git repository, never in the user's index.
use std::collections::BTreeSet;
use std::fs::{self, File, OpenOptions, TryLockError};
use std::io::{Read, Seek, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, ensure};
use serde_json::json;

use crate::config::Home;
use crate::session::{self, Session};

const MAX_FILE: u64 = 1024 * 1024;
const MAX_PATCH: u64 = 16 * 1024 * 1024;

/// Shared while a turn is active, exclusive for undo. A second entrant
/// invalidates *both* turns, even if it exits before the first snapshot ends.
/// OS locks release on crash; no list of active PIDs or expiry heuristic.
pub(crate) struct WorkdirTurn {
    active: File,
}

impl Drop for WorkdirTurn {
    fn drop(&mut self) {
        // Do not wait for inherited copies of this owned descriptor to close.
        let _ = self.active.unlock();
    }
}

// Both editions can operate on the same project even with different home
// directories. Only opaque digests and advisory locks cross that boundary.
fn workdir_key(cwd: &Path) -> Result<PathBuf> {
    let uid = unsafe { libc::geteuid() };
    let dir = std::env::temp_dir().join(format!("freehand-turns-{uid}"));
    match fs::DirBuilder::new().mode(0o700).create(&dir) {
        Ok(()) => (),
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => (),
        Err(e) => return Err(e.into()),
    }
    let metadata = fs::symlink_metadata(&dir)?;
    ensure!(
        metadata.is_dir() && metadata.uid() == uid && metadata.mode() & 0o077 == 0,
        "Expected a private workdir lock directory"
    );
    Ok(dir.join(crate::hash(cwd.as_os_str().as_bytes())))
}

fn owner_id(session: &Session) -> String {
    crate::hash(session.dir.as_os_str().as_bytes())
}

impl WorkdirTurn {
    pub(crate) fn enter(cwd: &Path, session: &Session) -> Result<Self> {
        let key = workdir_key(cwd)?;
        // Serialize the short ownership check, not the model calls or tools.
        let _registration = session::lock_file(&key.with_extension("register"), false)?;
        let active = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .open(&key)?;
        let owner = match active.try_lock() {
            Ok(()) => {
                active.unlock()?;
                owner_id(session)
            }
            Err(TryLockError::WouldBlock) => String::new(),
            Err(TryLockError::Error(err)) => return Err(err.into()),
        };
        active.lock_shared()?;
        let mut turn = Self { active };
        turn.active.set_len(0)?;
        turn.active.write_all(owner.as_bytes())?;
        Ok(turn)
    }
}

fn unambiguous_turn(session: &Session, cwd: &Path) -> Result<()> {
    let owner = fs::read_to_string(workdir_key(cwd)?)?;
    ensure!(
        owner == owner_id(session),
        "Another session overlapped this turn in the same folder; cannot safely undo it"
    );
    Ok(())
}

pub(crate) struct Checkpoint {
    cwd: PathBuf,
    repo: PathBuf,
    before: String,
    excluded: BTreeSet<Vec<u8>>,
    hidden: BTreeSet<PathBuf>,
    started: f64,
}

fn git(cwd: &Path) -> Command {
    let mut cmd = Command::new("git");
    for (name, _) in std::env::vars_os() {
        if name.to_string_lossy().starts_with("GIT_") {
            cmd.env_remove(name);
        }
    }
    cmd.current_dir(cwd)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .args([
            "-c",
            "core.fsmonitor=false",
            "-c",
            "core.hooksPath=/dev/null",
            "-c",
            "core.quotePath=false",
        ]);
    cmd
}

fn run(mut cmd: Command, input: &[u8]) -> Result<Vec<u8>> {
    let mut stdin = tempfile::tempfile()?;
    stdin.write_all(input)?;
    stdin.rewind()?;
    let mut output = tempfile::tempfile()?;
    let mut child = cmd
        .stdin(stdin)
        .stdout(output.try_clone()?)
        .stderr(Stdio::null())
        .spawn()?;
    let deadline = Instant::now() + Duration::from_secs(30);
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(10)),
            result => {
                let _ = child.kill();
                let _ = child.wait();
                result?;
                anyhow::bail!("Git checkpoint timed out");
            }
        }
    };
    ensure!(
        status.success(),
        "Git could not complete the snapshot operation"
    );
    ensure!(
        output.metadata()?.len() <= MAX_PATCH,
        "Git checkpoint output exceeds 16 MiB"
    );
    output.rewind()?;
    let mut bytes = Vec::new();
    output.read_to_end(&mut bytes)?;
    Ok(bytes)
}

impl Checkpoint {
    fn command(&self) -> Command {
        let mut cmd = git(&self.cwd);
        cmd.arg("--git-dir")
            .arg(&self.repo)
            .arg("--work-tree")
            .arg(&self.cwd);
        cmd
    }

    pub(crate) fn begin(home: &Home, session: &Session, cwd: &Path) -> Result<Option<Self>> {
        match fs::remove_file(session.dir.join(".state/undo.json")) {
            Ok(()) => (),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => (),
            Err(err) => return Err(err.into()),
        }
        if cwd == Path::new("/")
            || std::env::home_dir()
                .and_then(|p| p.canonicalize().ok())
                .as_deref()
                == Some(cwd)
            || home.path.starts_with(cwd)
            || cwd.starts_with(&home.path)
        {
            return Ok(None);
        }
        let mut probe = git(cwd);
        probe.args(["rev-parse", "--is-inside-work-tree"]);
        if !run(probe, b"").is_ok_and(|out| out == b"true\n") {
            return Ok(None);
        }
        unambiguous_turn(session, cwd)?;
        let repo = session.dir.join(".state/undo.git");
        ensure!(
            !repo.is_symlink() && !session.dir.join(".state").is_symlink(),
            "Invalid checkpoint directory"
        );
        let mut checkpoint = Self {
            cwd: cwd.into(),
            repo,
            before: String::new(),
            excluded: BTreeSet::new(),
            hidden: BTreeSet::new(),
            started: crate::now(),
        };
        if !checkpoint.repo.join("HEAD").is_file() {
            let mut init = git(cwd);
            init.args(["init", "--bare", "-q"]).arg(&checkpoint.repo);
            run(init, b"")?;
        }
        // The session lock covers all access to this private index. A git
        // subprocess killed at our deadline may have left its lock behind.
        match fs::remove_file(checkpoint.repo.join("index.lock")) {
            Ok(()) => (),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => (),
            Err(e) => return Err(e.into()),
        }
        let mut config = checkpoint.command();
        config.args(["config", "core.bare", "false"]);
        run(config, b"")?;
        // An existing ignored file becoming visible is not a new file.
        // Remember only names (including collapsed directories), never contents.
        let mut ignored = git(cwd);
        ignored.args([
            "ls-files",
            "-z",
            "--others",
            "--ignored",
            "--exclude-standard",
            "--directory",
            "--",
            ".",
        ]);
        for name in run(ignored, b"")?
            .split(|&b| b == 0)
            .filter(|p| !p.is_empty())
        {
            checkpoint
                .hidden
                .insert(PathBuf::from(std::ffi::OsStr::from_bytes(name)));
        }
        checkpoint.before = checkpoint.tree()?;
        let mut pin = checkpoint.command();
        pin.args(["update-ref", "refs/freehand/before", &checkpoint.before]);
        run(pin, b"")?;
        Ok(Some(checkpoint))
    }

    fn tree(&mut self) -> Result<String> {
        let mut files = git(&self.cwd);
        files.args([
            "ls-files",
            "-z",
            "-t",
            "--cached",
            "--others",
            "--exclude-standard",
            "--",
            ".",
        ]);
        let files = run(files, b"")?;
        let mut paths = Vec::new();
        for entry in files.split(|&b| b == 0).filter(|p| !p.is_empty()) {
            let file = entry.get(2..).context("Invalid git ls-files record")?;
            let tracked = entry[0] != b'?';
            let rel = Path::new(std::ffi::OsStr::from_bytes(file));
            if rel.components().any(|part| {
                !matches!(part, std::path::Component::Normal(_)) || part.as_os_str() == ".git"
            }) || rel.ancestors().any(|parent| self.hidden.contains(parent))
            {
                continue;
            }
            if !tracked
                && rel.components().any(|part| {
                    matches!(
                        part.as_os_str().to_str(),
                        Some("node_modules" | ".venv" | "target")
                    )
                })
            {
                // A previously untracked build file can become tracked mid-turn.
                self.hidden.insert(rel.to_path_buf());
                continue;
            }
            let path = self.cwd.join(rel);
            let meta = match fs::symlink_metadata(&path) {
                Ok(meta) => meta,
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => continue,
                Err(err) => return Err(err.into()),
            };
            if (!meta.is_file() && !meta.is_symlink()) || meta.len() > MAX_FILE {
                self.excluded.insert(file.to_vec());
                continue;
            }
            if self.excluded.contains(file) {
                continue;
            }
            paths.extend_from_slice(file);
            paths.push(0);
        }
        let mut empty = self.command();
        empty.args(["read-tree", "--empty"]);
        run(empty, b"")?;
        if !paths.is_empty() {
            let mut add = self.command();
            add.args([
                "--literal-pathspecs",
                "add",
                "--force",
                "--pathspec-from-file=-",
                "--pathspec-file-nul",
            ]);
            run(add, &paths)?;
        }
        let mut tree = self.command();
        tree.arg("write-tree");
        Ok(String::from_utf8(run(tree, b"")?)?.trim().to_owned())
    }

    pub(crate) fn finish(mut self, session: &Session) -> Result<()> {
        let after = self.tree()?;
        unambiguous_turn(session, &self.cwd)?;
        let ended = crate::now();
        let mut pin = self.command();
        pin.args(["update-ref", "refs/freehand/after", &after]);
        run(pin, b"")?;
        let mut diff = self.command();
        diff.args([
            "diff",
            "--binary",
            "--no-ext-diff",
            "--no-textconv",
            "--no-renames",
            "--no-color",
            "--src-prefix=a/",
            "--dst-prefix=b/",
            &self.before,
            &after,
            "--",
            ".",
        ]);
        for path in &self.excluded {
            let mut spec = b":(exclude,literal)".to_vec();
            spec.extend(path);
            diff.arg(std::ffi::OsStr::from_bytes(&spec));
        }
        let patch = run(diff, b"")?;
        session::atomic_write(&session.dir.join(".state/undo.patch"), &patch)?;
        session::atomic_json(
            &session.dir.join(".state/undo.json"),
            &json!({"workdir":self.cwd, "started":self.started, "ended":ended,
                "journal_size":fs::metadata(session.dir.join("log/journal.jsonl")).ok().map(|m| m.len())}),
        )
    }
}

// Python does not take the Rust turn lock. Use its recorded checkpoint
// intervals as well, including an in-flight turn without an end time.
fn check_python_overlap(session: &Session, cwd: &Path, start: f64, end: f64) -> Result<()> {
    for entry in session
        .dir
        .parent()
        .context("Missing session root")?
        .read_dir()?
    {
        let entry = entry?;
        if entry.path() == session.dir || !entry.file_type()?.is_dir() {
            continue;
        }
        let index = entry.path().join("snapshots.json");
        if !index.is_file() {
            continue;
        }
        let Ok(cfg) = crate::read_json(&entry.path().join("config.json")) else {
            continue;
        };
        if cfg["workdir"]
            .as_str()
            .and_then(|d| Path::new(d).canonicalize().ok())
            .as_deref()
            != Some(cwd)
        {
            continue;
        }
        let records = crate::read_json(&index)?;
        for other in records
            .as_array()
            .context("Invalid Python checkpoint list")?
        {
            if other["owner"].as_str() == entry.file_name().to_str()
                && other["time"].as_f64().unwrap_or_default() < end
                && other["end_time"].as_f64().unwrap_or(f64::INFINITY) > start
            {
                anyhow::bail!("Another session overlapped this turn; cannot safely undo it");
            }
        }
    }
    Ok(())
}

pub(crate) fn change(session: &Session, undo: bool) -> Result<String> {
    let _lock = session.lock()?;
    let cwd = session.working_dir(&session.config()?)?;
    let state = crate::read_json(&session.dir.join(".state/undo.json"))
        .context("No Rust Git checkpoint for this turn")?;
    ensure!(
        state["workdir"].as_str() == cwd.to_str(),
        "The checkpoint is for a different folder"
    );
    let path = session.dir.join(".state/undo.patch");
    let patch = fs::read(&path)?;
    if patch.is_empty() {
        return Ok("No files changed in the last turn.".into());
    }
    if !undo {
        let mut cmd = git(&cwd);
        cmd.args(["apply", "--stat", "--summary", "-"]);
        return Ok(String::from_utf8_lossy(&run(cmd, &patch)?).trim().into());
    }
    let key = workdir_key(&cwd)?;
    let _registration = session::lock_file(&key.with_extension("register"), false)?;
    let _workdir =
        session::lock_file(&key, true).context("Another turn is active in this folder")?;
    let started = state["started"]
        .as_f64()
        .context("Cannot verify ownership of this old checkpoint")?;
    let ended = state["ended"].as_f64().context("No recorded end of turn")?;
    ensure!(
        state["journal_size"].as_u64()
            == fs::metadata(session.dir.join("log/journal.jsonl"))
                .ok()
                .map(|m| m.len()),
        "History changed after this checkpoint; cannot safely undo it"
    );
    check_python_overlap(session, &cwd, started, ended)?;
    let checkpoint = Checkpoint {
        cwd,
        repo: session.dir.join(".state/undo.git"),
        before: String::new(),
        excluded: BTreeSet::new(),
        hidden: BTreeSet::new(),
        started,
    };
    let mut apply = checkpoint.command();
    apply.args(["apply", "--reverse", "--whitespace=nowarn", "-"]);
    run(apply, &patch)
        .context("Undo did not apply; the files may have been edited since the turn")?;
    fs::remove_file(session.dir.join(".state/undo.json"))?;
    fs::remove_file(path)?;
    Ok(
        "Undid the last turn's file changes; the Git index and conversation were left intact."
            .into(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Edition, session::Surface};
    use tempfile::TempDir;

    fn fixture() -> Result<(TempDir, Home, PathBuf, Session)> {
        let root = tempfile::tempdir()?;
        let home = Home::at(Edition::Darkmode, &root.path().join("home"))?;
        let cwd = root.path().canonicalize()?.join("test project");
        fs::create_dir(&cwd)?;
        let mut init = git(&cwd);
        init.args(["init", "-q"]);
        run(init, b"")?;
        let session = Session::create(&home, Some(&cwd), json!({}), "", Surface::Terminal)?;
        Ok((root, home, cwd, session))
    }

    #[test]
    fn undo_preserves_existing_ignored_paths_and_tracks_real_target_sources() -> Result<()> {
        let (_root, home, cwd, session) = fixture()?;
        let tracked = cwd.join("src/target/mod.rs");
        fs::create_dir_all(tracked.parent().unwrap())?;
        fs::write(&tracked, "before\n")?;
        fs::write(cwd.join(".gitignore"), "old.txt\nprivate/\ntarget/\n")?;
        fs::create_dir(cwd.join("private"))?;
        for name in ["old.txt", "private/notes.txt"] {
            fs::write(cwd.join(name), "original")?;
        }
        let mut add = git(&cwd);
        add.args(["add", "-f", "src/target/mod.rs", ".gitignore"]);
        run(add, b"")?;
        let old_index = fs::read(cwd.join(".git/index"))?;
        {
            let _lock = session.lock()?;
            let _guard = WorkdirTurn::enter(&cwd, &session)?;
            let checkpoint = Checkpoint::begin(&home, &session, &cwd)?.unwrap();
            fs::write(&tracked, "new\n")?;
            fs::write(cwd.join(".gitignore"), "")?;
            fs::write(cwd.join("fresh.txt"), "added\n")?;
            checkpoint.finish(&session)?;
        }
        change(&session, true)?;
        assert_eq!(fs::read_to_string(&tracked)?, "before\n");
        assert!(!cwd.join("fresh.txt").exists());
        for name in ["old.txt", "private/notes.txt"] {
            assert_eq!(fs::read_to_string(cwd.join(name))?, "original");
        }
        assert_eq!(fs::read(cwd.join(".git/index"))?, old_index);
        Ok(())
    }

    #[test]
    fn overlap_rejects_both_turns_even_if_other_session_ends_first() -> Result<()> {
        let (root, home, cwd, a) = fixture()?;
        let other_home = Home::at(Edition::Lightweight, &root.path().join("other_home"))?;
        let b = Session::create(
            &other_home,
            Some(&cwd),
            json!({"harness_mode":"lightweight"}),
            "",
            Surface::Backend,
        )?;
        {
            let _lock = a.lock()?;
            let _first = WorkdirTurn::enter(&cwd, &a)?;
            let first = Checkpoint::begin(&home, &a, &cwd)?.unwrap();
            {
                let _lock = b.lock()?;
                let _second = WorkdirTurn::enter(&cwd, &b)?;
                assert!(Checkpoint::begin(&other_home, &b, &cwd).is_err());
                fs::write(cwd.join("other.txt"), "B")?;
            }
            assert!(first.finish(&a).is_err());
        }
        assert!(change(&a, true).is_err());
        assert_eq!(fs::read_to_string(cwd.join("other.txt"))?, "B");
        let _next = WorkdirTurn::enter(&cwd, &a)?;
        unambiguous_turn(&a, &cwd)?;
        Ok(())
    }

    #[test]
    fn stale_lock_is_private_and_later_message_invalidates_undo() -> Result<()> {
        let (_root, home, cwd, session) = fixture()?;
        let lock = cwd.join(".git/index.lock");
        let private = session.dir.join(".state/undo.git/index.lock");
        {
            let _lock = session.lock()?;
            let _turn = WorkdirTurn::enter(&cwd, &session)?;
            let before = Checkpoint::begin(&home, &session, &cwd)?.unwrap();
            before.finish(&session)?;
            fs::write(&lock, "unrelated")?;
            fs::write(&private, "stale")?;
            let next = Checkpoint::begin(&home, &session, &cwd)?.unwrap();
            fs::write(cwd.join("file"), "safe")?;
            next.finish(&session)?;
            assert!(!private.exists());
            assert_eq!(fs::read_to_string(&lock)?, "unrelated");
            session.record_message("headless", 1)?;
        }
        assert!(change(&session, true).is_err());
        assert_eq!(fs::read_to_string(cwd.join("file"))?, "safe");
        Ok(())
    }

    #[test]
    fn undo_rejects_overlapping_python_snapshot() -> Result<()> {
        let (_root, home, cwd, session) = fixture()?;
        let other = Session::create(&home, Some(&cwd), json!({}), "", Surface::Terminal)?;
        {
            let _lock = session.lock()?;
            let _guard = WorkdirTurn::enter(&cwd, &session)?;
            let checkpoint = Checkpoint::begin(&home, &session, &cwd)?.unwrap();
            session::atomic_json(
                &other.dir.join("snapshots.json"),
                &json!([{"owner":other.id,"time":crate::now()}]),
            )?;
            fs::write(cwd.join("python.txt"), "python")?;
            checkpoint.finish(&session)?;
        }
        let err = change(&session, true).unwrap_err();
        assert!(err.to_string().contains("overlapped"), "{err}");
        assert_eq!(fs::read_to_string(cwd.join("python.txt"))?, "python");
        Ok(())
    }
}
