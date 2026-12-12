//! Interactive provider setup is intentionally separate from the conversation
//! input, history, clipboard handling and terminal scrollback.

use anyhow::Result;
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use std::sync::mpsc::{self, Receiver, TryRecvError};
use tokio_util::sync::CancellationToken;
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;
use zeroize::{Zeroize, Zeroizing};

use super::runtime;
use super::view::{Line, Palette, wrap};
use crate::config::{ConnectDraft, DiscoveredModel, Home};

const MAX_KEY: usize = 20_000;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Field {
    Name,
    Id,
    Url,
    Key,
}

impl Field {
    fn label(self) -> &'static str {
        match self {
            Self::Name => "Provider name",
            Self::Id => "Provider ID",
            Self::Url => "Base URL",
            Self::Key => "API key (hidden)",
        }
    }

    fn index(self) -> usize {
        match self {
            Self::Name => 1,
            Self::Id => 2,
            Self::Url => 3,
            Self::Key => 4,
        }
    }

    fn cap(self) -> usize {
        match self {
            Self::Name => 320,
            Self::Id => 72,
            Self::Url => 4096,
            Self::Key => MAX_KEY,
        }
    }

    fn text(self, draft: &ConnectDraft) -> &str {
        match self {
            Self::Name => &draft.name,
            Self::Id => &draft.id,
            Self::Url => &draft.base_url,
            Self::Key => draft.key.as_deref().unwrap_or_default(),
        }
    }

    fn edit(self, draft: &mut ConnectDraft) -> &mut String {
        match self {
            Self::Name => &mut draft.name,
            Self::Id => &mut draft.id,
            Self::Url => &mut draft.base_url,
            // No reallocation needlessly leaves behind a copy of a partial key.
            Self::Key => draft
                .key
                .get_or_insert_with(|| String::with_capacity(MAX_KEY)),
        }
    }
}

fn display_input(field: Field, draft: &ConnectDraft, columns: usize) -> String {
    let source = field.text(draft);
    if field == Field::Key {
        return "•".repeat(source.len().min(columns).min(24));
    }
    let mut budget = columns;
    let mut start = source.len();
    for (i, cluster) in source.grapheme_indices(true).rev() {
        let w = cluster.width();
        if w > budget {
            break;
        }
        budget -= w;
        start = i;
    }
    source[start..].to_owned()
}

fn visible(ch: char) -> bool {
    !ch.is_control()
        && !matches!(ch,
            '\u{061c}' | '\u{200e}' | '\u{200f}' | '\u{2028}'..='\u{202e}' | '\u{2066}'..='\u{2069}'
        )
}

fn clear_key(draft: &mut ConnectDraft) {
    if let Some(mut key) = draft.key.take() {
        key.zeroize();
    }
}

fn erase_char(field: Field, draft: &mut ConnectDraft) {
    if field == Field::Key {
        if let Some(key) = &mut draft.key
            && let Some(n) = key.len().checked_sub(1)
        {
            // Key input only accepts printable ASCII; overwriting one byte with
            // ASCII NUL leaves UTF-8 valid, then truncate before it is reused.
            unsafe { key.as_bytes_mut()[n].zeroize() };
            key.truncate(n);
        }
    } else {
        field.edit(draft).pop();
    }
}

type DiscoveryResult = (ConnectDraft, Result<Vec<DiscoveredModel>>);

struct Pending {
    cancel: CancellationToken,
    result: Receiver<DiscoveryResult>,
    first_frame: bool,
}

pub(super) enum Progress {
    Waiting,
    Changed,
    Saved(String),
}

pub(super) struct Wizard {
    field: Field,
    draft: Option<ConnectDraft>,
    pending: Option<Pending>,
    error: Option<String>,
    input_rejected: bool,
}

impl Drop for Wizard {
    fn drop(&mut self) {
        if let Some(pending) = &self.pending {
            pending.cancel.cancel();
        }
    }
}

impl Wizard {
    pub(super) fn new() -> Self {
        Self {
            field: Field::Name,
            draft: Some(ConnectDraft {
                name: String::new(),
                id: String::new(),
                base_url: String::new(),
                key: None,
            }),
            pending: None,
            error: None,
            input_rejected: false,
        }
    }

    pub(super) fn paste(&mut self, data: String) {
        // Never feed this event into the normal composer, even while loading.
        // Wipe even rejected paste buffers rather than holding a second key.
        let data = Zeroizing::new(data);
        self.append(&data);
    }

    fn append(&mut self, text: &str) {
        let Some(draft) = &mut self.draft else {
            return;
        };
        let field = self.field;
        let allowed = if field == Field::Key {
            text.bytes().all(|b| (33..=126).contains(&b))
        } else {
            text.chars().all(visible)
        };
        if !allowed || field.text(draft).len().saturating_add(text.len()) > field.cap() {
            self.input_rejected = true;
            self.error =
                Some("Input rejected: use a short, single line without control characters.".into());
            return;
        }
        field.edit(draft).push_str(text);
        self.error = None;
        self.input_rejected = false;
    }

    /// Returns true if the wizard should close without saving.
    pub(super) fn key(&mut self, key: KeyEvent, home: &Home) -> bool {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        if key.code == KeyCode::Esc || ctrl && matches!(key.code, KeyCode::Char('c' | 'd')) {
            return true;
        }
        let Some(draft) = &mut self.draft else {
            return false;
        };
        match key.code {
            KeyCode::Enter if key.modifiers.is_empty() => self.next(home),
            KeyCode::BackTab => {
                self.field = match self.field {
                    Field::Name | Field::Id => Field::Name,
                    Field::Url => Field::Id,
                    Field::Key => {
                        // Do not carry a key back to a potentially different URL.
                        clear_key(draft);
                        Field::Url
                    }
                };
                self.error = None;
                self.input_rejected = false;
            }
            KeyCode::Backspace => {
                erase_char(self.field, draft);
                self.error = None;
                self.input_rejected = false;
            }
            KeyCode::Char('u') if ctrl => {
                if self.field == Field::Key {
                    clear_key(draft);
                } else {
                    self.field.edit(draft).clear();
                }
                self.error = None;
                self.input_rejected = false;
            }
            KeyCode::Char(ch) if (key.modifiers - KeyModifiers::SHIFT).is_empty() => {
                let mut buf = Zeroizing::new([0; 4]);
                self.append(ch.encode_utf8(&mut buf[..]));
            }
            _ => (),
        }
        false
    }

    fn next(&mut self, home: &Home) {
        if self.input_rejected {
            return;
        }
        let Some(draft) = &mut self.draft else {
            return;
        };
        let field = self.field;
        if field != Field::Key {
            let text = field.edit(draft);
            *text = text.trim().into();
        }
        let checked = match field {
            Field::Name => draft.validate_name(),
            Field::Id => draft.validate_id(home),
            Field::Url => draft.validate_base(),
            Field::Key => draft.validate(home),
        };
        if let Err(err) = checked {
            self.error = Some(if field == Field::Key {
                "Check the provider details and API key, then try again.".into()
            } else {
                err.to_string()
            });
            return;
        }
        self.error = None;
        match field {
            Field::Name => self.field = Field::Id,
            Field::Id => self.field = Field::Url,
            Field::Url => self.field = Field::Key,
            Field::Key => self.discover(home),
        }
    }

    fn discover(&mut self, home: &Home) {
        let (start_tx, start_rx) = mpsc::sync_channel::<ConnectDraft>(1);
        let (result_tx, result) = mpsc::channel();
        let home = home.clone();
        let cancel = CancellationToken::new();
        let token = cancel.clone();
        let worker = std::thread::Builder::new()
            .name("connection model discovery".into())
            .spawn(move || {
                // The input thread owns commit. This worker cannot write a profile,
                // so ignoring a late reply on Esc can never save a cancelled draft.
                if let Ok(draft) = start_rx.recv() {
                    let models =
                        runtime().and_then(|rt| rt.block_on(draft.discover(&home, &token)));
                    let _ = result_tx.send((draft, models));
                }
            });
        if worker.is_err() {
            self.error = Some("Could not start discovery. Press Enter to retry.".into());
            return;
        }
        if let Err(mpsc::SendError(draft)) = start_tx.send(self.draft.take().unwrap()) {
            self.draft = Some(draft);
            self.error = Some("Could not start discovery. Press Enter to retry.".into());
            return;
        }
        self.pending = Some(Pending {
            cancel,
            result,
            first_frame: true,
        });
    }

    pub(super) fn poll(&mut self, home: &Home) -> Progress {
        let Some(pending) = &mut self.pending else {
            return Progress::Waiting;
        };
        if std::mem::take(&mut pending.first_frame) {
            // Render at least one loading frame before any quick reply saves.
            return Progress::Changed;
        }
        let (mut draft, models) = match pending.result.try_recv() {
            Ok(loaded) => loaded,
            Err(TryRecvError::Empty) => return Progress::Waiting,
            Err(TryRecvError::Disconnected) => {
                self.pending = None;
                self.draft = Self::new().draft.take();
                self.field = Field::Name;
                self.error = Some("Discovery stopped. Start again.".into());
                return Progress::Changed;
            }
        };
        self.pending = None;
        if let Ok(models) = models
            && !models.is_empty()
        {
            match draft.save(home, &models) {
                Ok(id) => {
                    clear_key(&mut draft);
                    return Progress::Saved(id);
                }
                Err(_) => {
                    self.error =
                        Some("Could not save this profile. Check settings or try again.".into());
                }
            }
        } else {
            self.error = Some("Could not discover models. Check URL/key or retry.".into());
        }
        self.draft = Some(draft);
        Progress::Changed
    }

    pub(super) fn render(
        &self,
        width: usize,
        height: usize,
        p: &Palette,
    ) -> (Vec<Line>, Option<(usize, usize)>) {
        let mut rows = vec![Line::styled(" Connect provider", p.accent, 1)];
        let Some(draft) = &self.draft else {
            rows.push(Line::styled(" Discovering models…", p.accent, 0));
            rows.push(Line::styled(" Esc cancels; nothing saved yet", p.dim, 0));
            return (rows, None);
        };
        let field = self.field;
        rows.push(Line::plain(&format!(
            " {}/4 · {}",
            field.index(),
            field.label()
        )));
        let shown = display_input(field, draft, width.saturating_sub(4));
        let cursor = (rows.len(), (shown.width() + 3).min(width - 1));
        let mut input = Line::styled(" › ", p.accent, 1);
        input.push(&shown, None, 0);
        rows.push(input);
        if let Some(error) = &self.error {
            for part in wrap(error, width.saturating_sub(2))
                .iter()
                .take(height.saturating_sub(4).max(1))
            {
                rows.push(Line::styled(&format!(" {part}"), p.error, 0));
            }
        } else if field == Field::Key && height >= 6 {
            for part in wrap(
                "Leave blank for no authentication.",
                width.saturating_sub(2),
            )
            .iter()
            .take(height.saturating_sub(4))
            {
                rows.push(Line::styled(&format!(" {part}"), p.dim, 0));
            }
        }
        let hint = if height >= 6 {
            if field == Field::Key {
                " Enter discovers · Shift+Tab back · Esc cancel"
            } else {
                " Enter next · Shift+Tab back · Esc cancel"
            }
        } else {
            " Enter · Esc cancel"
        };
        rows.push(Line::styled(hint, p.dim, 0));
        (rows, Some(cursor))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wizard_never_renders_a_key_and_rejects_multiline_or_control_paste() {
        let mut wizard = Wizard::new();
        wizard.field = Field::Key;
        wizard.paste("fake-key\x1b[2J".into());
        wizard.paste("fake-key\nsecond line".into());
        assert!(wizard.error.is_some());
        assert!(wizard.draft.as_ref().unwrap().key.is_none());
        wizard.paste("fake-key".into());
        let draft = wizard.draft.as_mut().unwrap();
        assert_eq!(display_input(Field::Key, draft, 50), "••••••••");
        erase_char(Field::Key, draft);
        assert_eq!(display_input(Field::Key, draft, 6), "••••••");
        assert_eq!(draft.key.as_deref(), Some("fake-ke"));
        clear_key(draft);
        assert!(draft.key.is_none());
        assert_eq!(display_input(Field::Key, draft, 50), "");
    }
}
