//! The shared model picker. Choosing a profile never changes a saved conversation
//! until the user separately picks what to do with that conversation's history.

use super::{App, Choice, Item, Picker, dimensions};
use crate::config::{
    self, CatalogResult, Options, Settings, base, base_url, key_env, kind, model_ok, str_at,
};
use anyhow::{Context, Result, ensure};
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::time::{Duration, Instant};
use tokio_util::sync::CancellationToken;
use unicode_width::UnicodeWidthStr;

const CATALOG_TTL: Duration = Duration::from_secs(60);

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum Target {
    // Includes resumed sessions and explicit launch overrides. Never substitutes
    // today's profile configuration for a conversation's existing binding.
    Bound,
    Profile(String),
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Scope {
    New,
    Existing,
    ExistingText,
}

#[derive(Clone)]
pub(super) struct Selection {
    id: String,
    model: String,
    options: Options,
    config: Value,
    source: Binding,
}

impl Selection {
    fn cross_protocol(&self) -> bool {
        self.source.protocol != kind(&self.config)
    }
}

#[derive(Clone, PartialEq, Eq, Hash)]
pub(super) struct Binding {
    id: String,
    protocol: String,
    endpoint: String,
    credential: Option<String>,
    auth: Option<String>,
}

impl Binding {
    fn new(cfg: &Value) -> Self {
        Self {
            id: str_at(cfg, "connection_id").unwrap_or("current").into(),
            protocol: kind(cfg).into(),
            endpoint: base(cfg).into(),
            credential: key_env(cfg).map(str::to_owned),
            auth: str_at(cfg, "auth")
                .filter(|s| *s != "auto")
                .map(str::to_owned),
        }
    }
}

pub(super) struct CachedListing {
    ids: Vec<String>,
    finished: Instant,
}
pub(super) type CatalogCache = HashMap<Binding, CachedListing>;

pub(super) struct CatalogJob {
    cancel: CancellationToken,
    results: Receiver<CatalogResult>,
    pending: HashMap<String, Binding>,
    failures: usize,
}

impl Drop for CatalogJob {
    fn drop(&mut self) {
        self.cancel.cancel();
    }
}

fn catalog_status(pending: usize, failures: usize) -> String {
    let unavailable = if failures == 1 {
        "1 catalog unavailable".into()
    } else {
        format!("{failures} catalogs unavailable")
    };
    match (pending, failures) {
        (0, 0) => String::new(),
        (0, _) => unavailable,
        (_, 0) => format!("Loading catalogs… {pending} pending"),
        _ => format!("Loading catalogs… {pending} pending · {unavailable}"),
    }
}

fn same_model(left: &Item, right: &Item) -> bool {
    matches!((left, right),
        (Item::Model(a, id_a), Item::Model(b, id_b)) if a == b && id_a == id_b)
}

fn endpoint(cfg: &Value) -> String {
    base_url(base(cfg))
        .ok()
        .and_then(|u| {
            let host = u.host_str()?;
            Some(
                u.port()
                    .map_or_else(|| host.to_owned(), |p| format!("{host}:{p}")),
            )
        })
        .unwrap_or_else(|| "endpoint unavailable".into())
}

fn row(label: impl Into<String>, detail: impl Into<String>, value: Item) -> Choice<Item> {
    Choice {
        label: label.into(),
        detail: detail.into(),
        value,
    }
}

impl App {
    /// Passive catalog view, including the landing screen after /connect.
    /// Only an explicit menu action asks configured providers for live IDs.
    pub(super) fn flat_models(&mut self, added: Option<&str>) -> Result<()> {
        self.cancel_catalogs();
        self.settings = Arc::new(Settings::load(&self.home)?);
        self.update_catalog_picker(added, "", false);
        Ok(())
    }

    pub(super) fn open_models(&mut self) -> Result<()> {
        self.flat_models(None)?;
        let mut bindings = self
            .settings
            .profiles
            .keys()
            .filter_map(|id| {
                let config = self.target_config(&Target::Profile(id.clone())).ok()?;
                Some((id.clone(), Binding::new(&config)))
            })
            .collect::<HashMap<_, _>>();
        // No cache survives a change of endpoint, protocol or credential reference.
        self.catalog_cache
            .retain(|route, _| bindings.get(&route.id) == Some(route));
        let skip = self
            .catalog_cache
            .iter()
            .filter(|(_, listing)| listing.finished.elapsed() < CATALOG_TTL)
            .map(|(route, _)| route.id.clone())
            .collect::<HashSet<_>>();
        let pending = config::catalog_candidates(&self.settings, &self.home, &skip)
            .into_iter()
            .filter_map(|id| bindings.remove(&id).map(|binding| (id, binding)))
            .collect::<HashMap<_, _>>();
        if pending.is_empty() {
            return Ok(());
        }
        let cancel = CancellationToken::new();
        let token = cancel.clone();
        let home = self.home.clone();
        let settings = self.settings.clone();
        let (tx, results) = mpsc::channel();
        let worker = std::thread::Builder::new()
            .name("parallel model catalogs".into())
            .spawn(move || {
                // Use the very same configuration snapshot used for picker labels
                // and route keys. This thread never edits the settings or the chat.
                if let Ok(rt) = super::runtime() {
                    rt.block_on(config::discover_catalog(
                        &settings,
                        &home,
                        &token,
                        &skip,
                        |result| {
                            let _ = tx.send(result);
                        },
                    ));
                }
            });
        if worker.is_err() {
            self.update_catalog_picker(None, &catalog_status(0, pending.len()), true);
            return Ok(());
        }
        self.update_catalog_picker(None, &catalog_status(pending.len(), 0), true);
        self.catalog_job = Some(CatalogJob {
            cancel,
            results,
            pending,
            failures: 0,
        });
        Ok(())
    }

    pub(super) fn cancel_catalogs(&mut self) {
        self.catalog_job = None;
    }

    pub(super) fn poll_catalogs(&mut self) -> bool {
        let Some(mut job) = self.catalog_job.take() else {
            return false;
        };
        let mut changed = false;
        loop {
            match job.results.try_recv() {
                Ok(result) => {
                    let Some(route) = job.pending.remove(&result.id) else {
                        continue;
                    };
                    match result.models {
                        Ok(models) if !models.is_empty() => {
                            self.catalog_cache.insert(
                                route,
                                CachedListing {
                                    ids: models.into_iter().map(|model| model.id).collect(),
                                    finished: Instant::now(),
                                },
                            );
                        }
                        // Failure leaves prior useful rows on screen. Do not copy
                        // provider diagnostics, endpoints or keys into this pane.
                        _ => job.failures += 1,
                    }
                    changed = true;
                }
                Err(TryRecvError::Disconnected) => {
                    job.failures += job.pending.len();
                    job.pending.clear();
                    changed = true;
                    break;
                }
                Err(TryRecvError::Empty) => break,
            }
        }
        if changed {
            self.update_catalog_picker(
                None,
                &catalog_status(job.pending.len(), job.failures),
                true,
            );
        }
        if !job.pending.is_empty() {
            self.catalog_job = Some(job);
        }
        changed
    }

    fn update_catalog_picker(&mut self, added: Option<&str>, status: &str, update: bool) {
        let current = Binding::new(&self.config);
        let mut rows = Vec::new();
        let mut new_at = None;
        let mut current_at = None;
        let mut current_represented = false;
        for (id, p) in &self.settings.profiles {
            let target = Target::Profile(id.clone());
            let Ok(cfg) = self.target_config(&target) else {
                continue;
            };
            let binding = Binding::new(&cfg);
            let active = binding == current;
            current_represented |= active;
            let mut ids = if p.models.is_empty() {
                self.catalog_cache
                    .get(&binding)
                    .map(|entry| entry.ids.clone())
                    .unwrap_or_default()
            } else {
                // A saved model list is authoritative, not supplemented with live IDs.
                p.models.clone()
            };
            let configured = str_at(&p.cfg, "model");
            let actual = if active {
                str_at(&self.config, "model")
            } else {
                None
            };
            let saved = self.settings.saved_default_model(&cfg);
            for id in configured.into_iter().chain(saved).chain(actual) {
                if !ids.iter().any(|m| m == id) {
                    ids.insert(0, id.into());
                }
            }
            for model in ids {
                if added == Some(id.as_str()) && new_at.is_none() {
                    new_at = Some(rows.len());
                }
                if active && model == self.model() {
                    current_at = Some(rows.len());
                }
                rows.push(row(
                    model.clone(),
                    p.name.clone(),
                    Item::Model(target.clone(), model),
                ));
            }
        }
        if !current_represented && let Some(model) = str_at(&self.config, "model") {
            current_at = Some(rows.len());
            rows.push(row(
                model,
                "Current connection",
                Item::Model(Target::Bound, model.into()),
            ));
        }
        let subtitle = if rows.is_empty() && status.is_empty() {
            "No saved models · use /connect or set models in providers.toml"
        } else {
            status
        };
        let initial = new_at.or(current_at).unwrap_or_default();
        if update
            && let Some(picker) = &mut self.picker
            && picker.title == "Models"
        {
            picker.replace_rows(rows, initial, same_model);
            picker.subtitle = subtitle.into();
        } else {
            let mut picker = Picker::new("Models", subtitle, rows);
            picker.initial = initial;
            picker.show_columns("Model", "Provider");
            picker.action_hint = Some("Alt+D set default for new chats");
            self.picker = Some(picker);
        }
    }

    fn target_options(&self, target: &Target) -> Result<Options> {
        Ok(match target {
            Target::Bound => self.options.clone(),
            Target::Profile(id) => {
                let mut options = self.settings.profile_options(id)?;
                options.prompt.clone_from(&self.options.prompt);
                options.mode = self.options.mode;
                options
            }
        })
    }

    fn target_config(&self, target: &Target) -> Result<Value> {
        match target {
            Target::Bound => Ok(self.config.clone()),
            Target::Profile(_) => {
                self.settings
                    .effective(&self.home, &self.target_options(target)?, true)
            }
        }
    }

    fn target_name(&self, target: &Target) -> String {
        match target {
            Target::Profile(id) => self
                .settings
                .profiles
                .get(id)
                .map(|p| p.name.clone())
                .unwrap_or_else(|| id.clone()),
            Target::Bound => self.connection_name().into(),
        }
    }

    pub(super) fn set_default_model(&mut self, selected: Option<Item>) -> Result<()> {
        let Item::Model(target, model) = selected.context("Choose a model to set the default.")?
        else {
            anyhow::bail!("Choose a model to set the default.");
        };
        let Target::Profile(ref id) = target else {
            anyhow::bail!("Choose a configured provider to set the default for new chats.");
        };
        let binding = Binding::new(&self.target_config(&target)?);
        let settings = Settings::load(&self.home)?;
        let provider = settings
            .profiles
            .get(id)
            .context("This provider changed. Reopen /models.")?;
        let cfg = settings.effective(&self.home, &settings.profile_options(id)?, true)?;
        ensure!(
            Binding::new(&cfg) == binding,
            "This provider changed. Reopen /models."
        );

        // Pin a draft with no stored Session to the route and model it was
        // already using. An explicit Auto should survive a same-profile
        // default change until the person starts /new.
        let draft_options = self.selected.is_none().then(|| {
            let mut options = self.options.clone();
            options.connection = Some(self.connection().into());
            options.model = str_at(&self.config, "model").map(str::to_owned);
            options.ignore_saved_model = options.model.is_none();
            options
        });
        settings.make_default_model(&self.home, id, &model)?;
        if let Some(options) = draft_options {
            self.options = options;
        }
        if let Ok(updated) = Settings::load(&self.home) {
            self.settings = Arc::new(updated);
        }
        self.picker = None;
        self.cancel_catalogs();
        self.note(format!(
            "Default for new chats: {model} ({}). Current chat unchanged.",
            provider.name
        ));
        Ok(())
    }

    fn scope_subtitle(&self, selection: &Selection) -> String {
        let warning = if selection.cross_protocol() {
            "Next prompt sends text history.\nTools, images and reasoning stay local."
        } else {
            "Next prompt sends existing history.\nIt may include attachments and tool output."
        };
        format!(
            "Destination: {} · {} · {}\n{warning}",
            endpoint(&selection.config),
            self.target_name(&Target::Profile(selection.id.clone())),
            selection.model,
        )
    }

    pub(super) fn choose_model(&mut self, target: Target, model: String) -> Result<()> {
        ensure!(model_ok(&model), "Invalid model ID");
        let mut options = self.target_options(&target)?;
        options.model = Some(model.clone());
        let target_config = self.target_config(&target)?;
        let source = Binding::new(&self.config);
        let same_binding = Binding::new(&target_config) == source;
        if matches!(target, Target::Bound) || same_binding {
            if let Some(session) = &self.selected {
                session.set_terminal_model(&self.home, &model)?;
            }
            self.options.model = Some(model);
            self.refresh()?;
            self.note(format!(
                "Model: {} ({})",
                self.model(),
                self.connection_name()
            ));
            return Ok(());
        }
        let Target::Profile(id) = target else {
            unreachable!()
        };
        let config = self.settings.effective(&self.home, &options, true)?;
        let selection = Selection {
            id,
            model,
            options,
            config,
            source,
        };
        if self.selected.is_none() {
            return self.apply_model_scope(selection, Scope::New);
        }

        let subtitle = self.scope_subtitle(&selection);
        require_scope_viewport(&subtitle, dimensions())?;
        let mut p = Picker::new(
            "Change conversation profile?",
            subtitle,
            scope_rows(&selection),
        );
        p.filterable = false;
        p.wide_labels = true;
        self.picker = Some(p);
        Ok(())
    }

    pub(super) fn apply_model_scope(
        &mut self,
        mut selection: Selection,
        scope: Scope,
    ) -> Result<()> {
        ensure!(
            self.active.is_none() && self.shell.is_none() && self.waiting.is_empty(),
            "Finish the current turn and its queued messages before switching."
        );
        if scope != Scope::New {
            // A resized terminal can crop the disclosure after the picker opened.
            require_scope_viewport(&self.scope_subtitle(&selection), dimensions())?;
            let session = self
                .selected
                .as_ref()
                .context("There is no current conversation")?;
            let saved = session.config_for(self.home.edition)?;
            ensure!(
                Binding::new(&saved) == selection.source
                    && (scope == Scope::ExistingText) == selection.cross_protocol(),
                "The conversation's connection changed. Reopen /models."
            );
            session.switch_connection(
                &self.home,
                &self.config,
                &selection.config,
                scope == Scope::ExistingText,
            )?;
            selection.options.connection = None;
            self.options = selection.options;
            self.refresh()?;
        } else {
            self.selected = None;
            self.options = selection.options;
            self.config = selection.config;
            self.usage = Value::Null;
            self.entries.clear();
            self.scroll = 0;
        }
        let cleared = !self.shared.is_empty();
        self.shared.clear();
        let name = self
            .settings
            .profiles
            .get(&selection.id)
            .map(|p| p.name.as_str())
            .unwrap_or(&selection.id);
        let history = match scope {
            Scope::Existing => "existing history will go to this profile on the next prompt",
            Scope::ExistingText => {
                "existing text history will go to this profile on the next prompt"
            }
            Scope::New => "new chat; no prior history",
        };
        self.note(format!("{} · {name} · {history}", selection.model));
        if cleared {
            self.note("Pending local command output was not transferred.");
        }
        Ok(())
    }
}

fn require_scope_viewport(subtitle: &str, (cols, rows): (usize, usize)) -> Result<()> {
    // Picker prefixes each subtitle line with one cell. Two choices, the
    // title, three blank lines and the controls take seven additional rows.
    let min_cols = subtitle
        .lines()
        .map(|line| line.width() + 1)
        .max()
        .unwrap_or(1);
    let min_rows = subtitle.lines().count() + 7;
    ensure!(
        cols >= min_cols && rows >= min_rows,
        "Resize terminal to switch.\nNeed {min_cols} columns × {min_rows} rows; reopen /models."
    );
    Ok(())
}

fn scope_rows(selection: &Selection) -> Vec<Choice<Item>> {
    let (label, detail, transfer) = if selection.cross_protocol() {
        (
            "Switch and send text history",
            "Same chat; text only",
            Scope::ExistingText,
        )
    } else {
        (
            "Switch and send history",
            "Existing chat; sent on the next prompt",
            Scope::Existing,
        )
    };
    vec![
        row(
            "Start new chat",
            "No history is sent; old chat stays saved",
            Item::ModelScope(Scope::New, Box::new(selection.clone())),
        ),
        row(
            label,
            detail,
            Item::ModelScope(transfer, Box::new(selection.clone())),
        ),
    ]
}

#[cfg(test)]
mod tests {
    use super::super::clone_session;
    use super::*;
    use crate::Edition;
    use crate::config::Home;
    use crate::session::{Session, Surface};
    use serde_json::json;

    fn fixture(edition: Edition, resume: bool) -> (tempfile::TempDir, App) {
        let temp = tempfile::tempdir().unwrap();
        let home = Home::at(edition, &temp.path().join("app")).unwrap();
        let cwd = temp.path().join("project");
        std::fs::create_dir(&cwd).unwrap();
        std::fs::write(
            home.path.join("providers.toml"),
            r#"
default = "one"
[[provider]]
id = "one"
name = "One"
base_url = "http://127.0.0.1:39101/v1"
auth = "none"
model = "shared-id"
models = ["shared-id", "one-only"]

[[provider]]
id = "two"
name = "Two"
base_url = "http://127.0.0.1:39102/v1"
auth = "none"
models = ["shared-id", "two-only"]

[[provider]]
id = "empty"
name = "Empty"
base_url = "http://127.0.0.1:39103/v1"
auth = "none"

[[provider]]
id = "different"
name = "Different"
provider = "anthropic"
base_url = "http://127.0.0.1:39104"
auth = "none"
model = "other-protocol"
"#,
        )
        .unwrap();
        let options = Options::default();
        let settings = Settings::load(&home).unwrap();
        let session = resume.then(|| {
            let config = settings.effective(&home, &options, true).unwrap();
            let saved =
                Session::create(&home, Some(&cwd), config, "fixture", Surface::Terminal).unwrap();
            saved
                .journal(&json!(1), "user", json!({"text":"old conversation text"}))
                .unwrap();
            saved
        });
        (temp, App::new(home, cwd, session, options).unwrap())
    }

    #[test]
    fn passive_picker_shows_saved_rows_without_touching_unknown_catalogs() {
        for edition in [Edition::Darkmode, Edition::Lightweight] {
            let (_temp, mut app) = fixture(edition, false);
            {
                app.flat_models(None).unwrap();
                let picker = app.picker.as_ref().unwrap();
                assert_eq!(picker.title, "Models");
                assert!(
                    picker
                        .rows
                        .iter()
                        .any(|r| r.label == "one-only" && r.detail == "One")
                );
                assert!(
                    picker
                        .rows
                        .iter()
                        .any(|r| r.label == "two-only" && r.detail == "Two")
                );
                assert!(
                    picker
                        .rows
                        .iter()
                        .any(|r| r.label == "other-protocol" && r.detail == "Different")
                );
                assert!(!picker.rows.iter().any(|r| r.detail == "Empty"));
            }

            // Cold connections remain selectable explicitly, and hand-configured
            // model lists appear without a gateway request or a UI restart.
            let cold = Target::Profile("toml-empty".into());
            assert!(app.target_config(&cold).unwrap()["model"].is_null());
            let path = app.home.path.join("providers.toml");
            let previous = std::fs::read_to_string(&path).unwrap();
            std::fs::write(
                &path,
                previous.replace(
                    "base_url = \"http://127.0.0.1:39103/v1\"",
                    "base_url = \"http://127.0.0.1:39103/v1\"\nmodels = [\"cached-id\"]",
                ),
            )
            .unwrap();
            app.flat_models(None).unwrap();
            let picker = app.picker.as_ref().unwrap();
            assert!(
                picker
                    .rows
                    .iter()
                    .any(|r| r.label == "cached-id" && r.detail == "Empty")
            );
            assert!(app.catalog_job.is_none());
        }
    }

    #[test]
    fn darkmode_profile_switch_does_not_transfer_history_until_explicit_selection() {
        let (_temp, mut app) = fixture(Edition::Darkmode, true);
        let session = clone_session(app.selected.as_ref().unwrap());
        app.input.set("draft".into());
        app.shared = "old local context".into();
        app.command("/model", "two-only").unwrap();
        assert_eq!(
            base(&session.config().unwrap()),
            "http://127.0.0.1:39101/v1"
        );
        assert_eq!(app.connection(), "toml-one");

        app.choose_model(Target::Profile("toml-two".into()), "shared-id".into())
            .unwrap();
        assert_eq!(app.connection(), "toml-one");
        let choices = &app.picker.as_ref().unwrap().rows;
        assert!(matches!(choices[0].value, Item::ModelScope(Scope::New, _)));
        assert!(matches!(
            choices[1].value,
            Item::ModelScope(Scope::Existing, _)
        ));
        let choice = choices[0].value.clone();
        app.choose(choice).unwrap();
        assert!(app.selected.is_none());
        assert_eq!(app.connection(), "toml-two");
        assert_eq!(app.settings.active, "toml-one");
        assert_eq!(session.config().unwrap()["connection_id"], "toml-one");
        assert_eq!(app.input.text, "draft");
        assert!(app.shared.is_empty());
        assert!(
            !app.entries
                .iter()
                .any(|r| matches!(r, super::super::Entry::User(_)))
        );
    }

    #[test]
    fn darkmode_profile_default_and_protocol_conflict_leave_open_session_unchanged() {
        let (_temp, mut app) = fixture(Edition::Darkmode, true);
        app.choose_model(
            Target::Profile("toml-different".into()),
            "other-protocol".into(),
        )
        .unwrap();
        let picker = app.picker.as_ref().unwrap();
        assert_eq!(picker.rows.len(), 2);
        assert!(matches!(
            picker.rows[0].value,
            Item::ModelScope(Scope::New, _)
        ));
        assert!(matches!(
            picker.rows[1].value,
            Item::ModelScope(Scope::ExistingText, _)
        ));
        assert!(
            picker
                .subtitle
                .contains("Tools, images and reasoning stay local.")
        );
        assert_eq!(app.connection(), "toml-one");

        // Provider defaults are managed explicitly outside the picker.
        app.settings.make_default(&app.home, "toml-two").unwrap();
        assert_eq!(Settings::load(&app.home).unwrap().active, "toml-two");
        assert_eq!(app.connection(), "toml-one");
        assert_eq!(
            app.selected.as_ref().unwrap().config().unwrap()["connection_id"],
            "toml-one"
        );
        app.command("/new", "").unwrap();
        assert_eq!(app.connection(), "toml-two");
    }

    #[test]
    fn scope_disclosure_requires_enough_display_cells_and_rows_to_show_all_text() {
        let subtitle = format!(
            "Destination: {}\nNext prompt sends text history.\nTools, images and reasoning stay local.",
            "界".repeat(25),
        );
        assert!(require_scope_viewport(&subtitle, (64, 10)).is_ok());
        for size in [(63, 10), (64, 9), (32, 4)] {
            let err = require_scope_viewport(&subtitle, size).unwrap_err();
            assert!(err.to_string().contains("Resize terminal to switch."));
        }
    }

    #[test]
    fn cross_protocol_confirmation_stays_in_the_same_chat_without_changing_defaults() {
        for edition in [Edition::Darkmode, Edition::Lightweight] {
            let (_temp, mut app) = fixture(edition, true);
            let session = clone_session(app.selected.as_ref().unwrap());
            let journal_path = session.dir.join("log/journal.jsonl");
            let journal = std::fs::read(&journal_path).unwrap();
            app.choose_model(
                Target::Profile("toml-different".into()),
                "other-protocol".into(),
            )
            .unwrap();
            let picker = app.picker.as_ref().unwrap();
            assert!(picker.subtitle.contains("Next prompt sends text history."));
            assert_eq!(app.connection(), "toml-one");
            assert_eq!(app.selected.as_ref().unwrap().id, session.id);
            let keep_chat = picker.rows[1].value.clone();
            app.choose(keep_chat).unwrap();
            assert_eq!(app.selected.as_ref().unwrap().id, session.id);
            assert_eq!(app.connection(), "toml-different");
            assert_eq!(session.config().unwrap()["provider"], "anthropic");
            assert_eq!(Settings::load(&app.home).unwrap().active, "toml-one");
            assert_eq!(std::fs::read(journal_path).unwrap(), journal);
        }
    }

    #[test]
    fn partial_catalog_result_merges_before_failure_without_switching_chat() {
        let (_temp, mut app) = fixture(Edition::Darkmode, true);
        app.flat_models(None).unwrap();
        let pending = ["toml-empty", "toml-different"]
            .into_iter()
            .map(|id| {
                let config = app.target_config(&Target::Profile(id.into())).unwrap();
                (id.into(), Binding::new(&config))
            })
            .collect();
        let (tx, results) = mpsc::channel();
        let cancel = CancellationToken::new();
        app.catalog_job = Some(CatalogJob {
            cancel: cancel.clone(),
            results,
            pending,
            failures: 0,
        });
        tx.send(CatalogResult {
            id: "toml-empty".into(),
            models: Ok(vec![config::DiscoveredModel {
                id: "just-loaded".into(),
                context_window: None,
            }]),
        })
        .unwrap();
        assert!(app.poll_catalogs());
        let picker = app.picker.as_ref().unwrap();
        assert!(picker.subtitle.contains("1 pending"));
        assert!(
            picker
                .rows
                .iter()
                .any(|r| r.label == "just-loaded" && r.detail == "Empty")
        );
        assert!(
            picker
                .rows
                .iter()
                .any(|r| r.label == "other-protocol" && r.detail == "Different")
        );
        assert_eq!(app.connection(), "toml-one");

        tx.send(CatalogResult {
            id: "toml-different".into(),
            models: Err(anyhow::anyhow!("fake-provider-secret-fixture")),
        })
        .unwrap();
        assert!(app.poll_catalogs());
        assert_eq!(
            app.picker.as_ref().unwrap().subtitle,
            "1 catalog unavailable"
        );
        assert!(cancel.is_cancelled());
        assert_eq!(app.settings.active, "toml-one");
        app.flat_models(None).unwrap();
        assert!(
            app.picker
                .as_ref()
                .unwrap()
                .rows
                .iter()
                .any(|r| r.label == "just-loaded")
        );
    }

    #[test]
    fn default_model_keeps_the_current_session_and_uses_the_selected_provider_after_new() {
        let (_temp, mut app) = fixture(Edition::Darkmode, true);
        let session = clone_session(app.selected.as_ref().unwrap());
        let path = session.dir.join("config.json");
        let before = std::fs::read(&path).unwrap();
        app.flat_models(None).unwrap();
        app.set_default_model(Some(Item::Model(
            Target::Profile("toml-two".into()),
            "shared-id".into(),
        )))
        .unwrap();
        assert_eq!(app.connection(), "toml-one");
        assert_eq!(app.model(), "shared-id");
        assert_eq!(std::fs::read(path).unwrap(), before);
        assert!(app.picker.is_none());
        app.command("/new", "").unwrap();
        assert_eq!(app.connection(), "toml-two");
        assert_eq!(app.model(), "shared-id");
    }

    #[test]
    fn same_profile_default_does_not_change_an_unsent_auto_model_draft() {
        let (_temp, mut app) = fixture(Edition::Lightweight, false);
        app.options = app.settings.profile_options("toml-empty").unwrap();
        app.refresh().unwrap();
        app.input.set("draft text".into());
        assert_eq!(app.model(), "Auto model");
        app.set_default_model(Some(Item::Model(
            Target::Profile("toml-empty".into()),
            "discovered-id".into(),
        )))
        .unwrap();
        assert_eq!(app.input.text, "draft text");
        assert_eq!(app.model(), "Auto model");
        let latest = Settings::load(&app.home).unwrap();
        let still_pinned = latest.effective(&app.home, &app.options, true).unwrap();
        assert_eq!(still_pinned["connection_id"], "toml-empty");
        assert!(still_pinned["model"].is_null());
        app.command("/new", "").unwrap();
        assert_eq!(app.connection(), "toml-empty");
        assert_eq!(app.model(), "discovered-id");
    }

    #[test]
    fn flat_model_rows_keep_duplicate_ids_and_only_provider_display_names() {
        let (_temp, mut app) = fixture(Edition::Darkmode, true);
        assert!(app.flat_models(Some("toml-two")).is_ok());
        let picker = app.picker.as_ref().unwrap();
        assert_eq!(picker.title, "Models");
        let matches: Vec<_> = picker
            .rows
            .iter()
            .filter(|r| r.label == "shared-id")
            .collect();
        assert_eq!(matches.len(), 2);
        assert_eq!(matches[0].detail, "One");
        assert_eq!(matches[1].detail, "Two");
        assert_eq!(picker.rows[picker.initial].detail, "Two");
        assert!(
            matches!(matches[1].value, Item::Model(Target::Profile(ref id), _) if id == "toml-two")
        );
        assert_eq!(app.connection(), "toml-one");
    }
}
