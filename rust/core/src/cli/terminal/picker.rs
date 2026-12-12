use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use unicode_width::UnicodeWidthStr;

use super::view::{Line, Palette, clean};

pub(super) struct Choice<T> {
    pub label: String,
    pub detail: String,
    pub value: T,
}

pub(super) enum Pick<T> {
    Waiting,
    Cancel,
    Selected(T),
}

pub(super) struct Picker<T> {
    pub title: &'static str,
    pub subtitle: String,
    pub rows: Vec<Choice<T>>,
    pub initial: usize,
    pub filterable: bool,
    pub wide_labels: bool,
    pub action_hint: Option<&'static str>,
    pub notice: Option<String>,
    columns: Option<(&'static str, &'static str)>,
    filter: String,
    at: Option<usize>,
    viewport: Option<usize>,
}

impl<T> Picker<T> {
    pub(super) fn new(
        title: &'static str,
        subtitle: impl Into<String>,
        rows: Vec<Choice<T>>,
    ) -> Self {
        Self {
            title,
            subtitle: subtitle.into(),
            rows,
            initial: 0,
            filterable: true,
            wide_labels: false,
            action_hint: None,
            notice: None,
            columns: None,
            filter: String::new(),
            at: None,
            viewport: None,
        }
    }

    pub(super) fn show_columns(&mut self, left: &'static str, right: &'static str) {
        self.columns = Some((left, right));
    }

    /// Refresh a live list while keeping the selected item and first visible
    /// row by identity instead of relying on their old numeric indexes.
    pub(super) fn replace_rows(
        &mut self,
        rows: Vec<Choice<T>>,
        initial: usize,
        same: impl Fn(&T, &T) -> bool,
    ) {
        let shown = self.visible();
        let selected = shown.get(self.position(&shown)).copied().or(self.at);
        let top = self.viewport.and_then(|at| shown.get(at).copied());
        let next = |old: Option<usize>| {
            let item = &self.rows.get(old?)?.value;
            rows.iter().position(|row| same(&row.value, item))
        };
        let next_selected = next(selected);
        let next_top = next(top);
        self.rows = rows;
        self.initial = initial;
        self.at = next_selected;
        self.viewport = next_top.and_then(|top| self.visible().iter().position(|&i| i == top));
    }

    fn visible(&self) -> Vec<usize> {
        let q = self.filter.to_lowercase();
        self.rows
            .iter()
            .enumerate()
            .filter(|(_, row)| {
                row.label.to_lowercase().contains(&q) || row.detail.to_lowercase().contains(&q)
            })
            .map(|(i, _)| i)
            .collect()
    }

    fn position(&self, shown: &[usize]) -> usize {
        shown
            .iter()
            .position(|i| *i == self.at.unwrap_or(self.initial))
            .unwrap_or(0)
    }

    pub(super) fn selected(&self) -> Option<&T> {
        let shown = self.visible();
        shown
            .get(self.position(&shown))
            .map(|&i| &self.rows[i].value)
    }

    pub(super) fn key(&mut self, key: KeyEvent) -> Pick<T>
    where
        T: Clone,
    {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        self.notice = None;
        let step = match (key.code, ctrl) {
            (KeyCode::Esc, _) | (KeyCode::Char('c' | 'd'), true) => return Pick::Cancel,
            (KeyCode::Enter, _) => {
                return match self.selected() {
                    Some(item) => Pick::Selected(item.clone()),
                    None if self.columns.is_some() => Pick::Waiting,
                    None => Pick::Cancel,
                };
            }
            (KeyCode::Up, _) | (KeyCode::Char('p'), true) => -1,
            (KeyCode::Down, _) | (KeyCode::Char('n'), true) => 1,
            (KeyCode::PageUp, _) => -10,
            (KeyCode::PageDown, _) => 10,
            (KeyCode::Backspace, _) if self.filterable => {
                self.filter.pop();
                self.viewport = None;
                return Pick::Waiting;
            }
            (KeyCode::Char(ch), false) if self.filterable && !ch.is_control() => {
                self.filter.push(ch);
                self.viewport = None;
                return Pick::Waiting;
            }
            _ => return Pick::Waiting,
        };
        let shown = self.visible();
        let index = self
            .position(&shown)
            .saturating_add_signed(step)
            .min(shown.len().saturating_sub(1));
        self.at = shown.get(index).copied();
        Pick::Waiting
    }

    pub(super) fn render(&mut self, width: usize, height: usize, p: &Palette) -> Vec<Line> {
        let mut title = Line::default();
        title.push(&format!(" {}", self.title), None, 1);
        let mut out = vec![Line::default(), title];
        for line in self.subtitle.lines() {
            out.push(Line::styled(&format!(" {line}"), p.dim, 0));
        }
        if let Some(notice) = &self.notice {
            out.push(Line::styled(&format!(" {notice}"), p.error, 0));
        }
        let longest_name = self
            .rows
            .iter()
            .map(|row| row.label.width())
            .max()
            .unwrap_or(0);
        let name_width = if let Some((left, right)) = self.columns {
            // Reserve room on either side, even with very wide Unicode
            // model IDs on a narrow terminal. Padding is in display cells.
            let cells = width.saturating_sub(5);
            let left_cap = (cells * 2 / 3).min(cells.saturating_sub(2)).max(1);
            let columns = longest_name.max(left.width()).min(left_cap);
            let mut headings = Line::styled("   ", p.dim, 0);
            let heading = super::view::fit(left, columns);
            headings.push(heading, Some(p.dim), 1);
            headings.push(
                &" ".repeat(columns.saturating_sub(heading.width()) + 2),
                None,
                0,
            );
            headings.push(
                super::view::fit(right, cells.saturating_sub(columns)),
                Some(p.dim),
                1,
            );
            out.push(headings);
            columns
        } else {
            out.push(Line::default());
            longest_name.min(if self.wide_labels {
                width.saturating_sub(3)
            } else {
                width / 2
            })
        };
        let shown = self.visible();
        let at = self.position(&shown);
        let count = height
            .saturating_sub(out.len() + 2 + usize::from(self.action_hint.is_some()))
            .clamp(1, 12);
        let last = shown.len().saturating_sub(count);
        let first = self.viewport.map_or_else(
            || at.saturating_sub(count / 2).min(last),
            |top| top.clamp((at + 1).saturating_sub(count), at.min(last)),
        );
        self.viewport = (!shown.is_empty()).then_some(first);
        for (pos, &i) in shown.iter().enumerate().skip(first).take(count) {
            let chosen = pos == at;
            let mut row = Line::styled(if chosen { " ❯ " } else { "   " }, p.accent, 1);
            if chosen {
                row.bg = Some(p.band);
            }
            let choice = &self.rows[i];
            let detail = choice.detail.as_str();
            let name = clean(&choice.label).replace(['\n', '\t'], " ");
            let name_limit = if self.columns.is_some() {
                name_width
            } else {
                name_width.max(5)
            };
            let name = super::view::fit(&name, name_limit);
            row.push(name, chosen.then_some(p.accent), u8::from(chosen));
            row.push(
                &" ".repeat(name_width.saturating_sub(name.width()) + 2),
                None,
                0,
            );
            if self.columns.is_some() {
                let detail = clean(detail).replace(['\n', '\t'], " ");
                row.push(
                    super::view::fit(&detail, width.saturating_sub(name_width + 5)),
                    Some(p.dim),
                    0,
                );
            } else {
                row.push(detail, Some(p.dim), 0);
            }
            out.push(row);
        }
        if shown.is_empty() {
            out.push(Line::styled("   No matches", p.dim, 0));
        }
        out.push(Line::default());
        if let Some(action) = self.action_hint {
            out.push(Line::styled(&format!(" {action}"), p.accent, 0));
        }
        let hint = if !self.filterable {
            String::new()
        } else if self.filter.is_empty() {
            " · type to filter".into()
        } else {
            format!(" · filter: {}", self.filter)
        };
        out.push(Line::styled(
            &format!(" ↑↓ move · enter select · esc cancel{hint}"),
            p.dim,
            0,
        ));
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn model(provider: &'static str, number: usize) -> Choice<(&'static str, usize)> {
        Choice {
            label: format!("same-model-{number}"),
            detail: provider.into(),
            value: (provider, number),
        }
    }

    #[test]
    fn catalog_arrivals_preserve_filter_selection_and_scroll_by_row_key() {
        let rows = (0..24).map(|id| model("saved", id)).collect();
        let mut picker = Picker::new("Models", "", rows);
        picker.show_columns("Model", "Provider");
        picker.filter = "same-model".into();
        picker.at = Some(21);
        let palette = Palette::new("dark");
        let _ = picker.render(55, 12, &palette);
        let old_top = picker.viewport.unwrap();

        let next = std::iter::once(model("new provider", 21))
            .chain((0..24).map(|id| model("saved", id)))
            .chain((24..40).map(|id| model("new provider", id)))
            .collect();
        picker.replace_rows(next, 0, PartialEq::eq);
        let _ = picker.render(55, 12, &palette);
        assert_eq!(picker.filter, "same-model");
        assert_eq!(picker.viewport, Some(old_top + 1));
        assert!(matches!(
            picker.key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)),
            Pick::Selected(("saved", 21))
        ));
    }
}
