mod connect;
mod evidence;
mod input;
mod models;
mod picker;
mod transcript;
mod view;

use std::collections::VecDeque;
use std::io::{self, IsTerminal};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, ensure};
use crossterm::event::{
    self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseEventKind,
};
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;
use unicode_width::UnicodeWidthStr;

use self::input::Input;
use self::picker::{Choice, Pick, Picker};
use self::transcript::Entry;
use self::view::{Line, Palette, Screen, clean};
use super::{exit_status, export, run_turn};
use crate::Edition;
use crate::backend::runtime;
use crate::config::{Home, Options, Settings, base, key_env, kind, str_at};
use crate::engine::{self, Outcome, Turn};
use crate::session::{self, Session, Surface};

const COMMANDS: &[(&str, &str)] = &[
    ("/copy", "copy the model's last reply"),
    ("/diff", "file changes since your last message"),
    (
        "/undo",
        "put the files back as they were before your last message",
    ),
    (
        "/fork",
        "copy this conversation into a new session and go on there",
    ),
    (
        "/thinking",
        "show the model's reasoning summaries (full) or leave them out",
    ),
    ("/export", "save this session as a web page or Markdown"),
    ("/new", "start a new session in this directory"),
    ("/resume", "switch to an earlier session"),
    ("/rename", "give this session a title"),
    (
        "/status",
        "model, credentials, context and cost of this session",
    ),
    ("/quit", "leave (Ctrl-D also works)"),
    ("/models", "list models and their providers"),
    ("/connect", "add a provider and discover its models"),
    ("/effort", "reasoning effort"),
    ("/usage", "this session's tokens and cost"),
    ("/theme", "dark or light colours, or auto (the terminal's)"),
    ("/mouse", "turn mouse capture off or back on"),
    ("/help", "commands and keys"),
];

pub(super) fn reserved(name: &str) -> bool {
    COMMANDS.iter().any(|(n, _)| *n == name)
        || matches!(
            name,
            "/model" | "/sessions" | "/clear" | "/branch" | "/exit"
        )
}

pub(super) fn pick_session(home: &Home, cwd: &Path) -> Result<Option<Session>> {
    let rows = session::for_cwd(home, cwd, true)?;
    if rows.is_empty() {
        eprintln!("No earlier session in this directory; starting a new one.");
        return Ok(None);
    }
    ensure!(
        io::stdin().is_terminal() && io::stdout().is_terminal(),
        "Choose a session by ID with --resume ID, or use -c to continue the latest."
    );
    let palette = Palette::new(str_at(&Settings::load(home)?.raw, "theme").unwrap_or("auto"));
    let mut screen = Screen::open(false)?;
    let mut picker = Picker::new(
        "Resume a session",
        "Esc starts a new session",
        rows.into_iter()
            .map(|row| Choice {
                label: if row.title.is_empty() {
                    "Untitled".into()
                } else {
                    row.title
                },
                detail: row.id.clone(),
                value: row.id,
            })
            .collect(),
    );
    loop {
        let (width, height) = dimensions();
        screen.draw(&picker.render(width, height, &palette), width, None)?;
        if let Event::Key(key) = event::read()?
            && key.kind != KeyEventKind::Release
        {
            match picker.key(key) {
                Pick::Selected(id) => return session::select(home, cwd, Some(&id)),
                Pick::Cancel => return Ok(None),
                _ => (),
            }
        }
    }
}

const SHORTCUTS: &[(&str, &str)] = &[
    ("enter", "send"),
    ("shift+enter", "new line"),
    ("esc", "interrupt"),
    ("ctrl+d", "leave"),
    ("ctrl+o", "show commands and output"),
    ("ctrl+r", "search input history"),
    ("↑↓", "input history"),
    ("pgup/pgdn", "scroll conversation"),
    ("alt+p", "open /models"),
    ("/", "commands"),
    ("@", "files"),
    ("!!command", "local shell, never shared"),
    ("!command", "share shell output with next message"),
];

pub(super) fn run(
    home: &Home,
    cwd: &Path,
    selected: Option<Session>,
    options: Options,
    first: Option<String>,
) -> Result<u8> {
    if !io::stdin().is_terminal() || !io::stdout().is_terminal() {
        let Some(task) = first else {
            anyhow::bail!("The interactive session needs a terminal; use -p for scripts.");
        };
        ensure!(
            !task.starts_with('!'),
            "Local shell commands require an interactive terminal."
        );
        let out = run_turn(
            home,
            cwd,
            selected.as_ref(),
            &options,
            Surface::Terminal,
            &task,
            &mut |_| {},
        )?;
        let code = exit_status(&out);
        if code == 0 {
            println!("{}", clean(&out.summary));
        } else {
            eprintln!("{}", clean(&out.summary));
        }
        return Ok(code);
    }
    let mut app = App::new(home.clone(), cwd.to_owned(), selected, options)?;
    let mut screen = Screen::open(app.mouse)?;
    if app.selected.is_none()
        && session::project_trust(home, cwd)?.is_none()
        && !app.confirm_project(&mut screen)?
    {
        return Ok(0);
    }
    if let Some(message) = first {
        app.submit(message);
    }
    let result = app.run(&mut screen);
    app.connect = None;
    app.cancel_catalogs();
    if result.is_err() && (app.active.is_some() || app.shell.is_some()) {
        app.leave();
        while app.active.is_some() || app.shell.is_some() {
            app.poll();
            std::thread::sleep(Duration::from_millis(10));
        }
    }
    drop(screen);
    let (width, height) = dimensions();
    let mut rows = app.log(width, height.saturating_sub(5));
    if let Some(s) = &app.selected {
        let usage = if app.tokens_in() > 0 {
            format!(
                " · {} in · {} out",
                kfmt(app.tokens_in()),
                kfmt(app.tokens_out())
            )
        } else {
            String::new()
        };
        rows.push(Line::styled(
            &format!(
                "Session saved{usage} · freehand -c resumes it here (or --resume {})",
                s.id
            ),
            app.palette.dim,
            0,
        ));
    }
    view::scrollback(&rows, width)?;
    result.map(|()| 0)
}

fn dimensions() -> (usize, usize) {
    let (w, h) = crossterm::terminal::size().unwrap_or((80, 24));
    (usize::from(w).max(8), usize::from(h).max(4))
}

struct Shell {
    cancel: CancellationToken,
    result: Receiver<Result<String>>,
    share_command: Option<String>,
}

struct Active {
    inbox: mpsc::Sender<String>,
    events: Receiver<Update>,
    cancel: CancellationToken,
    started: Instant,
    activity: String,
    reply: Option<usize>,
    accepted: bool,
    sent: String,
    evidence: evidence::Evidence,
}

enum Update {
    Event(Value),
    Done(Result<Outcome>),
}

#[derive(Clone)]
enum Item {
    Model(models::Target, String),
    ModelScope(models::Scope, Box<models::Selection>),
    Session(String),
    Effort(String),
}

struct App {
    home: Home,
    cwd: PathBuf,
    selected: Option<Session>,
    settings: Arc<Settings>,
    options: Options,
    config: Value,
    usage: Value,
    input: Input,
    entries: Vec<Entry>,
    palette: Palette,
    mouse: bool,
    expanded: bool,
    thinking: bool,
    help: Option<usize>,
    scroll: usize,
    picker: Option<Picker<Item>>,
    catalog_job: Option<models::CatalogJob>,
    catalog_cache: models::CatalogCache,
    connect: Option<connect::Wizard>,
    active: Option<Active>,
    shell: Option<Shell>,
    shared: String,
    waiting: VecDeque<String>,
    menu_at: usize,
    file_cache: Option<Vec<String>>,
    last_ctrl_c: Option<Instant>,
    quit: bool,
}

impl App {
    fn new(home: Home, cwd: PathBuf, selected: Option<Session>, options: Options) -> Result<Self> {
        let settings = Arc::new(Settings::load(&home)?);
        let palette = Palette::new(str_at(&settings.raw, "theme").unwrap_or("auto"));
        let mouse = settings.raw["mouse"] != false;
        let cwd = match &selected {
            Some(s) => s.working_dir(&s.config_for(home.edition)?)?,
            None => cwd,
        };
        let input = Input::new(home.path.join("history"), &cwd);
        let mut app = Self {
            home,
            cwd,
            selected,
            settings,
            options,
            config: Value::Null,
            usage: Value::Null,
            palette,
            mouse,
            input,
            entries: Vec::new(),
            waiting: VecDeque::new(),
            active: None,
            shell: None,
            shared: String::new(),
            picker: None,
            catalog_job: None,
            catalog_cache: models::CatalogCache::default(),
            connect: None,
            scroll: 0,
            menu_at: 0,
            file_cache: None,
            last_ctrl_c: None,
            quit: false,
            expanded: false,
            thinking: false,
            help: None,
        };
        app.refresh()?;
        app.replay()?;
        Ok(app)
    }

    fn confirm_project(&self, screen: &mut Screen) -> Result<bool> {
        let mut ask = Picker::new(
            "Do you trust the files in this folder?",
            self.cwd.display().to_string(),
            vec![
                Choice {
                    label: "Yes, I trust this folder".into(),
                    detail: "its AGENTS.md and project skills are loaded".into(),
                    value: true,
                },
                Choice {
                    label: "No".into(),
                    detail: "its AGENTS.md and project skills are left out".into(),
                    value: false,
                },
            ],
        );
        ask.filterable = false;
        loop {
            let (width, height) = dimensions();
            let mut rows = ask.render(width, height, &self.palette);
            let note = "Either way, commands run with your permissions: Freehand has no sandbox. \
                        Use a container for code you do not trust.";
            rows.splice(
                3..3,
                view::wrap(note, width.saturating_sub(1))
                    .into_iter()
                    .map(|line| Line::styled(&format!(" {line}"), self.palette.dim, 0)),
            );
            rows.truncate(height);
            screen.draw(&rows, width, None)?;
            if let Event::Key(key) = event::read()?
                && key.kind != KeyEventKind::Release
            {
                match ask.key(key) {
                    Pick::Selected(trusted) => {
                        session::set_trust(&self.home, &self.cwd, trusted)?;
                        return Ok(true);
                    }
                    Pick::Cancel => return Ok(false),
                    _ => (),
                }
            }
        }
    }

    fn refresh(&mut self) -> Result<()> {
        self.config = if let Some(s) = &self.selected {
            let mut cfg = s.config_for(self.home.edition)?;
            for (key, value) in [
                ("model", self.options.model.as_deref()),
                ("reasoning_effort", self.options.effort.as_deref()),
            ] {
                if let Some(value) = value {
                    cfg[key] = json!(value);
                }
            }
            cfg
        } else {
            self.settings.effective(&self.home, &self.options, true)?
        };
        self.usage = self
            .selected
            .as_ref()
            .and_then(|s| crate::read_json(&s.dir.join(".state/meta.json")).ok())
            .unwrap_or(Value::Null);
        Ok(())
    }

    fn replay(&mut self) -> Result<()> {
        self.entries.clear();
        self.scroll = 0;
        if let Some(s) = &self.selected {
            for (role, text) in s.history()? {
                if role == "user" {
                    self.entries.push(Entry::User(text));
                } else {
                    self.entries.push(Entry::Reply(text));
                }
            }
            let calls = self.usage["turn"].as_u64().unwrap_or_default();
            self.note(format!(
                "Resumed · {calls} model calls so far · {}",
                self.model_line()
            ));
        }
        Ok(())
    }

    fn model_line(&self) -> String {
        let mode = if self.config["harness_mode"] == "lightweight" {
            " · lightweight"
        } else {
            ""
        };
        format!(
            "{} ({}) · {}{mode}",
            self.model(),
            self.connection_name(),
            str_at(&self.config, "reasoning_effort").unwrap_or("high")
        )
    }

    fn model(&self) -> &str {
        str_at(&self.config, "model").unwrap_or("Auto model")
    }
    fn connection(&self) -> &str {
        str_at(&self.config, "connection_id").unwrap_or("current")
    }
    fn connection_name(&self) -> &str {
        if let Some(p) = self.settings.profiles.get(self.connection())
            && self.connection() != "current"
        {
            &p.name
        } else {
            self.config["provider"]
                .as_str()
                .unwrap_or("openai-responses")
        }
    }
    fn tokens_in(&self) -> u64 {
        self.usage["input_tokens"].as_u64().unwrap_or_default()
    }
    fn tokens_out(&self) -> u64 {
        self.usage["output_tokens"].as_u64().unwrap_or_default()
    }

    fn log(&self, width: usize, height: usize) -> Vec<Line> {
        let room = width.saturating_sub(if width >= 33 { 15 } else { 3 });
        let mut about = self.model_line();
        let provider = kind(&self.config);
        if provider != "openai-responses" {
            add_if_fits(&mut about, provider, room);
        }
        let creds = self.account();
        add_if_fits(&mut about, &creds, room);
        let cwd = short_path(&self.cwd, room);
        let transcript = transcript::rows(
            &self.entries,
            width,
            &self.palette,
            self.expanded,
            self.thinking,
        );
        let mut rows =
            self.palette
                .banner(width, height.saturating_sub(transcript.len()), &about, &cwd);
        rows.extend(transcript);
        rows
    }

    fn account(&self) -> String {
        if crate::auth::plan_signs(&self.home, &self.config) {
            let who = crate::auth::active_account(&self.home)
                .and_then(|a| {
                    str_at(&a, "email")
                        .or_else(|| str_at(&a, "subject"))
                        .map(str::to_owned)
                })
                .unwrap_or_else(|| "signed in".into());
            return format!("ChatGPT plan ({who})");
        }
        let key = key_env(&self.config);
        let credential = if key.is_some_and(|key| key.starts_with("FREEHAND_TOML_")) {
            "API key in providers.toml".into()
        } else if let Some(key) = key {
            if std::env::var_os(key).is_some_and(|s| !s.is_empty()) {
                format!("{key} in the environment")
            } else {
                format!("{key} configured")
            }
        } else {
            "no API key".into()
        };
        let address = base(&self.config);
        if address.is_empty() {
            credential
        } else {
            format!("{address} · {credential}")
        }
    }

    fn run(&mut self, screen: &mut Screen) -> Result<()> {
        let mut redraw = true;
        let mut last_timer = 0;
        while !self.quit || self.active.is_some() || self.shell.is_some() {
            // Let an already-queued Escape cancel a pending discovery before
            // polling its reply and committing the provider.
            if self.connect.is_none() || !event::poll(Duration::ZERO)? {
                redraw |= self.poll();
            }
            if let Some(active) = &self.active {
                let seconds = active.started.elapsed().as_secs();
                redraw |= seconds != last_timer;
                last_timer = seconds;
            }
            if self
                .last_ctrl_c
                .is_some_and(|t| t.elapsed() >= Duration::from_millis(1500))
            {
                self.last_ctrl_c = None;
                redraw = true;
            }
            if redraw {
                self.draw(screen)?;
                redraw = false;
            }
            if event::poll(Duration::from_millis(32))? {
                redraw = true;
                match event::read()? {
                    Event::Key(key) if key.kind != KeyEventKind::Release => self.key(key, screen),
                    Event::Paste(s) => {
                        if let Some(wizard) = &mut self.connect {
                            wizard.paste(s);
                        } else if self.picker.is_none() {
                            self.input.paste(&s);
                        }
                    }
                    Event::Mouse(e) => match e.kind {
                        MouseEventKind::ScrollUp => self.scroll = self.scroll.saturating_add(3),
                        MouseEventKind::ScrollDown => self.scroll = self.scroll.saturating_sub(3),
                        _ => (),
                    },
                    _ => (),
                }
            }
        }
        Ok(())
    }

    fn draw(&mut self, screen: &mut Screen) -> Result<()> {
        let (width, height) = dimensions();
        let p = &self.palette;
        let (bottom, cursor) = if let Some(wizard) = &self.connect {
            wizard.render(width, height, p)
        } else if let Some(picker) = &mut self.picker {
            (picker.render(width, height, p), None)
        } else {
            let mut out = Vec::new();
            if let Some(active) = &self.active {
                out.push(Line::styled(" ┆", p.rule, 0));
                let mut activity = Line::styled(" ● ", p.accent, 0);
                activity.push(&active.activity, Some(p.dim), 0);
                activity.push(
                    &format!(
                        "  {} · esc to interrupt",
                        duration(active.started.elapsed())
                    ),
                    Some(p.dim),
                    0,
                );
                out.push(activity);
                out.push(Line::default());
            } else if self.shell.is_some() {
                out.push(Line::styled(
                    " ● Running a local command… · esc to interrupt",
                    p.dim,
                    0,
                ));
            } else {
                out.push(Line::default());
            }
            if !self.waiting.is_empty() {
                out.push(Line::styled(
                    &format!("  {} queued · enter queues another", self.waiting.len()),
                    p.dim,
                    0,
                ));
            }
            out.push(Line::styled(&"─".repeat(width), p.rule, 0));
            let (lines, (at, col)) = self.input.lines(width);
            let limit = height.saturating_sub(7).clamp(1, 12);
            let start = at.saturating_add(1).saturating_sub(limit);
            let input_row = out.len() + at - start;
            for (i, line) in lines.iter().enumerate().skip(start).take(limit) {
                let mut row = Line::styled(if i == 0 { "› " } else { "  " }, p.accent, 1);
                if i == 0 && self.input.text.is_empty() {
                    row.push(
                        if self.active.is_some() {
                            "Queue for the next model call · Esc to interrupt"
                        } else {
                            "Ask anything · / commands · @ files"
                        },
                        Some(p.dim),
                        0,
                    );
                } else {
                    row.push(line, None, 0);
                }
                out.push(row);
            }
            out.push(Line::styled(&"─".repeat(width), p.rule, 0));
            let suggestions = self.suggestions();
            if let Some(page) = self.help {
                let count = height.saturating_sub(out.len() + 2).max(1);
                let pages = SHORTCUTS.len().div_ceil(count);
                let page = page.min(pages - 1);
                self.help = Some(page);
                for (key, meaning) in SHORTCUTS.iter().skip(page * count).take(count) {
                    let mut row = Line::styled(&format!("  {key:12}"), p.accent, 0);
                    row.push(meaning, Some(p.dim), 0);
                    out.push(row);
                }
                if pages > 1 {
                    out.push(Line::styled(
                        &format!(" {}/{pages} · ↑↓ more · esc close", page + 1),
                        p.dim,
                        0,
                    ));
                }
            } else if !suggestions.is_empty() {
                let selected = self.menu_at.min(suggestions.len() - 1);
                let max = height.saturating_sub(out.len() + 1).min(7);
                let start = selected.saturating_add(1).saturating_sub(max);
                for (i, (label, detail)) in suggestions.iter().enumerate().skip(start).take(max) {
                    let mut row =
                        Line::styled(if i == selected { " ❯ " } else { "   " }, p.accent, 1);
                    row.push(
                        &format!("{label:14}  "),
                        Some(if i == selected { p.accent } else { p.dim }),
                        0,
                    );
                    row.push(detail, Some(p.dim), 0);
                    out.push(row);
                }
            } else {
                out.push(self.footer(width));
            }
            (out, Some((input_row, (col + 2).min(width - 1))))
        };
        let top = height.saturating_sub(bottom.len());
        let mut log = self.log(width, top);
        self.scroll = self.scroll.min(log.len().saturating_sub(top));
        let end = log.len().saturating_sub(self.scroll);
        log.truncate(end);
        let mut rows = log.split_off(end.saturating_sub(top));
        rows.resize_with(top, Line::default);
        let hidden = bottom.len().saturating_sub(height);
        rows.extend(bottom.into_iter().skip(hidden));
        screen.draw(
            &rows,
            width,
            cursor.map(|(row, col)| (top + row.saturating_sub(hidden), col)),
        )?;
        Ok(())
    }

    fn footer(&self, width: usize) -> Line {
        let p = &self.palette;
        let left = format!("  {}", self.model_line());
        let ctrl_c_flash = self
            .last_ctrl_c
            .is_some_and(|t| t.elapsed() < Duration::from_millis(1500));
        let hint = if ctrl_c_flash {
            "Press Ctrl-C again to quit"
        } else if self.active.is_some() {
            "enter queues a message"
        } else {
            "? for shortcuts"
        };
        let mut row = Line::styled(&left, p.dim, 0);
        let used = self.usage["last_context_tokens"].as_u64().unwrap_or(0);
        let window = self.config["context_window"].as_u64().unwrap_or(0);
        let percent =
            (window > 0 && used > 0).then(|| (100.0 * used as f64 / window as f64).clamp(0., 100.));
        let available = width.saturating_sub(row.width() + 4);
        let right = percent.map(|n| format!("{n:.0}% context"));
        let hint_color = if ctrl_c_flash { p.accent } else { p.dim };
        if ctrl_c_flash
            || available >= hint.width() + right.as_deref().map_or(0, UnicodeWidthStr::width) + 2
        {
            row.push(&format!("   {hint}"), Some(hint_color), 0);
        }
        if let (Some(percent), Some(right)) = (percent, right) {
            let room = width.saturating_sub(row.width() + 4);
            let nominal = match width {
                0..72 => 0,
                72..90 => 16,
                90..100 => 24,
                100..140 => 40,
                _ => 48,
            };
            let bar = nominal.min(room.saturating_sub(13));
            if bar >= 8 {
                let label = format!(" {percent:.0}%");
                let filled = (bar as f64 * percent / 100.).round() as usize;
                row.push(
                    &" ".repeat(room.saturating_sub(bar + label.width() + 8) + 2),
                    None,
                    0,
                );
                row.push("context ", Some(p.dim), 0);
                row.push(&"━".repeat(filled), Some(p.accent), 0);
                row.push(&"─".repeat(bar - filled), Some(p.rule), 0);
                row.push(&label, Some(p.dim), 0);
            } else if room >= right.width() {
                row.push(
                    &" ".repeat(width.saturating_sub(row.width() + right.width() + 2)),
                    None,
                    0,
                );
                row.push(&right, Some(p.dim), 0);
            }
        }
        row
    }

    fn suggestions(&self) -> Vec<(String, &'static str)> {
        if self.input.text.starts_with('/') && !self.input.text.contains(char::is_whitespace) {
            return COMMANDS
                .iter()
                .filter(|(name, _)| name.starts_with(&self.input.text))
                .map(|(name, detail)| (name.to_string(), *detail))
                .collect();
        }
        if let Some((_, query)) = file_word(&self.input.text[..self.input.cursor])
            && let Some(files) = &self.file_cache
        {
            let q = query.to_lowercase();
            return files
                .iter()
                .filter(|file| file.to_lowercase().contains(&q))
                .take(50)
                .map(|file| (format!("@{file}"), ""))
                .collect();
        }
        Vec::new()
    }

    fn key(&mut self, key: KeyEvent, screen: &mut Screen) {
        if let Some(wizard) = &mut self.connect {
            if wizard.key(key, &self.home) {
                self.connect = None;
                self.note("Connection setup cancelled.");
            }
            return;
        }
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        if key.modifiers == KeyModifiers::ALT
            && matches!(key.code, KeyCode::Char('d' | 'D'))
            && let Some(picker) = &self.picker
            && picker.title == "Models"
        {
            let item = picker.selected().cloned();
            if let Err(err) = self.set_default_model(item)
                && let Some(picker) = &mut self.picker
            {
                picker.notice = Some(err.to_string());
            }
            return;
        }
        if let Some(picker) = &mut self.picker {
            let pick = picker.key(key);
            if !matches!(pick, Pick::Waiting) {
                self.picker = None;
                self.cancel_catalogs();
                let result = match pick {
                    Pick::Selected(item) => self.choose(item),
                    Pick::Cancel | Pick::Waiting => Ok(()),
                };
                if let Err(err) = result {
                    self.note(err.to_string());
                }
            }
            return;
        }
        if let Some(page) = self.help {
            match key.code {
                KeyCode::Up | KeyCode::PageUp => {
                    self.help = Some(page.saturating_sub(1));
                    return;
                }
                KeyCode::Down | KeyCode::PageDown => {
                    self.help = Some(page + 1);
                    return;
                }
                KeyCode::Esc => {
                    self.help = None;
                    return;
                }
                _ => (),
            }
        }
        if !matches!((key.code, ctrl), (KeyCode::Char('c'), true)) {
            self.last_ctrl_c = None;
        }
        match (key.code, ctrl) {
            (KeyCode::Char('d'), true) if self.input.text.is_empty() => self.leave(),
            (KeyCode::Char('c'), true) | (KeyCode::Esc, _) if self.shell.is_some() => {
                if let Some(shell) = &self.shell {
                    shell.cancel.cancel();
                }
            }
            (KeyCode::Char('c'), true) | (KeyCode::Esc, _) if self.active.is_some() => {
                self.last_ctrl_c = None;
                if let Some(active) = &mut self.active {
                    active.cancel.cancel();
                    active.activity = "Stopping…".into();
                }
            }
            (KeyCode::Char('c'), true) => {
                if !self.input.text.is_empty() {
                    self.menu_at = 0;
                    self.input.take();
                    self.last_ctrl_c = None;
                } else if self
                    .last_ctrl_c
                    .is_some_and(|t| t.elapsed() < Duration::from_millis(1500))
                {
                    self.last_ctrl_c = None;
                    self.leave();
                } else {
                    self.help = None;
                    self.last_ctrl_c = Some(Instant::now());
                }
            }
            (KeyCode::Esc, _) => {
                self.menu_at = 0;
                self.input.take();
            }
            (KeyCode::Char('o'), true) => self.expanded = !self.expanded,
            (KeyCode::Char('p'), false)
                if key.modifiers.contains(KeyModifiers::ALT)
                    && self.active.is_none()
                    && self.shell.is_none() =>
            {
                if let Err(err) = self.open_models() {
                    self.note(err.to_string());
                }
            }
            (KeyCode::Char('?'), false) if self.input.text.is_empty() => {
                self.help = self.help.is_none().then_some(0);
            }
            (KeyCode::PageUp, _) => {
                self.scroll = self.scroll.saturating_add(dimensions().1.saturating_sub(5))
            }
            (KeyCode::PageDown, _) => {
                self.scroll = self.scroll.saturating_sub(dimensions().1.saturating_sub(5))
            }
            (KeyCode::Enter, false)
                if !key
                    .modifiers
                    .intersects(KeyModifiers::SHIFT | KeyModifiers::ALT) =>
            {
                let suggestions = self.suggestions();
                if let Some((label, _)) =
                    suggestions.get(self.menu_at.min(suggestions.len().saturating_sub(1)))
                {
                    if label.starts_with('@') {
                        self.complete(label);
                        return;
                    }
                    if label != &self.input.text {
                        self.input.set(label.clone());
                    }
                }
                if self.input.text.ends_with('\\') {
                    self.input.text.pop();
                    self.input.cursor = self.input.text.len();
                    self.input.paste("\n");
                } else {
                    let text = self.input.take();
                    self.submit(text);
                }
            }
            (KeyCode::Tab, _) => {
                let choices = self.suggestions();
                if let Some((label, _)) =
                    choices.get(self.menu_at.min(choices.len().saturating_sub(1)))
                {
                    self.complete(label);
                }
            }
            (KeyCode::Up | KeyCode::Down, _) if !self.suggestions().is_empty() => {
                self.menu_at = if key.code == KeyCode::Up {
                    self.menu_at.saturating_sub(1)
                } else {
                    (self.menu_at + 1).min(self.suggestions().len() - 1)
                };
            }
            _ => {
                self.input.key(key);
                self.menu_at = 0;
                if self.file_cache.is_none()
                    && file_word(&self.input.text[..self.input.cursor]).is_some()
                {
                    self.file_cache = Some(project_paths(&self.cwd));
                }
            }
        }
        if let Err(err) = screen.mouse(self.mouse) {
            self.note(err.to_string());
        }
    }

    fn complete(&mut self, value: &str) {
        if value.starts_with('@') {
            if let Some((start, _)) = file_word(&self.input.text[..self.input.cursor]) {
                self.input
                    .text
                    .replace_range(start..self.input.cursor, &format!("{value} "));
                self.input.cursor = start + value.len() + 1;
            }
        } else {
            self.input.set(format!("{value} "));
        }
        self.menu_at = 0;
    }

    fn note(&mut self, message: impl Into<String>) {
        self.entries.push(Entry::Notice(message.into()));
    }

    fn leave(&mut self) {
        self.quit = true;
        self.connect = None;
        self.cancel_catalogs();
        if let Some(s) = &self.shell {
            s.cancel.cancel();
        }
        if let Some(a) = &self.active {
            a.cancel.cancel();
        }
    }

    // The local-only spelling must never pass through model input, history, or a retry.
    fn local_shell(&mut self, command: &str, share: bool) -> Result<()> {
        ensure!(self.active.is_none(), "Stop the current turn first (Esc).");
        if command.is_empty() {
            return Ok(());
        }
        let cancel = CancellationToken::new();
        let token = cancel.clone();
        let cfg = self.config.clone();
        let cwd = self.cwd.clone();
        let home = self.home.clone();
        let command = command.to_owned();
        let share_command = share.then(|| command.clone());
        let (tx, rx) = mpsc::channel();
        std::thread::Builder::new()
            .name("terminal shell".into())
            .spawn(move || {
                let result = runtime().and_then(|rt| {
                    // Use the ordinary hook, process-group cancellation and output bounds.
                    // Keep even the temporary output log out of the conversation.
                    let temp = tempfile::tempdir()?;
                    let key = key_env(&cfg).and_then(|name| std::env::var(name).ok());
                    let context = crate::tools::ToolContext {
                        home: &home,
                        session: temp.path(),
                        cfg: &cfg,
                        cwd: &cwd,
                        cancel: &token,
                        key: key.as_deref(),
                    };
                    let args = json!({"command":command});
                    let result = rt.block_on(context.run("bash", Some(&args), (0, 0)))?;
                    Ok(result.text)
                });
                let _ = tx.send(result);
            })?;
        self.shell = Some(Shell {
            cancel,
            result: rx,
            share_command,
        });
        Ok(())
    }

    fn poll_shell(&mut self) -> bool {
        let Some(shell) = &self.shell else {
            return false;
        };
        let result = match shell.result.try_recv() {
            Ok(result) => result,
            Err(TryRecvError::Disconnected) => Err(anyhow::anyhow!("The shell worker stopped")),
            Err(TryRecvError::Empty) => return false,
        };
        let shell = self.shell.take().unwrap();
        match result {
            Ok(output) => {
                if let Some(command) = shell.share_command {
                    self.shared.push_str(&format!(
                        "I ran this command myself:\n$ {command}\n{output}\n\n"
                    ));
                    self.note(
                        "Shell output will be shared with the next message in this conversation.",
                    );
                }
                self.note(output);
            }
            Err(err) => self.note(err.to_string()),
        }
        true
    }

    fn submit(&mut self, text: String) {
        self.help = None;
        self.scroll = 0;
        self.menu_at = 0;
        let literal = text.starts_with(char::is_whitespace);
        if text.trim().is_empty() {
            return;
        }
        if self.shell.is_some() {
            self.input.set(text);
            self.note("A local command is running. Esc stops it.");
            return;
        }
        if let Some(raw) = text.strip_prefix('!') {
            let (command, share) = raw.strip_prefix('!').map_or((raw, true), |s| (s, false));
            if let Err(err) = self.local_shell(command.trim(), share) {
                self.input.set(text);
                self.note(err.to_string());
            }
            return;
        }
        let text = text.trim_end();
        let (name, arg) = text
            .split_once(char::is_whitespace)
            .map_or((text, ""), |(n, a)| (n, a.trim()));
        // Do not save an accidentally inlined secret as input history.
        if !literal && name == "/connect" {
            if let Err(err) = self.command(name, arg) {
                self.note(err.to_string());
            }
            return;
        }
        if let Err(err) = self.input.remember(text) {
            self.note(format!("Cannot save input history: {err}"));
        }
        let name = match name {
            "/clear" => "/new",
            "/branch" => "/fork",
            "/exit" => "/quit",
            _ => name,
        };
        if !literal && reserved(name) {
            self.entries.push(Entry::Command(text.into()));
            if let Err(err) = self.command(name, arg) {
                self.note(err.to_string());
            }
            return;
        }
        let mut message = text.to_owned();
        if !literal && name.starts_with('/') {
            let trusted = if self.selected.is_some() {
                self.config["project_instructions"] == true
            } else {
                session::trust(&self.home, &self.cwd).unwrap_or(false)
            };
            if let Some(expanded) = super::commands::expand(&self.home, &self.cwd, trusted, text) {
                message = expanded;
            } else if name[1..]
                .bytes()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, b'-' | b'_'))
            {
                self.input.set(text.into());
                self.note(format!(
                    "No command {name}. Start with a space to send it literally."
                ));
                return;
            }
        }
        if let Some(active) = &self.active {
            if self.waiting.len() < 20 {
                // Keep a fallback copy until the engine acknowledges the message. An
                // already-final reply starts a new turn instead of dropping the input.
                let _ = active.inbox.send(message.clone());
                self.waiting.push_back(message);
            } else {
                self.input.set(text.into());
                self.note("The message queue is full.");
            }
        } else {
            if !self.shared.is_empty() {
                message.insert_str(0, &self.shared);
            }
            if let Err(err) = self.start(message) {
                self.input.set(text.into());
                self.note(err.to_string());
            } else {
                self.shared.clear();
            }
        }
    }

    fn command(&mut self, name: &str, arg: &str) -> Result<()> {
        if self.active.is_some() {
            ensure!(
                matches!(
                    name,
                    "/help" | "/status" | "/usage" | "/quit" | "/thinking" | "/theme" | "/mouse"
                ),
                "Stop the current turn first (Esc)."
            );
        }
        match name {
            "/quit" => self.leave(),
            "/diff" | "/undo" => {
                ensure!(arg.is_empty(), "Use /diff or /undo without arguments");
                let saved = self.selected.as_ref().context("No saved session yet")?;
                self.note(crate::snapshots::change(saved, name == "/undo")?);
            }
            "/new" => {
                let settings = Arc::new(Settings::load(&self.home)?);
                let mut options = self.options.clone();
                options.model = None;
                options.connection = None;
                options.ignore_saved_model = false;
                let config = settings.effective(&self.home, &options, true)?;
                self.shared.clear();
                self.selected = None;
                self.settings = settings;
                self.options = options;
                self.config = config;
                self.usage = Value::Null;
                self.replay()?;
            }
            "/resume" | "/sessions" if arg.is_empty() => {
                let all = name == "/sessions";
                let rows = session::summaries(&self.home)?
                    .into_iter()
                    .filter(|r| all || r.cwd == self.cwd)
                    .map(|r| Choice {
                        label: if r.title.is_empty() {
                            "Untitled".into()
                        } else {
                            r.title
                        },
                        detail: format!("{} · {}", r.id, short_path(&r.cwd, 48)),
                        value: Item::Session(r.id),
                    })
                    .collect::<Vec<_>>();
                if rows.is_empty() {
                    self.note("No sessions here yet.");
                } else {
                    self.picker = Some(Picker::new(
                        "Resume a session",
                        "Choose an earlier conversation",
                        rows,
                    ));
                }
            }
            "/resume" => self.choose(Item::Session(arg.into()))?,
            "/rename" => {
                ensure!(!arg.is_empty(), "Usage: /rename TITLE");
                let s = self.selected.as_ref().context("No saved session yet")?;
                s.rename(arg)?;
                self.note(format!("Renamed to {arg}"));
            }
            "/fork" => {
                let s = self.selected.as_ref().context("No session to fork")?;
                self.selected = Some(s.branch(&self.home)?);
                self.shared.clear();
                self.refresh()?;
                self.note(format!(
                    "Branched to {}",
                    self.selected.as_ref().unwrap().id
                ));
            }
            "/connect" => {
                ensure!(
                    arg.is_empty(),
                    "Use /connect without arguments; the wizard hides the API key."
                );
                self.connect = Some(connect::Wizard::new());
            }
            "/models" => {
                ensure!(arg.is_empty(), "Use /models without arguments.");
                self.open_models()?;
            }
            "/model" if arg.is_empty() => self.open_models()?,
            // A bare model ID is never permission to pick a different endpoint.
            "/model" => self.choose(Item::Model(models::Target::Bound, arg.into()))?,
            "/effort" if arg.is_empty() => {
                let rows: Vec<_> = ["none", "low", "medium", "high", "xhigh", "max"]
                    .into_iter()
                    .map(|s| Choice {
                        label: s.into(),
                        detail: if self.config["reasoning_effort"] == s {
                            "current".into()
                        } else {
                            String::new()
                        },
                        value: Item::Effort(s.into()),
                    })
                    .collect();
                let mut picker = Picker::new("Reasoning effort", "", rows);
                picker.initial = picker
                    .rows
                    .iter()
                    .position(|r| r.detail == "current")
                    .unwrap_or(0);
                picker.filterable = false;
                self.picker = Some(picker);
            }
            "/effort" => self.choose(Item::Effort(arg.into()))?,
            "/usage" | "/status" => {
                let cost = if self.usage["cost_known"] == true {
                    self.usage["cost_usd"].as_f64().map(|v| format!("${v:.4}"))
                } else {
                    None
                }
                .unwrap_or_else(|| "unknown".into());
                let tokens = format!(
                    "Tokens       in {} · out {}\nCost         {cost}",
                    kfmt(self.tokens_in()),
                    kfmt(self.tokens_out())
                );
                if name == "/status" {
                    self.note(format!(
                        "Model        {}\nAccount      {}\nContext      {} tokens\n{tokens}",
                        self.model_line(),
                        self.account(),
                        self.usage["last_context_tokens"].as_u64().unwrap_or(0)
                    ));
                } else {
                    self.note(tokens);
                }
            }
            "/help" => self.note(
                COMMANDS
                    .iter()
                    .map(|(name, desc)| format!("{name:14} {desc}"))
                    .collect::<Vec<_>>()
                    .join("\n"),
            ),
            "/theme" => {
                ensure!(
                    matches!(arg, "light" | "dark" | "auto"),
                    "Usage: /theme dark | light | auto"
                );
                self.palette = Palette::new(arg);
                session::set_preference(&self.home, "theme", json!(arg))?;
                self.note(format!("Theme: {arg}"));
            }
            "/mouse" => {
                ensure!(matches!(arg, "on" | "off" | ""), "Usage: /mouse on | off");
                self.mouse = if arg.is_empty() {
                    !self.mouse
                } else {
                    arg == "on"
                };
                session::set_preference(&self.home, "mouse", json!(self.mouse))?;
                self.note(if self.mouse {
                    "Mouse capture on"
                } else {
                    "Mouse capture off"
                });
            }
            "/thinking" => {
                ensure!(
                    matches!(arg, "full" | "off" | ""),
                    "Usage: /thinking full | off"
                );
                self.thinking = if arg.is_empty() {
                    !self.thinking
                } else {
                    arg == "full"
                };
                self.note(if self.thinking {
                    "Thinking: full"
                } else {
                    "Thinking: off"
                });
            }
            "/export" => {
                let s = self.selected.as_ref().context("No saved session yet")?;
                let path = if arg.is_empty() {
                    self.cwd.join(format!("{}.html", s.id))
                } else {
                    self.cwd.join(crate::expand_home(Path::new(arg)))
                };
                let html = path
                    .extension()
                    .and_then(|ext| ext.to_str())
                    .is_some_and(|ext| matches!(ext.to_ascii_lowercase().as_str(), "htm" | "html"));
                std::fs::write(&path, export(s, html)?)?;
                self.note(format!("Exported to {}", path.display()));
            }
            "/copy" => {
                let skip = if arg.is_empty() {
                    0
                } else {
                    arg.parse::<usize>()?.saturating_sub(1)
                };
                let text = self
                    .entries
                    .iter()
                    .rev()
                    .filter_map(|e| match e {
                        Entry::Reply(s) => Some(s),
                        _ => None,
                    })
                    .nth(skip)
                    .context("No matching reply")?;
                copy(text)?;
                self.note("Copied the model's reply");
            }
            _ => (),
        }
        Ok(())
    }

    fn choose(&mut self, item: Item) -> Result<()> {
        match item {
            Item::Session(id) => {
                let chosen = session::select(&self.home, &self.cwd, Some(&id))?
                    .context("No matching session")?;
                // Validate and render the new session before discarding the old one.
                let next = Self::new(
                    self.home.clone(),
                    self.cwd.clone(),
                    Some(chosen),
                    Options::default(),
                )?;
                self.cwd = next.cwd;
                self.selected = next.selected;
                self.settings = next.settings;
                self.options = next.options;
                self.config = next.config;
                self.usage = next.usage;
                self.entries = next.entries;
                self.input = next.input;
                self.shared.clear();
                self.file_cache = None;
                self.scroll = 0;
                self.menu_at = 0;
            }
            Item::Model(target, model) => self.choose_model(target, model)?,
            Item::ModelScope(scope, selection) => self.apply_model_scope(*selection, scope)?,
            Item::Effort(value) => {
                ensure!(
                    matches!(
                        value.as_str(),
                        "none" | "low" | "medium" | "high" | "xhigh" | "max"
                    ),
                    "Invalid effort"
                );
                self.options.effort = Some(value);
                self.refresh()?;
                self.note(format!(
                    "Reasoning effort: {}",
                    self.config["reasoning_effort"].as_str().unwrap_or_default()
                ));
            }
        }
        Ok(())
    }

    fn start(&mut self, text: String) -> Result<()> {
        self.cancel_catalogs();
        let (tx, rx) = mpsc::channel();
        let cancel = CancellationToken::new();
        let token = cancel.clone();
        let home = self.home.clone();
        let cwd = self.cwd.clone();
        let selected = self.selected.as_ref().map(clone_session);
        let mut options = self.options.clone();
        if selected.is_some() {
            options.connection = None;
        }
        let (inbox, messages) = mpsc::channel();
        let message = text.clone();
        std::thread::Builder::new()
            .name("terminal turn".into())
            .spawn(move || {
                let outcome = runtime().and_then(|rt| {
                    rt.block_on(engine::run_with_inbox(
                        Turn {
                            home: &home,
                            project: Some(&cwd),
                            resume: selected.as_ref(),
                            options: &options,
                            surface: Surface::Terminal,
                            message: &message,
                            images: &[],
                            cancel: token,
                        },
                        &mut |event| {
                            let _ = tx.send(Update::Event(event));
                        },
                        &messages,
                    ))
                });
                let _ = tx.send(Update::Done(outcome));
            })?;
        self.entries.push(Entry::User(text.clone()));
        for pending in &self.waiting {
            let _ = inbox.send(pending.clone());
        }
        self.active = Some(Active {
            inbox,
            events: rx,
            cancel,
            started: Instant::now(),
            activity: "Thinking…".into(),
            reply: None,
            accepted: false,
            sent: text,
            evidence: evidence::Evidence::default(),
        });
        Ok(())
    }

    fn poll(&mut self) -> bool {
        let mut changed = self.poll_shell();
        changed |= self.poll_catalogs();
        if let Some(wizard) = &mut self.connect {
            match wizard.poll(&self.home) {
                connect::Progress::Waiting => (),
                connect::Progress::Changed => changed = true,
                connect::Progress::Saved(id) => {
                    self.connect = None;
                    self.note("Provider added. The current chat was not changed.");
                    if self.flat_models(Some(&id)).is_err() {
                        self.note("Could not open the model list; try /models.");
                    }
                    changed = true;
                }
            }
        }
        for _ in 0..128 {
            let Some(active) = &self.active else {
                break;
            };
            match active.events.try_recv() {
                Ok(Update::Event(e)) => self.on_event(e),
                Ok(Update::Done(result)) => self.finish(result),
                Err(TryRecvError::Disconnected) => {
                    self.finish(Err(anyhow::anyhow!("The conversation worker stopped")))
                }
                Err(TryRecvError::Empty) => break,
            }
            changed = true;
        }
        changed
    }

    fn on_event(&mut self, e: Value) {
        let active = self.active.as_mut().unwrap();
        match e["type"].as_str() {
            Some("session") => active.accepted = true,
            Some("inbox") => {
                if let Some(text) = self.waiting.pop_front() {
                    self.entries.push(Entry::User(text));
                    active.reply = None;
                }
            }
            Some("terminal_notice") => self.note(e["text"].as_str().unwrap_or_default()),
            Some("model_call") => {
                active.activity = "Thinking…".into();
                active.reply = None;
            }
            Some("text" | "terminal_reply") => {
                let delta = e["delta"].as_str().unwrap_or_default();
                if e["type"] == "terminal_reply" && active.reply.is_some() {
                    return;
                }
                let index = *active.reply.get_or_insert_with(|| {
                    self.entries.push(Entry::Reply(String::new()));
                    self.entries.len() - 1
                });
                if let Entry::Reply(text) = &mut self.entries[index] {
                    text.push_str(delta);
                }
                active.activity = "Writing…".into();
            }
            Some("reasoning") => {
                let delta = e["delta"].as_str().unwrap_or_default();
                if let Some(Entry::Reasoning(text)) = self.entries.last_mut() {
                    text.push_str(delta);
                } else {
                    self.entries.push(Entry::Reasoning(delta.into()));
                }
            }
            Some("tool_start") => {
                let name = e["name"].as_str().unwrap_or_default();
                let label = transcript::label(name, &e["args"]);
                active.activity = (self.home.edition == Edition::Lightweight)
                    .then(|| evidence::activity(name, &e["args"]))
                    .flatten()
                    .or_else(|| str_at(&e["args"], "description").map(str::to_owned))
                    .unwrap_or_else(|| format!("Running {name}…"));
                active.evidence.started(name, &e["args"]);
                self.entries.push(Entry::Tool {
                    name: name.into(),
                    label,
                    result: None,
                    ok: None,
                });
            }
            Some("tool_end") => {
                active.evidence.ended(&e);
                if let Some(Entry::Tool { result, ok, .. }) = self
                    .entries
                    .iter_mut()
                    .rev()
                    .find(|r| matches!(r, Entry::Tool { result: None, .. }))
                {
                    *result = e["result"].as_str().map(str::to_owned);
                    *ok = e["ok"].as_bool();
                }
                active.activity = "Thinking…".into();
            }
            Some("retry") => {
                if let Some(i) = active.reply.take() {
                    self.entries.truncate(i);
                }
                active.activity = format!("Retrying: {}", e["reason"].as_str().unwrap_or_default());
            }
            Some("compaction_start") => active.activity = "Compacting context…".into(),
            Some("compaction") => self.note("Context compacted; original transcript archived"),
            Some("compaction_failed") => self.note(format!(
                "Context compaction skipped: {}",
                e["error"].as_str().unwrap_or_default()
            )),
            Some("context_edit") => self.note("↺ The context changed"),
            _ => (),
        }
    }

    fn finish(&mut self, result: Result<Outcome>) {
        let active = self.active.take().unwrap();
        let lightweight = self.home.edition == Edition::Lightweight;
        let receipt = |text: String| {
            if lightweight {
                format!("{text} · {}", active.evidence.receipt())
            } else {
                text
            }
        };
        let mut success = false;
        match result {
            Ok(out) => {
                let status = exit_status(&out);
                success = matches!(out.status.as_str(), "done" | "replied");
                let msg = if success {
                    if active.reply.is_none() && !out.summary.is_empty() {
                        self.entries.push(Entry::Reply(out.summary));
                    }
                    format!("Worked for {}", duration(active.started.elapsed()))
                } else if status == 130 {
                    "Interrupted".into()
                } else {
                    out.summary
                };
                self.entries.push(Entry::Receipt(receipt(msg), success));
                self.selected = Some(out.session);
                self.options.model = None;
                self.options.prompt = None;
                self.options.connection = None;
                if let Err(err) = self.refresh() {
                    self.note(err.to_string());
                }
            }
            Err(err) => {
                self.entries
                    .push(Entry::Receipt(receipt(err.to_string()), false));
                if !active.accepted && self.input.text.is_empty() {
                    self.input.set(active.sent);
                }
            }
        }
        if self.quit || self.waiting.is_empty() {
            return;
        }
        if success {
            if let Some(next) = self.waiting.pop_front()
                && let Err(err) = self.start(next.clone())
            {
                self.waiting.push_front(next);
                self.note(err.to_string());
            }
        } else if self.input.text.is_empty() {
            self.input
                .set(self.waiting.drain(..).collect::<Vec<_>>().join("\n\n"));
        } else {
            let draft = self.input.take();
            self.input.set(
                std::iter::once(draft)
                    .chain(self.waiting.drain(..))
                    .collect::<Vec<_>>()
                    .join("\n\n"),
            );
        }
    }
}

fn clone_session(s: &Session) -> Session {
    Session {
        dir: s.dir.clone(),
        id: s.id.clone(),
    }
}

fn add_if_fits(line: &mut String, text: &str, limit: usize) {
    if !text.is_empty() && line.width() + text.width() + 3 <= limit {
        line.push_str(" · ");
        line.push_str(text);
    }
}

fn short_path(path: &Path, width: usize) -> String {
    let text = if let Some(home) = std::env::home_dir()
        && let Ok(rel) = path.strip_prefix(home)
    {
        if rel.as_os_str().is_empty() {
            "~".into()
        } else {
            format!("~/{}", rel.display())
        }
    } else {
        path.to_string_lossy().into_owned()
    };
    if text.width() <= width {
        return text;
    }
    let mut left = width.saturating_sub(1);
    let suffix = text
        .char_indices()
        .rev()
        .take_while(|(_, c)| {
            let n = unicode_width::UnicodeWidthChar::width(*c).unwrap_or(0);
            if n > left {
                false
            } else {
                left -= n;
                true
            }
        })
        .last()
        .map_or(text.len(), |(i, _)| i);
    format!("…{}", &text[suffix..])
}

fn kfmt(n: u64) -> String {
    if n >= 1_000_000 {
        format!("{:.1}M", n as f64 / 1e6)
    } else if n >= 1000 {
        format!("{:.1}K", n as f64 / 1e3)
    } else {
        n.to_string()
    }
}

fn duration(elapsed: Duration) -> String {
    let s = elapsed.as_secs();
    if s < 60 {
        format!("{s}s")
    } else if s < 3600 {
        format!("{}m {}s", s / 60, s % 60)
    } else {
        format!("{}h {}m", s / 3600, s / 60 % 60)
    }
}

fn file_word(line: &str) -> Option<(usize, &str)> {
    let start = line
        .rfind(char::is_whitespace)
        .map_or(0, |i| i + line[i..].chars().next().unwrap().len_utf8());
    line[start..].strip_prefix('@').map(|text| (start, text))
}

fn project_paths(cwd: &Path) -> Vec<String> {
    let mut paths: Vec<_> = walkdir::WalkDir::new(cwd)
        .max_depth(10)
        .into_iter()
        .filter_entry(|e| {
            e.depth() == 0
                || !matches!(
                    e.file_name().to_str(),
                    Some(".git" | "node_modules" | "target" | ".venv" | "__pycache__")
                )
        })
        .filter_map(Result::ok)
        .filter(|entry| entry.file_type().is_file())
        .filter_map(|entry| {
            entry
                .path()
                .strip_prefix(cwd)
                .ok()
                .map(|path| path.to_string_lossy().into_owned())
        })
        .take(8000)
        .collect();
    paths.sort();
    paths
}

fn copy(text: &str) -> Result<()> {
    use std::io::Write;
    use std::process::{Command, Stdio};
    let programs: &[(&str, &[&str])] = if cfg!(target_os = "macos") {
        &[("pbcopy", &[])]
    } else {
        &[
            ("wl-copy", &[]),
            ("xclip", &["-selection", "clipboard"]),
            ("xsel", &["--clipboard", "--input"]),
        ]
    };
    for (program, args) in programs {
        if let Ok(mut child) = Command::new(program)
            .args(*args)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
        {
            child
                .stdin
                .take()
                .context("Cannot write to the clipboard")?
                .write_all(text.as_bytes())?;
            if child.wait()?.success() {
                return Ok(());
            }
        }
    }
    anyhow::bail!("No clipboard utility is available.");
}
