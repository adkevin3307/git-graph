use chrono::{DateTime, FixedOffset, Local, TimeZone};
use ratatui::Frame;
use ratatui::buffer::Buffer;
use ratatui::layout::{Constraint, Layout, Margin, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{
    Block, BorderType, Borders, Clear, List, ListItem, ListState, Paragraph, Scrollbar,
    ScrollbarOrientation, ScrollbarState, Wrap,
};
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

use crate::app::{App, FileRow, FileView, Focus, Mode, branch_matches, tag_text};
use crate::graph::Cell;
use crate::input::LineEditor;
use crate::matcher::Matcher;
use crate::repo::{DiffKind, Mark, RefKind, RefLabel, UNCHANGED};
use crate::selection::{self, Pane, PaneLayout};

// Fixed RGB colors (not terminal theme colors, which vary and can be dark,
// e.g. "bright blue" in Windows Terminal) chosen to stay legible on dark
// backgrounds, including the selected-row highlight.
const PALETTE: [Color; crate::graph::PALETTE_SIZE] = [
    Color::Rgb(94, 149, 217),  // blue (primary branch)
    Color::Rgb(102, 187, 102), // green
    Color::Rgb(200, 115, 200), // magenta
    Color::Rgb(204, 178, 85),  // yellow
    Color::Rgb(85, 183, 196),  // cyan
    Color::Rgb(217, 106, 106), // red
    Color::Rgb(217, 144, 76),  // orange
    Color::Rgb(157, 132, 217), // purple
    Color::Rgb(217, 132, 174), // pink
    Color::Rgb(162, 200, 85),  // lime
    Color::Rgb(187, 162, 119), // tan
    Color::Rgb(60, 178, 157),  // teal
];
const TAG: Color = Color::Rgb(212, 191, 110);
const ACCENT: Color = Color::Cyan;
const DIM: Color = Color::DarkGray;
const YELLOW: Color = Color::Rgb(204, 178, 85);
const RED: Color = Color::Rgb(217, 106, 106);
/// Lines a commit added, in the whole-file view's marks.
const GREEN: Color = Color::Rgb(102, 187, 102);
/// Lines a commit removed, shown with `d` in the whole file: grayed out like secondary
/// text, readable but behind the file's own lines.
const GRAYED: Color = Color::Rgb(153, 153, 153);
/// Active filters, as in track's and monitor's panel titles.
const MAGENTA: Color = Color::Rgb(200, 115, 200);
/// The selected row (the commit list's, the focused file list's) and the current search
/// match's rows, as in track.
const SELECTED_BG: Color = Color::Rgb(45, 55, 75);
/// Widest the input boxes get (search, filter by file, go to line).
const INPUT_WIDTH: u16 = 60;
/// The branch picker is wider, for long ref names, and lists up to `PICKER_ROWS` refs.
const PICKER_WIDTH: u16 = 80;
const PICKER_ROWS: u16 = 20;

fn color(i: usize) -> Color {
    PALETTE[i % PALETTE.len()]
}

pub fn draw(f: &mut Frame, app: &mut App) {
    let [header, main, footer] = Layout::vertical([
        Constraint::Length(1),
        Constraint::Min(3),
        Constraint::Length(1),
    ])
    .areas(f.area());
    app.panes.clear();
    draw_header(f, app, header);

    let wide = main.width >= 120;
    let (list, side) = if wide {
        let [a, b] = Layout::horizontal([Constraint::Percentage(62), Constraint::Percentage(38)])
            .areas(main);
        (a, b)
    } else {
        let [a, b] =
            Layout::vertical([Constraint::Percentage(60), Constraint::Percentage(40)]).areas(main);
        (a, b)
    };
    if app.diff_fullscreen() {
        // Maximized diff (z): use the whole area, hiding commit details and files.
        app.files_area = Rect::default();
        app.commit_area = Rect::default();
        draw_diff(f, app, main);
    } else {
        // Otherwise a diff takes the graph's place beside the details and files.
        if app.diff.is_some() {
            draw_diff(f, app, list);
        } else {
            draw_graph(f, app, list);
        }
        draw_side(f, app, side, wide);
    }
    draw_footer(f, app, footer);
    draw_selection(f.buffer_mut(), app);

    if let Mode::Help { scroll } = app.mode {
        draw_help(f, app, scroll);
    }
    match &app.mode {
        Mode::Branches { selected } => {
            (app.picker_page, app.picker_hmax) = draw_branches(f, app, *selected)
        }
        Mode::Search => draw_search(f, app),
        Mode::Filter => draw_filter(f, app),
        Mode::Goto => draw_goto(f, app),
        _ => {}
    }
}

/// The screen while the history of the repository in `workdir` is read: the frame
/// [`draw`] fills once it is, with empty panels, so only their contents change then.
pub fn draw_loading(f: &mut Frame, workdir: &str) {
    // The last row stays empty: no keys but q and ctrl-c work yet
    let [header_area, main, _] = Layout::vertical([
        Constraint::Length(1),
        Constraint::Min(3),
        Constraint::Length(1),
    ])
    .areas(f.area());
    let line = header(
        "git-graph",
        &short_path(workdir),
        Vec::new(),
        String::new(),
        header_area.width,
    );
    f.render_widget(line, header_area);

    let wide = main.width >= 120;
    let [list, side] = if wide {
        Layout::horizontal([Constraint::Percentage(62), Constraint::Percentage(38)]).areas(main)
    } else {
        Layout::vertical([Constraint::Percentage(60), Constraint::Percentage(40)]).areas(main)
    };
    let block = panel("Commits", true);
    let inner = block.inner(list);
    f.render_widget(block, list);
    f.render_widget(
        Paragraph::new(Line::styled("reading the history…", Style::new().fg(DIM)).centered()),
        inner,
    );
    let [info, files] = if wide {
        Layout::vertical([Constraint::Percentage(45), Constraint::Percentage(55)]).areas(side)
    } else {
        Layout::horizontal([Constraint::Percentage(50), Constraint::Percentage(50)]).areas(side)
    };
    f.render_widget(panel("Commit", false), info);
    f.render_widget(panel("Files", false), files);
}

fn draw_header(f: &mut Frame, app: &App, area: Rect) {
    let mut status = vec![
        Span::styled("  on ", Style::new().fg(DIM)),
        Span::styled(app.snap.head_name.clone(), Style::new().fg(PALETTE[0])),
    ];
    if let Some(p) = &app.snap.primary {
        status.push(Span::styled(format!("  trunk: {p}"), Style::new().fg(DIM)));
    }
    // Like track's line count and monitor's host and clock: the position in the history
    let n = app.snap.commits.len();
    let right = format!(
        "{}/{n}{} ",
        if n == 0 { 0 } else { app.selected + 1 },
        if app.snap.truncated { "+" } else { "" }
    );
    let line = header(
        "git-graph",
        &short_path(&app.snap.workdir),
        status,
        right,
        area.width,
    );
    f.render_widget(line, area);
}

fn panel(title: &str, focused: bool) -> Block<'_> {
    panel_line(vec![panel_name(title, focused), Span::raw(" ")], focused)
}

/// A panel's name at the start of its title, cyan when it has focus.
fn panel_name(name: &str, focused: bool) -> Span<'static> {
    let style = if focused {
        Style::new().fg(ACCENT)
    } else {
        Style::new()
    };
    Span::styled(format!(" {name}"), style)
}

/// A panel whose title is made of `spans`.
fn panel_line<'a>(spans: Vec<Span<'a>>, focused: bool) -> Block<'a> {
    Block::new()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::new().fg(if focused { ACCENT } else { DIM }))
        .title(Line::from(spans))
}

fn draw_graph(f: &mut Frame, app: &mut App, area: Rect) {
    // One title, like track's "Log  filter: …": the name, then the file filters
    let focused = app.focus == Focus::Graph;
    let mut title = vec![panel_name("Commits", focused)];
    title.extend(filter_title(app));
    title.push(Span::raw(" "));
    let mut block = panel_line(title, focused);
    if let Some(title) = search_title(app) {
        block = block.title(title);
    }
    let inner = block.inner(area);
    f.render_widget(block, area);
    app.page = inner.height.max(1) as usize;
    if app.snap.commits.is_empty() && !app.filters.is_empty() && !app.filter_pending {
        let msg = "no commit changes a matching file (esc removes the filter)";
        f.render_widget(
            Paragraph::new(Line::styled(msg, Style::new().fg(DIM)).centered()),
            inner,
        );
    }
    // Re-clamp in case the viewport changed size.
    if let Some(&sel_row) = app.snap.commit_row.get(app.selected)
        && sel_row >= app.offset + app.page
    {
        app.offset = sel_row + 1 - app.page;
    }

    let end = (app.offset + app.page).min(app.snap.rows.len());
    // The graph has one width for every row (like git-igitt), so text lines
    // up; cap it so text stays readable on very wide histories.
    let max_graph = (inner.width as usize * 2 / 5).max(8);
    let graph_w = app.snap.graph_width.min(max_graph);
    let show_author = inner.width >= 90;

    let now = chrono::Utc::now().timestamp();
    let mut lines = Vec::with_capacity(end.saturating_sub(app.offset));
    for r in app.offset..end {
        let row = &app.snap.rows[r];
        let mut spans: Vec<Span> = Vec::new();

        let cells: &[Cell] = &row.cells;
        let truncated = cells.len() > graph_w;
        for (x, cell) in cells.iter().take(graph_w).enumerate() {
            let ch = if truncated && x == graph_w - 1 {
                '…'
            } else {
                cell.ch()
            };
            spans.push(Span::styled(
                ch.to_string(),
                Style::new().fg(color(cell.color)),
            ));
        }
        let used = cells.len().min(graph_w);
        spans.push(Span::raw(" ".repeat(graph_w - used + 1)));

        // Connector rows carry only graph lines.
        let Some(i) = row.commit else {
            lines.push(Line::from(spans));
            continue;
        };
        let c = &app.snap.commits[i];
        let selected = i == app.selected;
        let is_match = !app.search_hidden && app.matches.binary_search(&i).is_ok();
        let hash_style = if is_match {
            Style::new().fg(Color::Black).bg(Color::Yellow)
        } else {
            Style::new().fg(Color::Yellow)
        };
        spans.push(Span::styled(c.short.clone(), hash_style));
        spans.push(Span::raw(" "));

        if let Some(labels) = app.snap.refs.get(&c.id) {
            for l in labels {
                let (text, style) =
                    ref_style(&l.name, l.kind, app.snap.label_color(l).unwrap_or(c.color));
                spans.push(Span::styled(text, style));
                spans.push(Span::raw(" "));
            }
        }
        let mut summary_style = Style::new();
        if c.parents.len() > 1 {
            summary_style = summary_style.fg(Color::Gray);
        }
        // Right-aligned author + relative date; the summary is truncated to fit.
        let meta = if show_author {
            // Padded by display width: an author name in CJK is twice as wide
            let author = fit(&c.author, 18);
            let pad = " ".repeat(18usize.saturating_sub(text_width(&author)));
            format!(" {pad}{author} · {:>7} ", relative(now - c.time))
        } else {
            format!(" {:>7} ", relative(now - c.time))
        };
        let used: usize = spans.iter().map(|s| s.width()).sum();
        let avail = inner.width as usize;
        let meta_w = text_width(&meta);
        let room = avail.saturating_sub(used + meta_w);
        if room >= 12 {
            let summary = fit(&c.summary, room);
            let pad = room.saturating_sub(text_width(&summary));
            let search = app.search.as_ref().filter(|_| is_match);
            spans.extend(highlight(&summary, search, summary_style));
            spans.push(Span::raw(" ".repeat(pad)));
            spans.push(Span::styled(meta, Style::new().fg(DIM)));
        } else {
            spans.push(Span::styled(c.summary.clone(), summary_style));
        }
        let mut line = Line::from(spans);
        if selected {
            let bg = if app.focus == Focus::Graph {
                SELECTED_BG
            } else {
                Color::Rgb(35, 38, 45)
            };
            line = line.style(Style::new().bg(bg));
        }
        lines.push(line);
    }
    f.render_widget(Paragraph::new(lines), inner);
    let rows = app.snap.rows.len();
    draw_scroll(
        f,
        area,
        app.focus == Focus::Graph,
        app.offset,
        app.page,
        rows,
    );
    app.panes.push(PaneLayout {
        pane: Pane::Graph,
        area: inner,
        row_offset: app.offset,
        col_offset: 0,
    });
}

/// Records the selected pane's rows and highlights the selection.
fn draw_selection(buf: &mut Buffer, app: &mut App) {
    app.resolve_drag();
    let Some(mut sel) = app.selection.take() else {
        return;
    };
    if let Some(layout) = app.panes.iter().find(|p| p.pane == sel.pane).copied() {
        if sel.pane != Pane::Diff {
            let a = layout.area;
            for y in a.y..a.bottom() {
                let row = layout.row_offset + (y - a.y) as usize;
                sel.rows.insert(row, selection::screen_row(buf, a, y));
            }
        }
        selection::highlight(buf, &layout, &sel, |row| app.selection_row_text(&sel, row));
    }
    app.selection = Some(sel);
}

fn ref_style(name: &str, kind: RefKind, lane_color: usize) -> (String, Style) {
    match kind {
        RefKind::Head => (
            format!("[HEAD → {name}]"),
            Style::new().fg(color(lane_color)),
        ),
        RefKind::Local => (format!("[{name}]"), Style::new().fg(color(lane_color))),
        RefKind::Remote => (
            format!("[{name}]"),
            Style::new()
                .fg(color(lane_color))
                .add_modifier(Modifier::ITALIC),
        ),
        RefKind::Tag => (format!("<{}>", tag_text(name)), Style::new().fg(TAG)),
        RefKind::Stash => (format!("[{name}]"), Style::new().fg(color(lane_color))),
    }
}

fn draw_side(f: &mut Frame, app: &mut App, area: Rect, wide: bool) {
    let [info, files] = if wide {
        Layout::vertical([Constraint::Percentage(45), Constraint::Percentage(55)]).areas(area)
    } else {
        Layout::horizontal([Constraint::Percentage(50), Constraint::Percentage(50)]).areas(area)
    };

    if app.snap.commits.get(app.selected).is_none() {
        f.render_widget(panel("Commit", false), info);
        f.render_widget(panel("Files", false), files);
        return;
    }
    let mut lines = commit_lines(app);
    // The search in the details (/ while they have focus): its matches, and the rows of
    // the current one's line once wrapped
    app.commit_area = info;
    app.sync_pane_search(Focus::Commit);
    let (search, current) = pane_marks(app, Focus::Commit);
    if let Some(m) = &search {
        for line in &mut lines {
            *line = highlight_line(std::mem::take(line), m);
        }
    }
    let current = current.and_then(|i| {
        wrapped_rows(&lines, info.width.saturating_sub(2))
            .get(i)
            .copied()
    });
    let text = Paragraph::new(lines).wrap(Wrap { trim: false });
    // Scroll limit from the wrapped height (long messages wrap), so G reaches the end
    // and nothing scrolls past it
    let rows = text.line_count(info.width.saturating_sub(2));
    let rows = u16::try_from(rows).unwrap_or(u16::MAX);
    app.commit_max = rows.saturating_sub(info.height.saturating_sub(2));
    app.commit_scroll = app.commit_scroll.min(app.commit_max);
    let mut block = panel("Commit", app.focus == Focus::Commit);
    if let Some(title) = pane_search_title(app, Focus::Commit) {
        block = block.title(title);
    }
    // Painted first, so the text and its match highlights go on top
    if let Some((start, rows)) = current {
        let inner = info.inner(Margin::new(1, 1));
        paint_rows(f, inner, app.commit_scroll as usize, start..start + rows);
    }
    f.render_widget(text.scroll((app.commit_scroll, 0)).block(block), info);
    app.panes.push(PaneLayout {
        pane: Pane::Commit,
        area: info.inner(Margin::new(1, 1)),
        row_offset: app.commit_scroll as usize,
        col_offset: 0,
    });

    draw_files(f, app, files, app.focus == Focus::Files);
}

/// The selected commit's details, a line each, as the Commit pane shows them (wrapped).
pub fn commit_lines(app: &App) -> Vec<Line<'static>> {
    let Some(c) = app.snap.commits.get(app.selected) else {
        return Vec::new();
    };
    let mut lines = vec![
        Line::from(vec![
            Span::styled("hash      ", Style::new().fg(DIM)),
            Span::styled(c.id.to_string(), Style::new().fg(Color::Yellow)),
        ]),
        Line::from(vec![
            Span::styled("author    ", Style::new().fg(DIM)),
            Span::raw(format!("{} <{}>", c.author, c.email)),
        ]),
        Line::from(vec![
            Span::styled("date      ", Style::new().fg(DIM)),
            Span::raw(fmt_time(c.time, c.offset_min)),
        ]),
    ];
    if let Some(d) = &app.detail
        && (!d.committer.starts_with(&format!("{} <", c.author)) || d.commit_time != c.time)
    {
        lines.push(Line::from(vec![
            Span::styled("committer ", Style::new().fg(DIM)),
            Span::raw(format!(
                "{} · {}",
                d.committer,
                fmt_time(d.commit_time, d.commit_offset)
            )),
        ]));
    }
    // The commit's own parents: a filtered graph links it to the nearest ones shown, and
    // the hidden ones are dimmed like those not loaded
    let parents: &[git2::Oid] = match &app.detail {
        Some(d) if d.id == c.id => &d.parents,
        _ => &c.parents,
    };
    if !parents.is_empty() {
        let mut spans = vec![Span::styled(
            if parents.len() > 1 {
                "parents   "
            } else {
                "parent    "
            },
            Style::new().fg(DIM),
        )];
        for p in parents {
            let s = p.to_string();
            let loaded = app.snap.index.contains_key(p);
            spans.push(Span::styled(
                s[..8].to_string(),
                Style::new().fg(if loaded { Color::Yellow } else { DIM }),
            ));
            spans.push(Span::raw(" "));
        }
        lines.push(Line::from(spans));
    }
    if let Some(b) = &c.branch {
        lines.push(Line::from(vec![
            Span::styled("branch    ", Style::new().fg(DIM)),
            Span::styled(b.clone(), Style::new().fg(color(c.color))),
        ]));
    }
    if let Some(labels) = app.snap.refs.get(&c.id) {
        let mut spans = vec![Span::styled("refs      ", Style::new().fg(DIM))];
        for l in labels {
            let (t, s) = ref_style(&l.name, l.kind, app.snap.label_color(l).unwrap_or(c.color));
            spans.push(Span::styled(t, s));
            spans.push(Span::raw(" "));
        }
        lines.push(Line::from(spans));
    }
    lines.push(Line::raw(""));
    if let Some(d) = &app.detail {
        for l in d.message.lines() {
            lines.push(Line::raw(l.to_string()));
        }
    }
    lines
}

/// Changed-files list for the selected commit (side pane and diff view).
fn draw_files(f: &mut Frame, app: &mut App, area: Rect, focused: bool) {
    // The search in the list (/ while it has focus); its current match is the selected file
    app.sync_pane_search(Focus::Files);
    let (search, _) = pane_marks(app, Focus::Files);
    let Some(d) = &app.detail else {
        f.render_widget(panel("Files", focused), area);
        return;
    };
    let (adds, dels): (usize, usize) = d
        .files
        .iter()
        .fold((0, 0), |(a, r), x| (a + x.added, r + x.removed));
    // With a, every file of the commit, the ones it changes marked
    let title = if app.all_files {
        format!("All files ({})  +{adds} -{dels}", d.files.len())
    } else {
        format!("Files ({})  +{adds} -{dels}", d.files.len())
    };
    let items: Vec<ListItem> = d
        .files
        .iter()
        .map(|fc| {
            let sc = match fc.status {
                'A' => Color::LightGreen,
                'D' => Color::LightRed,
                'R' | 'C' => Color::LightMagenta,
                _ => Color::LightYellow,
            };
            let mut spans = vec![Span::styled(format!("{} ", fc.status), Style::new().fg(sc))];
            if let Some(old) = &fc.old_path {
                spans.push(Span::styled(format!("{old} → "), Style::new().fg(DIM)));
            }
            spans.push(Span::raw(fc.path.clone()));
            if fc.status != UNCHANGED {
                spans.push(Span::styled(
                    format!(" +{}", fc.added),
                    Style::new().fg(Color::Green),
                ));
                spans.push(Span::styled(
                    format!(" -{}", fc.removed),
                    Style::new().fg(Color::Red),
                ));
            }
            let line = Line::from(spans);
            ListItem::new(match &search {
                Some(m) => highlight_line(line, m),
                None => line,
            })
        })
        .collect();
    let mut block = panel(&title, focused);
    if let Some(title) = pane_search_title(app, Focus::Files) {
        block = block.title(title);
    }
    let list = List::new(items)
        .block(block)
        .highlight_style(Style::new().bg(if focused {
            SELECTED_BG
        } else {
            Color::Rgb(35, 38, 45)
        }))
        .highlight_symbol(if focused { "▶ " } else { "  " });
    // The file shown, or else the one selected
    let selected = app
        .diff
        .as_ref()
        .map_or(app.file_selected, |d| d.file_index);
    let mut state = ListState::default()
        .with_selected(Some(selected))
        .with_offset(app.files_offset);
    let files = d.files.len();
    f.render_stateful_widget(list, area, &mut state);
    app.files_offset = state.offset();
    app.files_area = area;
    let visible = area.height.saturating_sub(2) as usize;
    draw_scroll(f, area, focused, app.files_offset, visible, files);
    app.panes.push(PaneLayout {
        pane: Pane::Files,
        area: area.inner(Margin::new(1, 1)),
        row_offset: app.files_offset,
        col_offset: 0,
    });
}

fn draw_diff(f: &mut Frame, app: &mut App, area: Rect) {
    // The search in the diff or whole file (/ while it has focus)
    app.sync_pane_search(Focus::Diff);
    let (search, current) = pane_marks(app, Focus::Diff);
    let Some(d) = &app.diff else { return };
    let mut title = d.title.clone();
    if let Some(file) = &d.file {
        title.push_str(if file.before {
            "  whole file, before this commit"
        } else if d.unchanged {
            "  whole file, unchanged by this commit"
        } else {
            "  whole file"
        });
        if app.show_changes && !file.note {
            title.push_str(" · changes");
        }
    }
    if d.hscroll > 0 {
        title.push_str(&format!("  ← col {}", d.hscroll + 1));
    }
    let mut block = panel(&title, app.focus == Focus::Diff);
    if let Some(title) = pane_search_title(app, Focus::Diff) {
        block = block.title(title);
    }
    let inner = block.inner(area);
    f.render_widget(block, area);
    app.page = inner.height.max(1) as usize;
    app.diff_area = inner;
    // A whole file's line numbers and change marks stay left of its text
    let gutter = match &d.file {
        Some(file) if !file.note => {
            gutter_width(file.lines.len(), app.line_numbers, app.show_changes)
        }
        _ => 0,
    };
    let [numbers, text] =
        Layout::horizontal([Constraint::Length(gutter as u16), Constraint::Min(1)]).areas(inner);
    app.diff_text = text;
    // The panel width changes with focus; keep the scroll within the new bounds.
    let changes = app.show_changes;
    let max_h = d.width(changes).saturating_sub(text.width as usize);
    let d = match app.diff.as_mut() {
        Some(d) => {
            d.hscroll = d.hscroll.min(max_h);
            &*d
        }
        None => return,
    };
    let height = inner.height as usize;
    let lines: Vec<Line> = match &d.file {
        Some(file) if file.note => file
            .lines
            .iter()
            .map(|l| Line::styled(l.text.clone(), Style::new().fg(DIM)))
            .collect(),
        // With d, the lines the commit removed are among the others, grayed out
        Some(file) => (d.scroll..(d.scroll + height).min(file.rows(changes)))
            .map(|row| match file.row(row, changes) {
                FileRow::Line(i) if changes && file.marks.get(i) == Some(&Mark::Removed) => {
                    Line::styled(file.lines[i].text.clone(), Style::new().fg(GRAYED))
                }
                FileRow::Line(i) => file.lines[i].styled(),
                FileRow::Removed(j) => {
                    Line::styled(file.removed[j].1.text.clone(), Style::new().fg(GRAYED))
                }
            })
            .collect(),
        None => d
            .lines
            .iter()
            .skip(d.scroll)
            .take(height)
            .map(|l| {
                let st = match l.kind {
                    DiffKind::Header => Style::new(),
                    DiffKind::Hunk => Style::new().fg(Color::Cyan),
                    DiffKind::Add => Style::new().fg(Color::LightGreen),
                    DiffKind::Del => Style::new().fg(Color::LightRed),
                    DiffKind::Context => Style::new(),
                };
                Line::styled(l.text.clone(), st)
            })
            .collect(),
    };
    if let Some(file) = d.file.as_ref().filter(|_| gutter > 0) {
        let rows = gutter_lines(file, d.scroll, height, app.line_numbers, changes);
        f.render_widget(Paragraph::new(rows), numbers);
    }
    let (row_offset, col_offset, total) = (d.scroll, d.hscroll, d.rows(changes));
    let lines: Vec<Line> = match &search {
        Some(m) => lines.into_iter().map(|l| highlight_line(l, m)).collect(),
        None => lines,
    };
    // The current match's row, painted first so the text goes on top
    if let Some(row) = current {
        paint_rows(f, text, row_offset, row..row + 1);
    }
    let hscroll = u16::try_from(col_offset).unwrap_or(u16::MAX);
    f.render_widget(Paragraph::new(lines).scroll((0, hscroll)), text);
    draw_scroll(f, area, app.focus == Focus::Diff, row_offset, height, total);
    app.panes.push(PaneLayout {
        pane: Pane::Diff,
        area: text,
        row_offset,
        col_offset,
    });
}

/// Columns left of a whole file: its line numbers (`#`; at least 3 digits, then ` │ `, as
/// in track and monitor), or only the change marks (`d`).
fn gutter_width(lines: usize, numbers: bool, marks: bool) -> usize {
    if numbers {
        lines.max(1).to_string().len().max(3) + 3
    } else if marks {
        2
    } else {
        0
    }
}

/// What is left of rows `scroll..` of a whole file: the line number and `│`, or with `d`
/// what the commit did to the line: `▌` added or changed (green), or removed (red, and
/// without a number for the removed lines shown among the others).
fn gutter_lines(
    file: &FileView,
    scroll: usize,
    height: usize,
    numbers: bool,
    changes: bool,
) -> Vec<Line<'static>> {
    let digits = file.lines.len().max(1).to_string().len().max(3);
    let end = (scroll + height).min(file.rows(changes));
    (scroll..end)
        .map(|row| {
            let (number, mark) = match file.row(row, changes) {
                FileRow::Line(i) if changes => {
                    (Some(i + 1), file.marks.get(i).copied().unwrap_or_default())
                }
                FileRow::Line(i) => (Some(i + 1), Mark::None),
                FileRow::Removed(_) => (None, Mark::Removed),
            };
            let (glyph, color) = match mark {
                Mark::Added => ("▌", GREEN),
                Mark::Removed => ("▌", RED),
                Mark::None if numbers => ("│", DIM),
                Mark::None => (" ", DIM),
            };
            let mut spans = Vec::new();
            if numbers {
                let number = number.map_or(String::new(), |n| n.to_string());
                spans.push(Span::styled(
                    format!("{number:>digits$} "),
                    Style::new().fg(DIM),
                ));
            }
            spans.push(Span::styled(glyph, Style::new().fg(color)));
            Line::from(spans)
        })
        .collect()
}

fn draw_footer(f: &mut Frame, app: &App, area: Rect) {
    let line = if !app.status.is_empty() {
        Line::styled(format!(" {}", app.status), Style::new().fg(YELLOW))
    } else {
        // Same order as track and monitor: movement, search, this pane's own keys, then
        // help. a: all the files, or the changed ones again
        let all = if app.all_files { "changed" } else { "all" };
        let keys: &[(&str, &str)] = if app.whole_file() && app.focus == Focus::Diff {
            &[
                ("j/k", "down/up"),
                ("g/G", "top/bottom"),
                ("/", "search"),
                ("n/N", "next/prev"),
                ("h/l", "left/right"),
                (":", "go to line"),
                ("d", "changes"),
                ("f", "diff"),
                ("z", "zen"),
                // The first to go when the line is short: in half a 252-column window
                // (124 to 127 columns), tab and then # go, keeping h/l and z
                ("#", "numbers"),
                ("tab", "next file"),
                ("?", "help"),
            ]
        } else if app.diff.is_some() && app.focus == Focus::Diff {
            // An open file keeps the focus: no ←/→ panes, as ← and → scroll it like h/l
            &[
                ("j/k", "down/up"),
                ("g/G", "top/bottom"),
                ("/", "search"),
                ("n/N", "next/prev"),
                ("h/l", "left/right"),
                ("f", "whole file"),
                ("z", "zen"),
                ("tab", "next file"),
                ("?", "help"),
            ]
        } else if app.focus == Focus::Commit {
            &[
                ("j/k", "down/up"),
                ("g/G", "top/bottom"),
                ("/", "search"),
                ("n/N", "next/prev"),
                ("&", "filter"),
                ("←/→", "panes"),
                ("?", "help"),
            ]
        } else if app.focus == Focus::Files {
            // In half a 252-column window (124 to 127 columns) ←/→ panes goes
            &[
                ("j/k", "down/up"),
                ("g/G", "top/bottom"),
                ("/", "search"),
                ("n/N", "next/prev"),
                ("enter", "open"),
                ("f", "whole file"),
                ("a", all),
                ("&", "filter"),
                ("b", "branches"),
                ("←/→", "panes"),
                ("?", "help"),
            ]
        } else {
            &[
                ("j/k", "down/up"),
                ("g/G", "top/bottom"),
                ("/", "search"),
                ("n/N", "next/prev"),
                ("&", "filter"),
                ("←/→", "panes"),
                ("enter", "open"),
                ("a", all),
                ("b", "branches"),
                ("?", "help"),
            ]
        };
        footer_hints(keys, area.width)
    };
    f.render_widget(line, area);
}

fn centered(area: Rect, w: u16, h: u16) -> Rect {
    let w = w.min(area.width.saturating_sub(2));
    let h = h.min(area.height.saturating_sub(2));
    Rect::new(
        area.x + (area.width - w) / 2,
        area.y + (area.height - h) / 2,
        w,
        h,
    )
}

fn draw_help(f: &mut Frame, app: &mut App, scroll: u16) {
    // The same sections and wording as track's and monitor's help.
    let rows: &[(&str, &str)] = &[
        ("Navigation", ""),
        ("j/k ↓/↑", "down / up"),
        ("ctrl-d/u", "half page down / up"),
        ("PgDn/PgUp, ctrl-f/b", "page down / up"),
        ("g/G", "top / bottom"),
        ("h/l, ← / →", "left / right 4 columns (diff)"),
        ("H/L", "left / right half a page (diff)"),
        ("home/end", "line start / end (diff)"),
        ("← / →", "previous / next pane: commits, commit, files"),
        ("enter", "open: the files, then a file's diff"),
        ("Search & filter", ""),
        (
            "/",
            "search what the focused pane shows (regex, smart case)",
        ),
        ("", "commits: their message, author, hash and refs"),
        ("n/N", "next / previous match in the pane with focus"),
        ("&", "filter: only commits that change a matching file"),
        (
            "& !pattern",
            "filter: hide commits that change only matching files",
        ),
        ("& enter (empty)", "remove all filters"),
        (
            "esc",
            "hide highlights; in the commits, remove the last filter",
        ),
        ("Commits", ""),
        ("H", "jump to HEAD"),
        ("p/c", "first parent / child"),
        ("m", "merged parent (repeat to cycle)"),
        ("b", "branch, tag & stash picker (regex, smart case)"),
        ("", "tag: lists only the tags"),
        ("a", "file list: all the files at the commit / changed ones"),
        ("y", "copy the commit hash"),
        ("Diff", ""),
        ("tab / shift-tab", "next / previous file"),
        ("f", "the whole file at the commit / back to the diff"),
        ("#", "toggle line numbers (whole file)"),
        (":", "go to line number (whole file)"),
        ("d", "show what the commit changed (whole file)"),
        ("z", "zen: maximize / restore"),
        (
            "esc",
            "hide its search highlights, leave zen, back to the files",
        ),
        ("Input box", ""),
        (
            "←/→ home/end ctrl-a/e",
            "move the cursor (branch picker: ←/→ scroll)",
        ),
        ("ctrl-u / ctrl-w", "delete to start / previous word"),
        ("↑/↓", "history (branch picker: select)"),
        ("PgUp/PgDn, ctrl-b/f", "branch picker: a page up / down"),
        ("enter", "submit"),
        ("esc, ctrl-c", "cancel"),
        ("Mouse", ""),
        ("wheel", "scroll (ctrl: faster)"),
        ("click", "select a commit, file or pane"),
        ("drag", "select text; copied on release"),
        ("shift-drag", "the terminal's own selection"),
        ("General", ""),
        ("r", "refresh (reload the repository)"),
        ("?", "help"),
        ("q, ctrl-c", "quit"),
    ];
    let lines: Vec<Line> = rows
        .iter()
        .map(|(k, v)| {
            if v.is_empty() {
                Line::styled(format!(" {k}"), Style::new().fg(ACCENT))
            } else {
                Line::from(vec![
                    Span::styled(format!("   {k:<24}"), Style::new().fg(YELLOW)),
                    Span::raw(*v),
                ])
            }
        })
        .collect();
    // The same help window as track and monitor.
    let area = centered(f.area(), 88, lines.len() as u16 + 2);
    let max = (lines.len() as u16).saturating_sub(area.height.saturating_sub(2));
    app.help_max = max;
    let title = if max > 0 {
        "Help — j/k scroll, any other key closes"
    } else {
        "Help — any key to close"
    };
    clear_popup(f, area);
    f.render_widget(
        Paragraph::new(lines)
            .scroll((scroll.min(max), 0))
            .block(panel(title, true)),
        area,
    );
}

/// Footer key hints, the same in track, monitor, git-graph and claude-sessions: movement,
/// search, the tool's own keys, then `? help` last. `esc` (back) and `q` (quit) aren't
/// listed: every screen has them, and `?` lists them. When the line is too narrow, the
/// hints before `? help` are dropped from the end backwards (the tool's own keys first),
/// so help stays visible as long as it fits.
fn footer_hints(keys: &[(&str, &str)], width: u16) -> Line<'static> {
    let hint_width = |(k, v): &(&str, &str)| Line::raw(*k).width() + Line::raw(*v).width() + 3;
    // A leading space and two between hints: no trailing spaces needed
    let needed =
        |keys: &[(&str, &str)]| keys.iter().map(hint_width).sum::<usize>().saturating_sub(1);
    let mut keys = keys.to_vec();
    // ? help, last, goes last
    let last = usize::from(keys.last().is_some_and(|(k, _)| *k == "?"));
    while keys.len() > last && needed(&keys) > width as usize {
        keys.remove(keys.len() - last - 1);
    }
    // Too narrow even for that: help goes too (never half a hint)
    while !keys.is_empty() && needed(&keys) > width as usize {
        keys.remove(0);
    }
    let mut spans = vec![Span::raw(" ")];
    for (k, v) in keys {
        spans.push(Span::styled(k.to_string(), Style::new().fg(ACCENT)));
        spans.push(Span::styled(format!(" {v}  "), Style::new().fg(DIM)));
    }
    Line::from(spans)
}

/// A scrollbar on the right border of a panel, the same in track, monitor and
/// git-graph. It takes the border's color (cyan when the panel is focused) and
/// is drawn only when the content doesn't fit.
fn draw_scroll(
    f: &mut Frame,
    panel: Rect,
    focused: bool,
    offset: usize,
    visible: usize,
    total: usize,
) {
    if total <= visible || panel.height < 3 {
        return;
    }
    let style = Style::new().fg(if focused { ACCENT } else { DIM });
    let mut state = ScrollbarState::new(total - visible)
        .position(offset)
        .viewport_content_length(visible);
    f.render_stateful_widget(
        Scrollbar::new(ScrollbarOrientation::VerticalRight)
            .begin_symbol(None)
            .end_symbol(None)
            .thumb_style(style)
            .track_style(style),
        panel.inner(Margin {
            vertical: 1,
            horizontal: 0,
        }),
        &mut state,
    );
}

/// Branch, tag & stash picker: the shared input box with the list below it.
/// Returns how many rows its list shows, and how far it can scroll sideways.
fn draw_branches(f: &mut Frame, app: &App, selected: usize) -> (usize, usize) {
    let filter = app.editor.text();
    let idx = branch_matches(&app.snap, filter);
    let info = Span::styled(
        format!("{}/{}", idx.len(), app.snap.branches.len()),
        Style::new().fg(DIM),
    );
    let input = draw_input(
        f,
        PICKER_WIDTH,
        "Branches",
        "\u{e725}",
        &app.editor,
        Some(info),
        &[
            ("↑/↓", "select"),
            ("←/→", "scroll"),
            ("PgUp/PgDn", "page"),
            ("enter", "jump"),
            ("esc", "cancel"),
        ],
    );
    let Some(input) = input else { return (0, 0) };
    let full = f.area();
    let height = (idx.len() as u16 + 2)
        .clamp(3, PICKER_ROWS + 2)
        .min(full.bottom().saturating_sub(input.bottom()));
    if height < 3 {
        return (0, 0);
    }
    let area = Rect {
        y: input.bottom(),
        height,
        ..input
    };
    let search = Matcher::new(filter, false);
    // Colors from the whole history: the file filter may hide a ref's commit
    let full = app.full();
    let lines: Vec<Line> = idx
        .iter()
        .map(|&i| {
            let b = &app.snap.branches[i];
            let lane_color = full
                .index
                .get(&b.target)
                .map(|&i| full.commits[i].color)
                .unwrap_or(0);
            let (t, s) = ref_style(
                &b.label.name,
                b.label.kind,
                app.snap.label_color(&b.label).unwrap_or(lane_color),
            );
            let mut spans = label_spans(&t, &b.label, s, search.as_ref());
            spans.push(Span::styled(
                format!("  {}", &b.target.to_string()[..8]),
                Style::new().fg(DIM),
            ));
            Line::from(spans)
        })
        .collect();
    // Sideways (←/→) as far as the longest row needs, inside the borders and the ▶
    let shown = (area.width as usize).saturating_sub(4);
    let hmax = lines
        .iter()
        .map(|l| l.width())
        .max()
        .unwrap_or(0)
        .saturating_sub(shown);
    let hscroll = app.picker_hscroll.min(hmax);
    let items: Vec<ListItem> = lines
        .into_iter()
        .map(|l| ListItem::new(skip_columns(l, hscroll)))
        .collect();
    let mut block = Block::new()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::new().fg(DIM));
    if hscroll > 0 {
        block = block.title(
            Line::styled(format!(" ← col {} ", hscroll + 1), Style::new().fg(DIM)).right_aligned(),
        );
    }
    let list = List::new(items)
        .block(block)
        .highlight_style(Style::new().bg(SELECTED_BG))
        .highlight_symbol("▶ ");
    let mut state =
        ListState::default().with_selected(if idx.is_empty() { None } else { Some(selected) });
    clear_popup(f, area);
    f.render_stateful_widget(list, area, &mut state);
    (height as usize - 2, hmax)
}

/// `line` without its first `cols` columns, scrolled sideways; a double-width character
/// cut in half leaves a space.
fn skip_columns(line: Line<'static>, cols: usize) -> Line<'static> {
    let mut left = cols;
    let spans: Vec<Span<'static>> = line
        .spans
        .into_iter()
        .map(|span| {
            if left == 0 {
                return span;
            }
            let mut text = String::new();
            for g in span.content.graphemes(true) {
                let w = g.width();
                if left == 0 {
                    text.push_str(g);
                } else if w > left {
                    text.push_str(&" ".repeat(w - left));
                    left = 0;
                } else {
                    left -= w;
                }
            }
            Span::styled(text, span.style)
        })
        .collect();
    Line::from(spans)
}

/// The search box, the same as in track and monitor.
fn draw_search(f: &mut Frame, app: &App) {
    // The matches in the pane it searches
    let found = match app.search_pane {
        Focus::Graph => app.matches.len(),
        pane => app.pane_search(pane).map_or(0, |s| s.rows.len()),
    };
    let info = (!app.editor.text().is_empty()).then(|| match found {
        0 => Span::styled("no match", Style::new().fg(RED)),
        1 => Span::styled("1 match", Style::new().fg(DIM)),
        n => Span::styled(format!("{n} matches"), Style::new().fg(DIM)),
    });
    draw_input(
        f,
        INPUT_WIDTH,
        "Search",
        "\u{f002}",
        &app.editor,
        info,
        &[("enter", "search"), ("↑/↓", "history"), ("esc", "cancel")],
    );
}

/// The go-to-line box of the whole-file view, the same as track's and monitor's.
fn draw_goto(f: &mut Frame, app: &App) {
    draw_input(
        f,
        INPUT_WIDTH,
        "Go to line",
        "#",
        &app.editor,
        None,
        &[("enter", "jump"), ("esc", "cancel")],
    );
}

/// The file filter box: the shared input box, showing how far the scan of changed
/// files has got.
fn draw_filter(f: &mut Frame, app: &App) {
    let (done, total) = app.scan_progress();
    let info = (done < total).then(|| {
        Span::styled(
            format!("scanning {}%", percent(done, total)),
            Style::new().fg(DIM),
        )
    });
    draw_input(
        f,
        INPUT_WIDTH,
        "Filter by file",
        "\u{f0b0}",
        &app.editor,
        info,
        &[
            ("enter", "add"),
            ("!pat", "exclude"),
            ("empty", "clear all"),
            ("esc", "cancel"),
        ],
    );
}

/// The file filters and how many commits they leave, for the Commits title (like
/// track's filters in its Log title).
fn filter_title(app: &App) -> Vec<Span<'static>> {
    if app.filters.is_empty() {
        return Vec::new();
    }
    let labels: Vec<String> = app.filters.iter().map(Matcher::label).collect();
    let count = if app.filter_pending {
        let (done, total) = app.scan_progress();
        format!("scanning files {}%", percent(done, total))
    } else {
        format!(
            "{} of {} commits",
            app.snap.commits.len(),
            app.full().commits.len()
        )
    };
    vec![
        Span::styled(
            format!("  files: {}", labels.join(" & ")),
            Style::new().fg(MAGENTA),
        ),
        Span::styled(format!("  {count}"), Style::new().fg(DIM)),
    ]
}

fn percent(done: usize, total: usize) -> usize {
    (done * 100).checked_div(total).unwrap_or(100)
}

/// The search and the current match for the Commits title; dimmed while the
/// highlights are hidden.
fn search_title(app: &App) -> Option<Line<'static>> {
    let search = app
        .search
        .as_ref()
        .filter(|_| !matches!(app.mode, Mode::Search))?;
    let count = match (app.match_position(), app.matches.len()) {
        _ if app.search_hidden => "hidden".to_string(),
        (_, 0) => "no match".to_string(),
        (Some(i), n) => format!("{}/{n}", i + 1),
        (None, 1) => "1 match".to_string(),
        (None, n) => format!("{n} matches"),
    };
    let style = if app.search_hidden { DIM } else { YELLOW };
    Some(
        Line::from(vec![
            Span::styled(format!(" /{}", search.label()), Style::new().fg(style)),
            Span::styled(format!("  {count} "), Style::new().fg(DIM)),
        ])
        .right_aligned(),
    )
}

/// A one-line input box at most `max_width` wide: rounded border, centered title, icon,
/// block cursor, optional info on the right and key hints in the bottom border.
fn draw_input(
    f: &mut Frame,
    max_width: u16,
    title: &str,
    icon: &str,
    editor: &LineEditor,
    info: Option<Span<'static>>,
    hints: &[(&str, &str)],
) -> Option<Rect> {
    let full = f.area();
    let width = full.width.saturating_sub(4).min(max_width);
    if width < 10 || full.height < 3 {
        return None;
    }
    let area = Rect {
        x: full.x + (full.width - width) / 2,
        y: full.y + 2.min(full.height - 3),
        width,
        height: 3,
    };
    let mut hint_spans = vec![Span::raw(" ")];
    for (i, (k, v)) in hints.iter().enumerate() {
        if i > 0 {
            hint_spans.push(Span::styled(" · ", Style::new().fg(DIM)));
        }
        hint_spans.push(Span::styled(k.to_string(), Style::new().fg(ACCENT)));
        hint_spans.push(Span::styled(format!(" {v}"), Style::new().fg(DIM)));
    }
    hint_spans.push(Span::raw(" "));
    let block = Block::new()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::new().fg(ACCENT))
        .title(Line::styled(format!(" {title} "), Style::new().fg(ACCENT)).centered())
        .title_bottom(Line::from(hint_spans).centered());
    let inner = block.inner(area);
    clear_popup(f, area);
    f.render_widget(block, area);

    let info_width = info.as_ref().map_or(0, |s| s.width() as u16 + 1);
    let [input, info_area] =
        Layout::horizontal([Constraint::Min(1), Constraint::Length(info_width)]).areas(inner);
    // Keep the cursor in view: drop characters from the start of long input
    let room = (input.width as usize).saturating_sub(4);
    let (mut before, after) = editor.text().split_at(editor.cursor());
    while Line::raw(before).width() > room {
        let mut chars = before.chars();
        chars.next();
        before = chars.as_str();
    }
    let mut after_chars = after.chars();
    let spans = vec![
        Span::styled(format!(" {icon} "), Style::new().fg(ACCENT)),
        Span::raw(before.to_string()),
        match after_chars.next() {
            Some(c) => Span::styled(c.to_string(), Style::new().reversed()),
            None => Span::styled("█", Style::new().fg(ACCENT)),
        },
        Span::raw(after_chars.as_str().to_string()),
    ];
    f.render_widget(Line::from(spans), input);
    if let Some(info) = info {
        f.render_widget(Line::from(info).right_aligned(), info_area);
    }
    Some(area)
}

/// Ref `r`'s label from `ref_style` as spans, with the matches of the picker's filter
/// `search` highlighted where it matched: in the name, or in a tag's `tag: v1.0` (`tag:`).
/// Either ends the label, just before its closing `]` or `>`.
fn label_spans(
    label: &str,
    r: &RefLabel,
    style: Style,
    search: Option<&Matcher>,
) -> Vec<Span<'static>> {
    let text = match search {
        Some(m) if r.kind == RefKind::Tag && !m.is_match(&r.name) => tag_text(&r.name),
        _ => r.name.clone(),
    };
    let end = label.len().saturating_sub(1);
    let start = end.saturating_sub(text.len());
    if label.get(start..end) != Some(text.as_str()) {
        return vec![Span::styled(label.to_string(), style)];
    }
    let mut spans = vec![Span::styled(label[..start].to_string(), style)];
    spans.extend(highlight(&text, search, style));
    spans.push(Span::styled(label[end..].to_string(), style));
    spans
}

/// Split `text` into spans, emphasizing the matches of `search`.
fn highlight(text: &str, search: Option<&Matcher>, base: Style) -> Vec<Span<'static>> {
    let Some(search) = search else {
        return vec![Span::styled(text.to_string(), base)];
    };
    let mut spans = Vec::new();
    let mut pos = 0;
    for r in search.find_ranges(text) {
        spans.push(Span::styled(text[pos..r.start].to_string(), base));
        spans.push(Span::styled(
            text[r.clone()].to_string(),
            Style::new().fg(Color::Black).bg(Color::Yellow),
        ));
        pos = r.end;
    }
    spans.push(Span::styled(text[pos..].to_string(), base));
    spans
}

/// Highlights every match of `matcher` in `line`, keeping its colors (bat's in whole
/// files), like track's search highlights. Matching runs on the line's whole text, so a
/// match may cross colors.
fn highlight_line(line: Line<'static>, matcher: &Matcher) -> Line<'static> {
    let plain: String = line.spans.iter().map(|s| s.content.as_ref()).collect();
    let ranges = matcher.find_ranges(&plain);
    if ranges.is_empty() {
        return line;
    }
    let found = Style::new().fg(Color::Black).bg(Color::Yellow);
    let mut spans = Vec::with_capacity(line.spans.len() + ranges.len() * 2);
    let mut range = 0;
    let mut span_start = 0;
    for span in &line.spans {
        let text = span.content.as_ref();
        let span_end = span_start + text.len();
        let mut pos = span_start;
        while pos < span_end {
            while range < ranges.len() && ranges[range].end <= pos {
                range += 1;
            }
            let (end, lit) = match ranges.get(range) {
                Some(r) if r.start <= pos => (r.end.min(span_end), true),
                Some(r) => (r.start.min(span_end), false),
                None => (span_end, false),
            };
            let style = if lit {
                span.style.patch(found)
            } else {
                span.style
            };
            spans.push(Span::styled(
                text[pos - span_start..end - span_start].to_string(),
                style,
            ));
            pos = end;
        }
        span_start = span_end;
    }
    Line::from(spans).style(line.style)
}

/// The first row of each of `lines` once wrapped to `width` columns, and how many rows
/// it takes (an empty line takes one).
pub fn wrapped_rows(lines: &[Line<'static>], width: u16) -> Vec<(usize, usize)> {
    let mut at = 0;
    lines
        .iter()
        .map(|l| {
            let rows = Paragraph::new(l.clone())
                .wrap(Wrap { trim: false })
                .line_count(width.max(1))
                .max(1);
            let row = (at, rows);
            at += rows;
            row
        })
        .collect()
}

/// The search of a pane beside the commit list, for the right of its title: like the
/// commit list's (see [`search_title`]), while its search box isn't open.
fn pane_search_title(app: &App, pane: Focus) -> Option<Line<'static>> {
    if matches!(app.mode, Mode::Search) && app.search_pane == pane {
        return None;
    }
    let search = app.pane_search(pane)?;
    let count = match (app.pane_cursor(pane), search.rows.len()) {
        _ if search.hidden => "hidden".to_string(),
        (_, 0) => "no match".to_string(),
        (Some(i), n) => format!("{}/{n}", i + 1),
        (None, 1) => "1 match".to_string(),
        (None, n) => format!("{n} matches"),
    };
    let style = if search.hidden { DIM } else { YELLOW };
    Some(
        Line::from(vec![
            Span::styled(
                format!(" /{}", search.matcher.label()),
                Style::new().fg(style),
            ),
            Span::styled(format!("  {count} "), Style::new().fg(DIM)),
        ])
        .right_aligned(),
    )
}

/// The rows of `pane`'s text that its search highlights (none once esc hid it), and the
/// current match's row.
fn pane_marks(app: &App, pane: Focus) -> (Option<Matcher>, Option<usize>) {
    match app.pane_search(pane).filter(|s| !s.hidden) {
        Some(s) => (
            Some(s.matcher.clone()),
            app.pane_cursor(pane).and_then(|i| s.rows.get(i).copied()),
        ),
        None => (None, None),
    }
}

/// Paints `rows` (rows of a pane's text, scrolled by `scroll`) across `area`, the pane's
/// inside: the current search match, like the commit list's selected commit.
fn paint_rows(f: &mut Frame, area: Rect, scroll: usize, rows: std::ops::Range<usize>) {
    for row in rows {
        if row < scroll || row >= scroll + area.height as usize {
            continue;
        }
        let y = area.y + (row - scroll) as u16;
        f.buffer_mut().set_style(
            Rect::new(area.x, y, area.width, 1),
            Style::new().bg(SELECTED_BG),
        );
    }
}

fn short_path(p: &str) -> String {
    match std::env::var("HOME") {
        Ok(home) if !home.is_empty() && p.starts_with(&home) => format!("~{}", &p[home.len()..]),
        _ => p.to_string(),
    }
    .rsplit('/')
    .take(2)
    .collect::<Vec<_>>()
    .into_iter()
    .rev()
    .collect::<Vec<_>>()
    .join("/")
}

/// Display width of `s`, per grapheme cluster as ratatui draws it.
fn text_width(s: &str) -> usize {
    s.graphemes(true).map(UnicodeWidthStr::width).sum()
}

/// The header line, the same in track, monitor and git-graph: the tool's name, then
/// `source` (cut short with "…" when space runs out), then `status`, and `right` at the
/// right edge when everything fits.
fn header(
    name: &str,
    source: &str,
    status: Vec<Span<'static>>,
    right: String,
    width: u16,
) -> Line<'static> {
    let width = width as usize;
    let badge = format!(" {name} ");
    let fixed = badge.width() + 1 + status.iter().map(Span::width).sum::<usize>();
    let mut spans = vec![
        Span::styled(badge, Style::new().bg(ACCENT).fg(Color::Black)),
        Span::raw(" "),
        Span::raw(fit(source, width.saturating_sub(fixed))),
    ];
    spans.extend(status);
    let used: usize = spans.iter().map(Span::width).sum();
    let right_width = right.width();
    if used + 1 + right_width <= width {
        spans.push(Span::raw(" ".repeat(width - used - right_width)));
        spans.push(Span::styled(right, Style::new().fg(DIM)));
    }
    Line::from(spans)
}

/// `text` cut to at most `width` display columns, ending in "…" when it was cut. Widths
/// are measured per grapheme cluster, the way ratatui draws them. The same in track,
/// monitor and git-graph.
fn fit(text: &str, width: usize) -> String {
    let total: usize = text.graphemes(true).map(UnicodeWidthStr::width).sum();
    if total <= width {
        return text.to_string();
    }
    let mut out = String::new();
    let mut used = 0;
    for g in text.graphemes(true) {
        let w = g.width();
        if used + w + 1 > width {
            break;
        }
        out.push_str(g);
        used += w;
    }
    if width > 0 {
        out.push('…');
    }
    out
}

/// Clears `area` for a popup (search box, help, picker). A double-width character (CJK)
/// half under the popup's left edge is replaced by a space: a terminal can't show half
/// of it, and ratatui would print it whole, over the popup's left border. The same in
/// track, monitor and git-graph.
fn clear_popup(f: &mut Frame, area: Rect) {
    f.render_widget(Clear, area);
    let buf = f.buffer_mut();
    if area.x > buf.area.x {
        for y in area.top()..area.bottom() {
            let cell = &mut buf[(area.x - 1, y)];
            if cell.symbol().width() > 1 {
                cell.set_symbol(" ");
            }
        }
    }
}

fn relative(secs: i64) -> String {
    let s = secs.max(0);
    match s {
        0..60 => "now".into(),
        60..3600 => format!("{}m ago", s / 60),
        3600..86400 => format!("{}h ago", s / 3600),
        86400..2_592_000 => format!("{}d ago", s / 86400),
        2_592_000..31_536_000 => format!("{}mo ago", s / 2_592_000),
        _ => format!("{}y ago", s / 31_536_000),
    }
}

fn fmt_time(secs: i64, offset_min: i32) -> String {
    let tz =
        FixedOffset::east_opt(offset_min * 60).unwrap_or_else(|| FixedOffset::east_opt(0).unwrap());
    match tz.timestamp_opt(secs, 0).single() {
        Some(t) => {
            let local: DateTime<Local> = t.with_timezone(&Local);
            format!(
                "{} ({})",
                t.format("%Y-%m-%d %H:%M %:z"),
                local.format("%a")
            )
        }
        None => secs.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;

    #[test]
    fn a_narrow_footer_drops_the_tools_own_keys_before_help() {
        // The keys a footer shows at a width
        let shown = |keys: &[(&str, &str)], width: u16| -> Vec<String> {
            let line = footer_hints(keys, width);
            line.spans
                .iter()
                .skip(1)
                .step_by(2)
                .map(|s| s.content.to_string())
                .collect()
        };
        // git-graph's whole file, 143 columns wide
        let whole = [
            ("j/k", "down/up"),
            ("g/G", "top/bottom"),
            ("/", "search"),
            ("n/N", "next/prev"),
            ("h/l", "left/right"),
            (":", "go to line"),
            ("d", "changes"),
            ("f", "diff"),
            ("z", "zen"),
            ("#", "numbers"),
            ("tab", "next file"),
            ("?", "help"),
        ];
        assert_eq!(shown(&whole, 143).len(), whole.len());
        // Half a 252-column window: the tool's own keys go first, from the end
        for width in [124, 127] {
            let keys = ["j/k", "g/G", "/", "n/N", "h/l", ":", "d", "f", "z", "?"];
            assert_eq!(shown(&whole, width), keys);
        }
        // Then search and movement; help last, as long as it fits
        assert_eq!(shown(&whole, 60), ["j/k", "g/G", "/", "?"]);
        assert_eq!(shown(&whole, 20), ["j/k", "?"]);
        assert_eq!(shown(&whole, 19), ["?"]);
        assert_eq!(shown(&whole, 7), ["?"]);
        assert!(shown(&whole, 6).is_empty());
        // Without help, the last keys go first
        let plain = [
            ("j/k", "down/up"),
            ("g/G", "top/bottom"),
            ("/", "search"),
            ("n/N", "next/prev"),
            ("&", "filter"),
            ("w", "wrap"),
        ];
        assert_eq!(shown(&plain, 60), ["j/k", "g/G", "/", "n/N"]);
    }

    #[test]
    fn picker_highlights_its_filter_where_it_matched() {
        let style = Style::new().fg(Color::Blue);
        // Ref `name` of `kind` as the picker shows it: runs of highlighted and plain text
        let spans = |name: &str, kind: RefKind, pattern: &str| -> Vec<(String, bool)> {
            let (label, _) = ref_style(name, kind, 0);
            let r = RefLabel {
                name: name.into(),
                kind,
            };
            let search = Matcher::new(pattern, false);
            let mut runs: Vec<(String, bool)> = Vec::new();
            for s in label_spans(&label, &r, style, search.as_ref()) {
                let lit = s.style.bg == Some(Color::Yellow);
                match runs.last_mut() {
                    Some((text, l)) if *l == lit => text.push_str(&s.content),
                    _ => runs.push((s.content.to_string(), lit)),
                }
            }
            runs
        };
        let runs = |xs: &[(&str, bool)]| -> Vec<(String, bool)> {
            xs.iter().map(|&(t, lit)| (t.to_string(), lit)).collect()
        };
        assert_eq!(
            spans("main", RefKind::Head, "a"),
            runs(&[("[HEAD → m", false), ("a", true), ("in]", false)])
        );
        // Anchored to the name, not to the label around it
        assert_eq!(
            spans("v1.0", RefKind::Tag, "^v1"),
            runs(&[("<tag: ", false), ("v1", true), (".0>", false)])
        );
        // A tag found as its label reads (tag:) is lit there
        assert_eq!(
            spans("v1.0", RefKind::Tag, "^tag: v1"),
            runs(&[("<", false), ("tag: v1", true), (".0>", false)])
        );
    }

    #[test]
    fn popup_over_cjk_keeps_its_left_border() {
        let mut term = Terminal::new(TestBackend::new(12, 3)).unwrap();
        term.draw(|f| {
            // Double-width characters at columns 0, 2, 4, …
            f.render_widget(Line::raw("中文中文中文"), f.area());
            // The popup's left edge (column 3) covers the right half of 文 (2–3)
            let area = Rect::new(3, 0, 5, 3);
            clear_popup(f, area);
            f.render_widget(Block::bordered(), area);
        })
        .unwrap();
        // What the terminal shows: the half-covered character is gone, the border is drawn
        let shown = term.backend().buffer();
        assert_eq!(shown[(0, 0)].symbol(), "中");
        assert_eq!(shown[(2, 0)].symbol(), " ");
        assert_eq!(shown[(3, 0)].symbol(), "┌");
        assert_eq!(shown[(3, 1)].symbol(), "│");
    }

    #[test]
    fn the_loading_screen_draws_at_any_size() {
        for (w, h) in [
            (1, 1),
            (2, 3),
            (10, 4),
            (40, 6),
            (119, 30),
            (120, 30),
            (200, 50),
        ] {
            let mut term = Terminal::new(TestBackend::new(w, h)).unwrap();
            term.draw(|f| draw_loading(f, "/nowhere/repo")).unwrap();
        }
        let mut term = Terminal::new(TestBackend::new(130, 20)).unwrap();
        term.draw(|f| draw_loading(f, "/nowhere/repo")).unwrap();
        let buf = term.backend().buffer();
        let rows: Vec<String> = (0..20)
            .map(|y| (0..130).map(|x| buf[(x, y)].symbol()).collect())
            .collect();
        assert!(rows[0].contains("git-graph") && rows[0].contains("nowhere/repo"));
        assert!(rows[1].starts_with("╭ Commits"));
        assert!(rows[2].contains("reading the history…"));
        // No keys listed: only q and ctrl-c work yet
        assert!(rows[19].trim().is_empty());
    }
}
