use pulldown_cmark::{CodeBlockKind, Event, Parser, Tag, TagEnd};
use serde_json::Value;

use super::view::{Line, Palette, clean, wrap};

pub(super) enum Entry {
    User(String),
    Command(String),
    Reply(String),
    Reasoning(String),
    Tool {
        name: String,
        label: String,
        result: Option<String>,
        ok: Option<bool>,
    },
    Notice(String),
    Receipt(String, bool),
}

pub(super) fn rows(
    entries: &[Entry],
    width: usize,
    p: &Palette,
    expanded: bool,
    thinking: bool,
) -> Vec<Line> {
    let mut out = Vec::new();
    let mut thread = false;
    let mut bash = Vec::new();
    for entry in entries {
        if let Entry::Tool {
            name,
            label,
            result,
            ok,
        } = entry
            && name == "bash"
        {
            bash.push((label.as_str(), result.as_deref(), *ok));
            continue;
        }
        commands(&mut out, &mut bash, width, p, expanded);
        match entry {
            Entry::User(text) => {
                out.push(Line::default());
                let mut lines: Vec<_> = text.lines().map(str::to_owned).collect();
                if lines.len() > 12 {
                    let tail = lines.split_off(lines.len() - 3);
                    let skipped = lines.len() - 6;
                    lines.truncate(6);
                    lines.push(format!("… {skipped} more lines"));
                    lines.extend(tail);
                }
                for (i, text) in wrap(&lines.join("\n"), width.saturating_sub(3))
                    .iter()
                    .enumerate()
                {
                    let mut line = Line::styled(if i == 0 { " › " } else { "   " }, p.accent, 1);
                    line.bg = Some(p.band);
                    line.push(text, None, 1);
                    out.push(line);
                }
                out.push(Line::styled(" │", p.rule, 0));
                thread = true;
            }
            Entry::Command(text) => {
                out.push(Line::default());
                let mut line = Line::styled(" › ", p.accent, 1);
                line.push(text, None, 0);
                out.push(line);
            }
            Entry::Reply(text) => {
                let content = markdown(text, width.saturating_sub(4), p);
                for (i, text) in content.into_iter().enumerate() {
                    let mark = if i == 0 {
                        " ├─ "
                    } else if text.width() == 0 {
                        " │"
                    } else {
                        " │  "
                    };
                    let mut line = Line::styled(mark, p.rule, 0);
                    line.extend(text);
                    out.push(line);
                }
            }
            Entry::Reasoning(text) => {
                if thinking {
                    branch(&mut out, &format!("◇ {text}"), p.dim, width, p);
                }
            }
            Entry::Tool {
                name,
                label,
                result,
                ok,
            } => {
                let Some(result) = result else {
                    continue;
                };
                let first = result.lines().next().unwrap_or_default();
                let error = ok.map_or_else(|| first.starts_with(&format!("{name}: ")), |ok| !ok);
                let status = if error {
                    "error"
                } else {
                    first
                        .split_once('(')
                        .map(|(_, t)| t.trim_end_matches(')'))
                        .unwrap_or("ok")
                };
                branch(
                    &mut out,
                    &format!("{name} {label} · {status}"),
                    if error { p.error } else { p.dim },
                    width,
                    p,
                );
                if expanded || error {
                    output(&mut out, if expanded { result } else { first }, width, p);
                }
            }
            Entry::Notice(text) => {
                if thread {
                    output(&mut out, text, width, p);
                } else {
                    for row in wrap(text, width.saturating_sub(2)) {
                        out.push(Line::styled(&format!("  {row}"), p.dim, 0));
                    }
                }
            }
            Entry::Receipt(text, ok) => {
                out.push(Line::styled(" │", p.rule, 0));
                let mut line = Line::styled(" ╰─ ", p.rule, 0);
                line.push(
                    if *ok { "✓ " } else { "⏹ " },
                    Some(if *ok { p.ok } else { p.error }),
                    0,
                );
                for (i, row) in wrap(text, width.saturating_sub(6)).iter().enumerate() {
                    if i != 0 {
                        out.push(line);
                        line = Line::styled("    ", p.rule, 0);
                    }
                    line.push(row, Some(p.dim), 0);
                }
                out.push(line);
                thread = false;
            }
        }
    }
    commands(&mut out, &mut bash, width, p, expanded);
    out
}

fn commands(
    out: &mut Vec<Line>,
    commands: &mut Vec<(&str, Option<&str>, Option<bool>)>,
    width: usize,
    p: &Palette,
    expanded: bool,
) {
    if commands.is_empty() {
        return;
    }
    let active = commands.iter().any(|(_, r, _)| r.is_none());
    let failures = commands
        .iter()
        .filter(|(_, r, ok)| r.is_some_and(|text| failed(text, *ok)))
        .count();
    if !expanded {
        let verb = if active { "Running" } else { "Ran" };
        let count = commands.len();
        let label = format!(
            "{verb} {count} shell command{}",
            if count == 1 { "" } else { "s" }
        );
        let extra = if failures > 0 {
            format!(" · {failures} failed")
        } else {
            String::new()
        };
        branch(out, &(label + &extra), p.dim, width, p);
    }
    for (label, result, ok) in commands.drain(..) {
        if expanded || result.is_some_and(|text| failed(text, ok)) {
            branch(out, &format!("$ {label}"), p.shell, width, p);
            if let Some(result) = result {
                let tail = result.lines().count().saturating_sub(8);
                let body = if expanded {
                    result.to_owned()
                } else {
                    result.lines().skip(tail).collect::<Vec<_>>().join("\n")
                };
                output(out, &body, width, p);
            }
        }
    }
}

fn failed(text: &str, ok: Option<bool>) -> bool {
    ok.map_or_else(
        || {
            text.lines()
                .last()
                .is_some_and(|s| !s.starts_with("[exit 0,") && !s.starts_with("[exit 0]"))
        },
        |ok| !ok,
    )
}

fn branch(out: &mut Vec<Line>, text: &str, color: super::view::Ink, width: usize, p: &Palette) {
    for (i, row) in wrap(text, width.saturating_sub(4)).iter().enumerate() {
        let mut line = Line::styled(if i == 0 { " ├─ " } else { " │  " }, p.rule, 0);
        line.push(row, Some(color), 0);
        out.push(line);
    }
}

fn output(out: &mut Vec<Line>, text: &str, width: usize, p: &Palette) {
    for row in wrap(text, width.saturating_sub(4)) {
        let mut line = Line::styled(" │  ", p.rule, 0);
        line.push(&row, Some(p.dim), 0);
        out.push(line);
    }
}

fn markdown(text: &str, width: usize, p: &Palette) -> Vec<Line> {
    let mut lines = vec![];
    let mut row = Line::default();
    let mut emphasis = 0;
    let mut link = false;
    let mut code = false;
    let mut list = Vec::new();
    let flush = |lines: &mut Vec<Line>, row: &mut Line| {
        if row.width() > 0 {
            lines.push(std::mem::take(row));
        }
    };
    for event in Parser::new(text) {
        match event {
            Event::Start(Tag::Heading { .. } | Tag::Strong) => emphasis |= 1,
            Event::Start(Tag::Emphasis | Tag::BlockQuote(_)) => emphasis |= 2,
            Event::Start(Tag::Link { .. }) => link = true,
            Event::Start(Tag::List(n)) => list.push(n),
            Event::Start(Tag::Item) => {
                flush(&mut lines, &mut row);
                row.push(&"  ".repeat(list.len().saturating_sub(1)), None, 0);
                if let Some(Some(n)) = list.last_mut() {
                    row.push(&format!("{n}. "), None, 0);
                    *n += 1;
                } else {
                    row.push("- ", None, 0);
                }
            }
            Event::Start(Tag::CodeBlock(kind)) => {
                flush(&mut lines, &mut row);
                code = true;
                if let CodeBlockKind::Fenced(lang) = kind
                    && !lang.is_empty()
                {
                    lines.push(Line::styled(&lang, p.dim, 0));
                }
            }
            Event::End(TagEnd::Paragraph | TagEnd::BlockQuote(_)) => {
                flush(&mut lines, &mut row);
                if list.is_empty() {
                    lines.push(Line::default());
                }
            }
            Event::End(TagEnd::Heading(_)) => {
                flush(&mut lines, &mut row);
                emphasis &= !1;
            }
            Event::End(TagEnd::Strong) => emphasis &= !1,
            Event::End(TagEnd::Emphasis) => emphasis &= !2,
            Event::End(TagEnd::Link) => link = false,
            Event::End(TagEnd::Item) => flush(&mut lines, &mut row),
            Event::End(TagEnd::List(_)) => {
                list.pop();
                if list.is_empty() {
                    lines.push(Line::default());
                }
            }
            Event::End(TagEnd::CodeBlock) => {
                flush(&mut lines, &mut row);
                lines.push(Line::default());
                code = false;
            }
            Event::SoftBreak => row.push(" ", None, 0),
            Event::HardBreak => lines.push(std::mem::take(&mut row)),
            Event::Rule => lines.push(Line::styled(&"─".repeat(width.min(32)), p.rule, 0)),
            Event::Code(s) => add_text(&mut lines, &mut row, &s, width, Some(p.code), emphasis),
            Event::Text(s) | Event::InlineHtml(s) | Event::Html(s) => {
                if code {
                    for line in s.lines() {
                        for line in wrap(line, width) {
                            lines.push(Line::styled(&line, p.code, 0));
                        }
                    }
                } else {
                    add_text(
                        &mut lines,
                        &mut row,
                        &s,
                        width,
                        link.then_some(p.accent),
                        emphasis | if link { 4 } else { 0 },
                    );
                }
            }
            _ => (),
        }
    }
    flush(&mut lines, &mut row);
    while lines.last().is_some_and(|r| r.width() == 0) {
        lines.pop();
    }
    lines
}

fn add_text(
    lines: &mut Vec<Line>,
    row: &mut Line,
    text: &str,
    width: usize,
    color: Option<super::view::Ink>,
    style: u8,
) {
    use unicode_width::UnicodeWidthStr;
    let text = clean(text);
    let mut rest = text.as_str();
    while !rest.is_empty() {
        let remaining = width.max(2).saturating_sub(row.width());
        let part = super::view::fit(rest, remaining);
        if part.is_empty() {
            lines.push(std::mem::take(row));
            continue;
        }
        let end = if part.len() == rest.len() {
            part.len()
        } else {
            part.rfind(' ').filter(|&i| i > 0).unwrap_or(part.len())
        };
        row.push(&rest[..end], color, style);
        rest = &rest[end..];
        if !rest.is_empty() {
            lines.push(std::mem::take(row));
            rest = rest.trim_start_matches(' ');
        } else if row.width() > width.max(2) && text.width() > 0 {
            lines.push(std::mem::take(row));
        }
    }
}

pub(super) fn label(name: &str, args: &Value) -> String {
    let key = match name {
        "bash" => "command",
        "grep" | "find" => "pattern",
        _ => "path",
    };
    args[key]
        .as_str()
        .or(args["description"].as_str())
        .unwrap_or_default()
        .to_owned()
}
