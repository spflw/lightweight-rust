#[cfg(windows)]
use crate::windows::OpenMode;
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
#[cfg(unix)]
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

use super::view::clean;

#[derive(Default)]
pub(super) struct Input {
    pub text: String,
    pub cursor: usize,
    history: Vec<String>,
    at: Option<usize>,
    original: String,
    path: PathBuf,
    folder: String,
}

impl Input {
    pub(super) fn new(path: PathBuf, cwd: &Path) -> Self {
        let folder = cwd.to_string_lossy().into_owned();
        let mut here = Vec::new();
        let mut there = Vec::new();
        let text = fs::read_to_string(&path).unwrap_or_default();
        let mut project = false;
        let mut entry = Vec::new();
        let mut flush = |project, entry: &mut Vec<&str>| {
            if !entry.is_empty() {
                let dest: &mut Vec<String> = if project { &mut here } else { &mut there };
                dest.push(clean(&entry.join("\n")));
                entry.clear();
            }
        };
        for line in text.lines() {
            if let Some(line) = line.strip_prefix('+') {
                entry.push(line);
            } else {
                flush(project, &mut entry);
                if line.starts_with("# ") {
                    project = line.split_once(" · ").is_some_and(|(_, s)| s == folder);
                }
            }
        }
        flush(project, &mut entry);
        let mut history = there;
        history.extend(here);
        Self {
            history,
            path,
            folder,
            ..Self::default()
        }
    }

    pub(super) fn remember(&mut self, text: &str) -> io::Result<()> {
        if self.history.last().is_some_and(|s| s == text) {
            return Ok(());
        }
        self.history.push(text.into());
        let mut record = format!(
            "\n# {} · {}\n",
            crate::timestamp(c"%Y-%m-%d %H:%M:%S"),
            self.folder.replace(['\n', '\r'], " ")
        );
        for line in text.split('\n') {
            record.push('+');
            record.push_str(line);
            record.push('\n');
        }
        OpenOptions::new()
            .append(true)
            .create(true)
            .mode(0o600)
            .open(&self.path)?
            .write_all(record.as_bytes())
    }

    pub(super) fn set(&mut self, text: String) {
        self.cursor = text.len();
        self.text = text;
    }

    pub(super) fn take(&mut self) -> String {
        self.at = None;
        self.cursor = 0;
        std::mem::take(&mut self.text)
    }

    pub(super) fn paste(&mut self, text: &str) {
        let text = clean(&text.replace("\r\n", "\n").replace('\r', "\n"));
        self.text.insert_str(self.cursor, &text);
        self.cursor += text.len();
        self.repair_cursor();
    }

    pub(super) fn key(&mut self, key: KeyEvent) {
        use KeyCode::*;
        let control = key.modifiers.contains(KeyModifiers::CONTROL);
        match (key.code, control) {
            (Left, false) | (Char('b'), true) => self.cursor = self.previous(),
            (Right, false) | (Char('f'), true) => self.cursor = self.next(),
            (Home, _) | (Char('a'), true) => self.cursor = self.line_start(),
            (End, _) | (Char('e'), true) => self.cursor = self.line_end(),
            (Backspace, _) | (Char('h'), true) => {
                let prev = self.previous();
                self.text.replace_range(prev..self.cursor, "");
                self.cursor = prev;
            }
            (Delete, _) | (Char('d'), true) => {
                self.text.replace_range(self.cursor..self.next(), "");
            }
            (Char('u'), true) => {
                let start = self.line_start();
                self.text.replace_range(start..self.cursor, "");
                self.cursor = start;
            }
            (Char('k'), true) => {
                self.text.replace_range(self.cursor..self.line_end(), "");
            }
            (Char('w'), true) => {
                let before = self.text[..self.cursor].trim_end();
                let start = before.rfind(char::is_whitespace).map_or(0, |i| {
                    i + before[i..].chars().next().map_or(0, char::len_utf8)
                });
                self.text.replace_range(start..self.cursor, "");
                self.cursor = start;
            }
            (Char('c'), true) => {
                self.take();
            }
            (Char('r'), true) => {
                let needle = &self.text[..self.cursor];
                if let Some(text) = self
                    .history
                    .iter()
                    .rev()
                    .find(|s| s.contains(needle))
                    .cloned()
                {
                    self.set(text);
                }
            }
            (Up, _) | (Char('p'), true) => self.move_vertical(true),
            (Down, _) | (Char('n'), true) => self.move_vertical(false),
            (Enter, _) => self.paste("\n"),
            (Char(ch), false) => self.paste(&ch.to_string()),
            _ => (),
        }
        self.repair_cursor();
    }

    fn previous(&self) -> usize {
        self.text
            .grapheme_indices(true)
            .take_while(|(i, _)| *i < self.cursor)
            .last()
            .map_or(0, |(i, _)| i)
    }
    fn next(&self) -> usize {
        self.text
            .grapheme_indices(true)
            .find(|(i, _)| *i > self.cursor)
            .map_or(self.text.len(), |(i, _)| i)
    }
    fn repair_cursor(&mut self) {
        if self.cursor < self.text.len()
            && !self
                .text
                .grapheme_indices(true)
                .any(|(i, _)| i == self.cursor)
        {
            self.cursor = self.next();
        }
    }
    fn line_start(&self) -> usize {
        self.text[..self.cursor].rfind('\n').map_or(0, |i| i + 1)
    }
    fn line_end(&self) -> usize {
        self.text[self.cursor..]
            .find('\n')
            .map_or(self.text.len(), |i| self.cursor + i)
    }
    fn move_vertical(&mut self, up: bool) {
        let (start, end) = (self.line_start(), self.line_end());
        let column = self.text[start..self.cursor].width();
        let adjacent = if up && start > 0 {
            let end = start - 1;
            Some((self.text[..end].rfind('\n').map_or(0, |i| i + 1), end))
        } else if !up && end < self.text.len() {
            let start = end + 1;
            Some((
                start,
                self.text[start..]
                    .find('\n')
                    .map_or(self.text.len(), |i| start + i),
            ))
        } else {
            None
        };
        if self.at.is_none()
            && let Some((start, end)) = adjacent
        {
            self.cursor = start + super::view::fit(&self.text[start..end], column).len();
            return;
        }
        if up {
            let at = self.at.unwrap_or(self.history.len());
            if let Some(at) = at.checked_sub(1) {
                if self.at.is_none() {
                    self.original = self.text.clone();
                }
                self.at = Some(at);
                self.set(self.history[at].clone());
            }
        } else if let Some(at) = self.at {
            if let Some(text) = self.history.get(at + 1) {
                self.at = Some(at + 1);
                self.set(text.clone());
            } else {
                self.at = None;
                let draft = std::mem::take(&mut self.original);
                self.set(draft);
            }
        }
    }

    pub(super) fn lines(&self, width: usize) -> (Vec<String>, (usize, usize)) {
        let max = width.saturating_sub(2).max(2);
        let mut lines = vec![String::new()];
        let mut col = 0;
        let mut cursor = (0, 0);
        for (i, g) in self.text.grapheme_indices(true) {
            let visible = if g == "\t" { "    " } else { g };
            if g != "\n" && col + visible.width() > max {
                lines.push(String::new());
                col = 0;
            }
            if i == self.cursor {
                cursor = (lines.len() - 1, col);
            }
            if g == "\n" {
                lines.push(String::new());
                col = 0;
            } else {
                lines.last_mut().unwrap().push_str(visible);
                col += visible.width();
            }
        }
        if self.cursor == self.text.len() {
            if col >= max {
                lines.push(String::new());
                col = 0;
            }
            cursor = (lines.len() - 1, col);
        }
        (lines, cursor)
    }
}
