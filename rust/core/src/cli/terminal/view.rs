use std::io::{self, Stdout, Write};

use crossterm::{cursor, event, execute, terminal};
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

pub(super) type Ink = (u8, u8, u8);

const PLANET_ART: &str = include_str!("../../../assets/ringed-planet.txt");

pub(super) struct Palette {
    pub accent: Ink,
    pub dim: Ink,
    pub rule: Ink,
    pub ok: Ink,
    pub error: Ink,
    pub shell: Ink,
    pub code: Ink,
    pub band: Ink,
}

fn rgb(n: u32) -> Ink {
    ((n >> 16) as u8, (n >> 8) as u8, n as u8)
}

impl Palette {
    pub(super) fn new(theme: &str) -> Self {
        let light = theme == "light"
            || (theme == "auto"
                && std::env::var("COLORFGBG")
                    .ok()
                    .is_some_and(|s| matches!(s.rsplit(';').next(), Some("7" | "15"))));
        let colors = if light {
            [
                0x6b3ff2, 0x66666b, 0xb4b4ae, 0x1a7f37, 0xcf222e, 0xd92a5e, 0x2a5fd1, 0xe9e9e4,
            ]
        } else {
            [
                0xa48bff, 0x9c9ca1, 0x55555c, 0x5cc98b, 0xff6b6b, 0xff4d8d, 0x8fb6ff, 0x26262b,
            ]
        };
        let [accent, dim, rule, ok, error, shell, code, band] = colors.map(rgb);
        Self {
            accent,
            dim,
            rule,
            ok,
            error,
            shell,
            code,
            band,
        }
    }

    pub(super) fn banner(
        &self,
        width: usize,
        height: usize,
        about: &str,
        folder: &str,
    ) -> Vec<Line> {
        let mut title = Line::default();
        title.push("Freehand", None, 1);
        title.push(&format!("  v{}", crate::VERSION), Some(self.dim), 0);
        let info = [
            Line::default(),
            title,
            Line::styled("Give the model a freehand!", self.dim, 2),
            Line::default(),
            Line::styled(about, self.dim, 0),
            Line::styled(folder, self.dim, 0),
        ];
        // Fit the supplied art as a whole; do not trim Braille blanks, wrap
        // rows or consume terminal rows needed by the prompt and controls.
        let art = PLANET_ART.lines();
        let draw = height >= art.clone().count() + info.len()
            && art.clone().all(|line| line.width() <= width);
        let mut rows = if draw {
            art.map(|line| Line::styled(line, self.accent, 0))
                .collect::<Vec<_>>()
        } else {
            Vec::new()
        };
        rows.extend(info.into_iter().skip(usize::from(!draw)).map(|text| {
            let mut row = Line::plain("  ");
            row.extend(text);
            row
        }));
        rows
    }
}

#[derive(Default)]
pub(super) struct Line {
    spans: Vec<(String, Option<Ink>, u8)>,
    pub bg: Option<Ink>,
}

impl Line {
    pub(super) fn plain(text: &str) -> Self {
        let mut row = Self::default();
        row.push(text, None, 0);
        row
    }
    pub(super) fn styled(text: &str, color: Ink, style: u8) -> Self {
        let mut row = Self::default();
        row.push(text, Some(color), style);
        row
    }
    pub(super) fn push(&mut self, text: &str, color: Option<Ink>, style: u8) {
        if !text.is_empty() {
            self.spans
                .push((clean(text).replace(['\n', '\t'], " "), color, style));
        }
    }
    pub(super) fn extend(&mut self, other: Self) {
        self.spans.extend(other.spans);
    }
    pub(super) fn width(&self) -> usize {
        self.spans.iter().map(|(s, _, _)| s.width()).sum()
    }
    fn write(&self, out: &mut impl Write, limit: usize, colors: bool) -> io::Result<()> {
        let mut left = limit;
        let background = |out: &mut dyn Write| -> io::Result<()> {
            if colors && let Some((r, g, b)) = self.bg {
                write!(out, "\x1b[48;2;{r};{g};{b}m")?;
            }
            Ok(())
        };
        for (text, color, style) in &self.spans {
            if left == 0 {
                break;
            }
            let text = fit(text, left);
            if colors {
                background(out)?;
                if let Some((r, g, b)) = color {
                    write!(out, "\x1b[38;2;{r};{g};{b}m")?;
                }
                if style & 1 != 0 {
                    out.write_all(b"\x1b[1m")?;
                }
                if style & 2 != 0 {
                    out.write_all(b"\x1b[3m")?;
                }
                if style & 4 != 0 {
                    out.write_all(b"\x1b[4m")?;
                }
            }
            write!(out, "{text}")?;
            if colors {
                out.write_all(b"\x1b[0m")?;
            }
            left -= text.width();
        }
        if self.bg.is_some() && colors && left > 0 {
            background(out)?;
            write!(out, "{:left$}\x1b[0m", "")?;
        }
        Ok(())
    }
}

pub(super) fn clean(text: &str) -> String {
    text.chars()
        .filter(|&c| matches!(c, '\n' | '\t') || !c.is_control())
        .collect()
}

pub(super) fn fit(text: &str, width: usize) -> &str {
    let mut used = 0;
    let mut end = 0;
    for (idx, part) in text.grapheme_indices(true) {
        used += part.width();
        if used > width {
            break;
        }
        end = idx + part.len();
    }
    &text[..end]
}

pub(super) fn wrap(text: &str, width: usize) -> Vec<String> {
    let width = width.max(2);
    let input = clean(text).replace('\t', "    ");
    let mut rows = Vec::new();
    for mut rest in input.split('\n') {
        while rest.width() > width {
            let part = fit(rest, width);
            let split = part.rfind(' ').filter(|&i| i > 0).unwrap_or(part.len());
            rows.push(rest[..split].to_owned());
            rest = rest[split..].trim_start_matches(' ');
        }
        rows.push(rest.to_owned());
    }
    rows
}

pub(super) struct Screen {
    out: Stdout,
    colors: bool,
    mouse: bool,
}

impl Screen {
    pub(super) fn open(mouse: bool) -> io::Result<Self> {
        terminal::enable_raw_mode()?;
        let mut screen = Self {
            out: io::stdout(),
            colors: std::env::var_os("NO_COLOR").is_none(),
            mouse: false,
        };
        execute!(
            screen.out,
            terminal::EnterAlternateScreen,
            terminal::DisableLineWrap,
            event::EnableBracketedPaste,
            cursor::Hide
        )?;
        screen.mouse(mouse)?;
        Ok(screen)
    }

    pub(super) fn mouse(&mut self, enabled: bool) -> io::Result<()> {
        if enabled == self.mouse {
            return Ok(());
        }
        if enabled {
            execute!(self.out, event::EnableMouseCapture)?;
        } else {
            execute!(self.out, event::DisableMouseCapture)?;
        }
        self.mouse = enabled;
        Ok(())
    }

    pub(super) fn draw(
        &mut self,
        rows: &[Line],
        width: usize,
        cursor: Option<(usize, usize)>,
    ) -> io::Result<()> {
        let mut frame = Vec::new();
        frame.extend_from_slice(b"\x1b[?25l\x1b[H");
        for (i, row) in rows.iter().enumerate() {
            if i > 0 {
                frame.extend_from_slice(b"\r\n");
            }
            frame.extend_from_slice(b"\x1b[2K");
            row.write(&mut frame, width, self.colors)?;
        }
        frame.extend_from_slice(b"\x1b[J");
        if let Some((row, col)) = cursor {
            write!(frame, "\x1b[{};{}H\x1b[?25h", row + 1, col + 1)?;
        }
        self.out.write_all(&frame)?;
        self.out.flush()
    }
}

impl Drop for Screen {
    fn drop(&mut self) {
        let _ = execute!(
            self.out,
            event::DisableMouseCapture,
            event::DisableBracketedPaste,
            terminal::LeaveAlternateScreen,
            terminal::EnableLineWrap,
            cursor::Show
        );
        let _ = terminal::disable_raw_mode();
    }
}

pub(super) fn scrollback(lines: &[Line], width: usize) -> io::Result<()> {
    let colors = std::env::var_os("NO_COLOR").is_none();
    let mut out = io::stdout().lock();
    for row in lines.iter().skip(lines.len().saturating_sub(5000)) {
        row.write(&mut out, width, colors)?;
        writeln!(out)?;
    }
    out.flush()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rendered(banner: Vec<Line>, width: usize) -> Vec<String> {
        banner
            .iter()
            .map(|line| {
                let mut out = Vec::new();
                line.write(&mut out, width, false).unwrap();
                String::from_utf8(out).unwrap()
            })
            .collect()
    }

    #[test]
    fn banner_uses_every_art_row_exactly_including_braille_blanks() {
        let art = PLANET_ART.lines().collect::<Vec<_>>();
        assert_eq!(art.len(), 12);
        assert_eq!(art.iter().map(|line| line.width()).max(), Some(51));
        assert!(
            art.iter()
                .flat_map(|line| line.chars())
                .all(|ch| ('\u{2800}'..='\u{28ff}').contains(&ch))
        );
        let palette = Palette::new("dark");
        let rows = rendered(palette.banner(51, 18, "fixture model", "~/project"), 51);
        assert_eq!(&rows[..art.len()], art);
        assert!(rows[art.len() + 1].contains("Freehand  v"));
        assert_eq!(rows.last().unwrap(), "  ~/project");
    }

    #[test]
    fn banner_uses_quiet_text_fallback_if_art_does_not_fit() {
        let palette = Palette::new("light");
        for (width, height) in [(50, 20), (80, 17)] {
            let rows = rendered(
                palette.banner(width, height, "fixture model", "~/project"),
                width,
            );
            assert_eq!(rows.len(), 5);
            assert!(rows[0].contains("Freehand  v"));
            assert!(rows[1].contains("Give the model a freehand!"));
            assert_eq!(rows[3], "  fixture model");
            assert_eq!(rows[4], "  ~/project");
        }
    }
}
