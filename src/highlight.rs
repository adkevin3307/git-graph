//! Syntax colors for the whole-file view (`f`), from [bat](https://github.com/sharkdp/bat)
//! when it is installed: the file goes to `bat` on its standard input, in the background,
//! and its colored output is read back. Without bat, files are shown uncolored.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc::{self, Receiver};

use ansi_to_tui::IntoText;
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};

/// Larger files are shown without colors (bat needs about a second for 2 MiB).
pub const MAX_COLORED: usize = 2 << 20;

/// A tab, as wide as in the diff.
const TAB: &str = "    ";

/// A line of a file as shown, and its colors.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SourceLine {
    /// Tabs expanded like the diff's, other control characters shown as `�`.
    pub text: String,
    /// Colored byte ranges of `text`, in order.
    pub spans: Vec<(u32, u32, Style)>,
}

impl SourceLine {
    /// The line with its colors, for drawing.
    pub fn styled(&self) -> Line<'static> {
        let mut spans = Vec::new();
        let mut at = 0;
        for &(start, end, style) in &self.spans {
            let (start, end) = (start as usize, end as usize);
            if start > at {
                spans.push(Span::raw(self.text[at..start].to_string()));
            }
            spans.push(Span::styled(self.text[start..end].to_string(), style));
            at = end;
        }
        if at < self.text.len() {
            spans.push(Span::raw(self.text[at..].to_string()));
        }
        Line::from(spans)
    }
}

/// How many lines `text` has, counted like [`plain_lines`]: a final newline ends the last
/// line rather than starting another.
pub fn line_count(text: &str) -> usize {
    if text.is_empty() {
        0
    } else {
        text.strip_suffix('\n').unwrap_or(text).split('\n').count()
    }
}

/// The file's lines, uncolored.
pub fn plain_lines(text: &str) -> Vec<SourceLine> {
    if text.is_empty() {
        return Vec::new();
    }
    text.strip_suffix('\n')
        .unwrap_or(text)
        .split('\n')
        .map(plain_line)
        .collect()
}

/// A line of a file (without its newline), uncolored.
pub fn plain_line(raw: &str) -> SourceLine {
    let raw = raw.strip_suffix('\r').unwrap_or(raw);
    show(raw.chars().map(|c| (c, Style::new())))
}

/// `bat` on the `PATH`, or `batcat`, as Debian and Ubuntu call it.
pub fn find_bat() -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    ["bat", "batcat"].into_iter().find_map(|name| {
        let file = format!("{name}{}", std::env::consts::EXE_SUFFIX);
        std::env::split_paths(&path)
            .map(|dir| dir.join(&file))
            .find(|p| is_executable(p))
    })
}

#[cfg(unix)]
fn is_executable(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    path.metadata()
        .is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
}

#[cfg(not(unix))]
fn is_executable(path: &Path) -> bool {
    path.is_file()
}

/// Colors `text` with bat in the background. `name` (the file's path in the repository)
/// picks the language, as well as any `--map-syntax` rules in bat's config. The receiver
/// gets the colored lines; it is closed without them when bat fails, or when its output
/// isn't the file's text line for line.
pub fn color(bat: &Path, name: &str, text: String) -> Receiver<Vec<SourceLine>> {
    let (tx, rx) = mpsc::channel();
    let (bat, name) = (bat.to_path_buf(), name.to_string());
    std::thread::spawn(move || {
        if let Some(lines) = run_bat(&bat, &name, &text) {
            let _ = tx.send(lines);
        }
    });
    rx
}

fn run_bat(bat: &Path, name: &str, text: &str) -> Option<Vec<SourceLine>> {
    // The user's theme and syntax mappings apply; these override anything in bat's config
    // that would change the text: decorations, wrapping, tabs and the pager.
    let mut child = Command::new(bat)
        .args([
            "--color=always",
            "--paging=never",
            "--style=plain",
            "--wrap=never",
            "--tabs=0",
            "--file-name",
            name,
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let mut stdin = child.stdin.take()?;
    // Written from another thread: bat writes its output while it reads, and would wait
    // for us to read it once the pipe is full.
    let output = std::thread::scope(|s| {
        s.spawn(move || {
            let _ = stdin.write_all(text.as_bytes());
        });
        child.wait_with_output()
    })
    .ok()?;
    if !output.status.success() {
        return None;
    }
    let lines = parse(&output.stdout)?;
    let plain = plain_lines(text);
    let same =
        lines.len() == plain.len() && lines.iter().zip(&plain).all(|(a, b)| a.text == b.text);
    same.then_some(lines)
}

/// bat's colored output as lines. Colors, italics and underlines are kept; bold and
/// backgrounds are dropped, as everywhere else in the tools.
fn parse(output: &[u8]) -> Option<Vec<SourceLine>> {
    let output = output.strip_suffix(b"\n").unwrap_or(output);
    if output.is_empty() {
        return Some(Vec::new());
    }
    let text = output.into_text().ok()?;
    let lines = text
        .lines
        .iter()
        .map(|line| {
            let mut chars: Vec<(char, Style)> = Vec::new();
            for span in &line.spans {
                let style = kept(line.style.patch(span.style));
                chars.extend(span.content.chars().map(|c| (c, style)));
            }
            if chars.last().is_some_and(|&(c, _)| c == '\r') {
                chars.pop();
            }
            show(chars.into_iter())
        })
        .collect();
    Some(lines)
}

/// The part of a style that is shown: the color (none for the terminal's own), italics
/// and underlines.
fn kept(style: Style) -> Style {
    let mut kept = Style::new();
    if let Some(fg) = style.fg.filter(|&c| c != Color::Reset) {
        kept = kept.fg(fg);
    }
    kept.add_modifier(style.add_modifier & (Modifier::ITALIC | Modifier::UNDERLINED))
}

/// A line from its characters and their styles: tabs expanded, other control characters
/// as `�`, and runs of one style merged into a span.
fn show(chars: impl Iterator<Item = (char, Style)>) -> SourceLine {
    let mut text = String::new();
    let mut spans: Vec<(u32, u32, Style)> = Vec::new();
    for (c, style) in chars {
        let start = text.len() as u32;
        match c {
            '\t' => text.push_str(TAB),
            c if c.is_control() => text.push('\u{FFFD}'),
            c => text.push(c),
        }
        if style == Style::new() {
            continue;
        }
        let end = text.len() as u32;
        match spans.last_mut() {
            Some(last) if last.2 == style && last.1 == start => last.1 = end,
            _ => spans.push((start, end, style)),
        }
    }
    SourceLine { text, spans }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rgb(r: u8, g: u8, b: u8) -> Style {
        Style::new().fg(Color::Rgb(r, g, b))
    }

    #[test]
    fn plain_lines_expand_tabs_and_hide_control_characters() {
        let lines = plain_lines("a\tb\r\nc\x07\n\n");
        let text: Vec<&str> = lines.iter().map(|l| l.text.as_str()).collect();
        assert_eq!(text, ["a    b", "c\u{FFFD}", ""]);
        assert!(lines.iter().all(|l| l.spans.is_empty()));
        // A final newline ends the last line; without one the last line still counts
        assert_eq!(line_count("a\tb\r\nc\x07\n\n"), 3);
        assert_eq!(
            (line_count(""), line_count("x"), line_count("x\n")),
            (0, 1, 1)
        );
        assert!(plain_lines("").is_empty());
    }

    #[test]
    fn colors_are_kept_but_not_bold_or_backgrounds() {
        // The way bat writes: every token colored, then reset, a reset before each newline
        let out = "\x1b[38;2;249;38;114mfn\x1b[0m\x1b[38;2;248;248;242m \x1b[0m\
                   \x1b[1;38;2;166;226;46mmain\x1b[0m\x1b[48;2;0;0;0m()\x1b[0m\n\
                   \t\x1b[3;38;2;117;113;94m// x\x1b[0m\n";
        let lines = parse(out.as_bytes()).unwrap();
        assert_eq!(lines.len(), 2);
        assert_eq!(lines[0].text, "fn main()");
        assert_eq!(
            lines[0].spans,
            [
                (0, 2, rgb(249, 38, 114)),
                (2, 3, rgb(248, 248, 242)),
                // Bold dropped, the color kept; the background dropped, so no span
                (3, 7, rgb(166, 226, 46)),
            ]
        );
        assert_eq!(lines[1].text, "    // x");
        let italic = rgb(117, 113, 94).add_modifier(Modifier::ITALIC);
        assert_eq!(lines[1].spans, [(4, 8, italic)]);
        // Drawn as the text with its colors
        let line = lines[0].styled();
        let shown: String = line.spans.iter().map(|s| s.content.as_ref()).collect();
        assert_eq!(shown, "fn main()");
        assert_eq!(line.spans[2].style, rgb(166, 226, 46));
    }

    #[test]
    fn bat_colors_a_file_like_the_plain_text() {
        let Some(bat) = find_bat() else {
            return; // bat isn't installed here
        };
        let text = "fn main() {\n\tlet s = \"x\"; // done\n}\n";
        let lines = color(&bat, "src/main.rs", text.to_string()).recv().unwrap();
        assert_eq!(
            lines.iter().map(|l| &l.text).collect::<Vec<_>>(),
            plain_lines(text)
                .iter()
                .map(|l| &l.text)
                .collect::<Vec<_>>()
        );
        assert!(lines.iter().any(|l| !l.spans.is_empty()));
    }
}
