use std::path::{Path, PathBuf};
use std::sync::mpsc::{Receiver, TryRecvError};
use std::time::{Duration, Instant};

use anyhow::Result;
use git2::{Oid, Repository};
use ratatui::crossterm::event::{
    KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
};
use ratatui::layout::Rect;

use crate::filter::PathIndex;
use crate::highlight::{self, SourceLine};
use crate::input::{LineEditor, push_history};
use crate::matcher::Matcher;
use crate::repo::{
    self, CommitDetail, DiffLine, FileAt, FileChange, FileContent, LoadOptions, Mark, RefKind,
    Snapshot,
};
use crate::selection::{Pane, PaneLayout, Selection};

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Focus {
    Graph,
    /// Commit details (scrollable).
    Commit,
    Files,
    /// The diff panel (shown in place of the commit graph).
    Diff,
}

/// Columns moved per h/l (or ←/→) in the diff view.
const HSTEP: usize = 4;

pub enum Mode {
    Normal,
    /// The search box is open; what is typed is in `App::editor`.
    Search,
    /// The file filter box (`&`) is open; what is typed is in `App::editor`.
    Filter,
    /// The go-to-line box (`:` in the whole-file view); what is typed is in `App::editor`.
    Goto,
    /// Branch picker; the filter is typed into `App::editor`.
    Branches {
        selected: usize,
    },
    Confirm {
        prompt: String,
        action: Pending,
    },
    /// Help overlay, scrolled down by `scroll` lines.
    Help {
        scroll: u16,
    },
}

pub enum Pending {
    Checkout { id: Oid, branch: Option<String> },
}

pub struct DiffView {
    pub title: String,
    pub lines: Vec<DiffLine>,
    /// Scroll position of what is shown: the diff, or the whole file.
    pub scroll: usize,
    /// Horizontal scroll (columns).
    pub hscroll: usize,
    /// Width of the longest diff line, to bound horizontal scrolling.
    pub max_width: usize,
    pub file_index: Option<usize>,
    /// The file as of the commit, shown whole instead of the diff (`f`).
    pub file: Option<FileView>,
}

impl DiffView {
    /// Rows of what is shown: the diff, or the whole file (with the lines the commit
    /// removed when `changes` is on: `d`).
    pub fn rows(&self, changes: bool) -> usize {
        self.file
            .as_ref()
            .map_or(self.lines.len(), |f| f.rows(changes))
    }

    /// Width of the widest row shown.
    pub fn width(&self, changes: bool) -> usize {
        self.file.as_ref().map_or(self.max_width, |f| {
            if changes {
                f.max_width.max(f.removed_width)
            } else {
                f.max_width
            }
        })
    }
}

/// A file shown whole (`f`): its lines as of the commit, colored by bat when it is
/// installed, and what the commit did to them.
pub struct FileView {
    pub lines: Vec<SourceLine>,
    /// What the commit did to each line (`d` shows it).
    pub marks: Vec<Mark>,
    /// The lines the commit removed, in order, each with the index of the line it came
    /// before (`lines.len()` at the end); `d` shows them among the others.
    pub removed: Vec<(usize, SourceLine)>,
    /// Width of the longest line, to bound horizontal scrolling.
    pub max_width: usize,
    /// Width of the longest removed line.
    pub removed_width: usize,
    /// The commit deletes the file: it is shown as it was before.
    pub before: bool,
    /// Not text (a binary file, a submodule, a very large file): `lines` says why.
    pub note: bool,
    /// The colored lines from bat, while it is still working.
    coloring: Option<Receiver<Vec<SourceLine>>>,
    /// The lines before the commit colored by bat, while it is still working: with the
    /// index there of each removed line, to color those.
    removed_coloring: Option<(Receiver<Vec<SourceLine>>, Vec<usize>)>,
    /// bat has colored the lines, and the removed lines (until then they are red with `d`).
    pub colored: bool,
    pub removed_colored: bool,
}

/// What a row of a whole file shows.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FileRow {
    /// A line of the file (from 0).
    Line(usize),
    /// A line the commit removed (an index in `removed`), shown with `d`.
    Removed(usize),
}

impl FileView {
    /// How many rows the file has: its lines, and with `changes` (`d`) the removed ones.
    pub fn rows(&self, changes: bool) -> usize {
        self.lines.len() + if changes { self.removed.len() } else { 0 }
    }

    /// What row `row` shows: a line, or with `changes` a removed line, which comes
    /// right above the line it came before.
    pub fn row(&self, row: usize, changes: bool) -> FileRow {
        if !changes {
            return FileRow::Line(row);
        }
        let above = self.removed_above(row);
        match self.removed.get(above) {
            Some(&(at, _)) if above + at == row => FileRow::Removed(above),
            _ => FileRow::Line(row - above),
        }
    }

    /// The row line `i` is on.
    pub fn row_of_line(&self, i: usize, changes: bool) -> usize {
        if !changes {
            return i;
        }
        i + self.removed.partition_point(|&(at, _)| at <= i)
    }

    /// The line on row `row`; for a removed line, the line it came before (the last
    /// line at the end of the file).
    pub fn line_of_row(&self, row: usize, changes: bool) -> usize {
        match self.row(row, changes) {
            FileRow::Line(i) => i,
            FileRow::Removed(j) => self.removed[j].0.min(self.lines.len().saturating_sub(1)),
        }
    }

    /// How many removed lines are on the rows above `row`.
    fn removed_above(&self, row: usize) -> usize {
        // Removed line j is on row j + (the index of the line it came before), and those
        // rows grow with j
        let (mut low, mut high) = (0, self.removed.len());
        while low < high {
            let mid = (low + high) / 2;
            if mid + self.removed[mid].0 < row {
                low = mid + 1;
            } else {
                high = mid;
            }
        }
        low
    }

    /// The text on row `row`, without line numbers.
    pub fn row_text(&self, row: usize, changes: bool) -> Option<&str> {
        match self.row(row, changes) {
            FileRow::Line(i) => self.lines.get(i).map(|l| l.text.as_str()),
            FileRow::Removed(j) => self.removed.get(j).map(|(_, l)| l.text.as_str()),
        }
    }
}

pub struct App {
    pub repo: Repository,
    pub opts: LoadOptions,
    pub snap: Snapshot,
    pub selected: usize,
    pub offset: usize,
    pub focus: Focus,
    pub mode: Mode,
    pub detail: Option<CommitDetail>,
    pub file_selected: usize,
    pub diff: Option<DiffView>,
    /// The active search and the commits it matches, in graph order.
    pub search: Option<Matcher>,
    pub matches: Vec<usize>,
    /// Esc hides the search highlights (like vim's :noh); n / N show them again.
    pub search_hidden: bool,
    /// What is typed in the search box, and earlier searches.
    pub editor: LineEditor,
    search_history: Vec<String>,
    /// State when the search box opened, restored on cancel.
    search_origin: Option<SearchOrigin>,
    /// File filters (`&`): only commits that change a file passing all of them are
    /// shown (see `filter`).
    pub filters: Vec<Matcher>,
    filter_history: Vec<String>,
    /// The filters changed: show their history once every commit is scanned.
    pub filter_pending: bool,
    /// Changed paths of the commits scanned so far. A commit never changes, so a
    /// reload keeps them.
    paths: PathIndex,
    /// The next commit of the whole history to scan.
    scan_next: usize,
    /// The whole history while filters hide part of it (`snap` is then what they show).
    unfiltered: Option<Snapshot>,
    /// For each commit of `unfiltered`: the nearest commit shown at or below it on its
    /// first-parent line, as an index into `snap`.
    nearest: Vec<Option<usize>>,
    pub status: String,
    pub quit: bool,
    /// Height of the graph list in rows, updated on draw.
    pub page: usize,
    /// Top of the graph list area on screen (for mouse clicks).
    /// Cycle state for `m`: (merge commit, parent index last visited,
    /// commit selected after that jump).
    merge_cycle: Option<(Oid, usize, Oid)>,
    /// Where the file list was last drawn, and its scroll offset (for mouse clicks).
    pub files_area: Rect,
    pub files_offset: usize,
    /// Where the diff panel was last drawn (inner text area).
    pub diff_area: Rect,
    /// Diff fills the whole area, hiding commit details and files (toggle: z).
    pub diff_maximized: bool,
    /// Where the diff panel's text was drawn (right of the line numbers of a whole file).
    pub diff_text: Rect,
    /// Line numbers in the whole-file view (#), as in track and monitor; on at first.
    pub line_numbers: bool,
    /// What the commit changed, in the whole-file view (d), like monitor's differences:
    /// the lines it removed among the others, and marks on the lines it added or
    /// changed; off at first.
    pub show_changes: bool,
    /// bat, which colors files shown whole; without it they are uncolored.
    pub bat: Option<PathBuf>,
    /// Whether the footer has said that colors need bat.
    bat_hinted: bool,
    /// Scroll offset of the commit details pane, and where it was drawn.
    pub commit_scroll: u16,
    /// Largest useful `commit_scroll`, from the last draw.
    pub commit_max: u16,
    pub commit_area: Rect,
    /// Clear and redraw the whole screen before the next frame (r: refresh).
    pub redraw: bool,
    /// How far the help can scroll (set when it is drawn).
    pub help_max: u16,
    /// Where each pane's text was drawn last frame (for mouse selection).
    pub panes: Vec<PaneLayout>,
    /// Text being selected with the mouse.
    pub selection: Option<Selection>,
}

impl App {
    pub fn new(repo: Repository, opts: LoadOptions) -> Result<Self> {
        let snap = repo::load(&repo, &opts)?;
        let mut app = App {
            repo,
            opts,
            snap,
            selected: 0,
            offset: 0,
            focus: Focus::Graph,
            mode: Mode::Normal,
            detail: None,
            file_selected: 0,
            diff: None,
            search: None,
            matches: Vec::new(),
            search_hidden: false,
            editor: LineEditor::default(),
            search_history: Vec::new(),
            search_origin: None,
            filters: Vec::new(),
            filter_history: Vec::new(),
            filter_pending: false,
            paths: PathIndex::default(),
            scan_next: 0,
            unfiltered: None,
            nearest: Vec::new(),
            status: String::new(),
            quit: false,
            page: 20,
            merge_cycle: None,
            files_area: Rect::default(),
            files_offset: 0,
            diff_area: Rect::default(),
            diff_maximized: false,
            diff_text: Rect::default(),
            line_numbers: true,
            show_changes: false,
            bat: highlight::find_bat(),
            bat_hinted: false,
            commit_scroll: 0,
            commit_max: 0,
            commit_area: Rect::default(),
            help_max: 0,
            redraw: false,
            panes: Vec::new(),
            selection: None,
        };
        if let Some(i) = app.snap.head.and_then(|h| app.snap.index.get(&h).copied()) {
            app.select(i);
        }
        app.load_detail();
        if app.snap.truncated {
            app.status = format!(
                "Showing first {} commits (use -n to change)",
                app.snap.commits.len()
            );
        }
        Ok(app)
    }

    /// r: reload the repository and redraw the whole screen, like r in track
    /// and monitor.
    fn refresh(&mut self) {
        self.reload();
        self.redraw = true;
    }

    pub fn reload(&mut self) {
        let current = self.snap.commits.get(self.selected).map(|c| c.id);
        match repo::load(&self.repo, &self.opts) {
            Ok(s) => {
                self.unfiltered = None;
                self.nearest.clear();
                self.snap = s;
                self.scan_next = 0;
                let found = current.and_then(|id| self.snap.index.get(&id).copied());
                if found.is_none() {
                    // The selected commit is gone (amend, rebase, deleted branch): its
                    // details and diff no longer apply
                    self.detail = None;
                    self.diff = None;
                }
                // Still there: keep its details (a commit never changes)
                let i = found.unwrap_or(0);
                self.selected = i;
                self.select(i);
                self.recompute_matches();
                self.status = "Refreshed".into();
                if !self.filters.is_empty() {
                    // Only new commits need scanning (usually none or a few): filter
                    // again now if that is quick, otherwise once the scan is done
                    self.filter_pending = true;
                    self.scan(Duration::from_millis(100));
                    if self.scan_done() {
                        self.apply_filters();
                    }
                }
            }
            Err(e) => self.status = format!("Refresh failed: {e:#}"),
        }
    }

    fn select(&mut self, i: usize) {
        let n = self.snap.commits.len();
        if n == 0 {
            return;
        }
        let i = i.min(n - 1);
        let changed = i != self.selected || self.detail.is_none();
        self.selected = i;
        // Keep the selected row inside the viewport with a small margin. The
        // offset counts graph rows, which include connector-only rows.
        let rows = self.snap.rows.len();
        let row = self.snap.commit_row[i];
        let margin = 3.min(self.page / 4);
        if row < self.offset + margin {
            self.offset = row.saturating_sub(margin);
        } else if row + margin >= self.offset + self.page {
            self.offset = (row + margin + 1).saturating_sub(self.page);
        }
        self.offset = self.offset.min(rows.saturating_sub(self.page.min(rows)));
        if changed {
            self.load_detail();
        }
    }

    fn load_detail(&mut self) {
        self.file_selected = 0;
        self.files_offset = 0;
        self.commit_scroll = 0;
        self.detail = self
            .snap
            .commits
            .get(self.selected)
            .and_then(|c| repo::detail(&self.repo, c.id).ok());
    }

    /// Selects commit `id`; `what` names it in messages. When the file filter hides it,
    /// the nearest commit shown below it is selected instead, and the result is false.
    fn select_id(&mut self, id: Oid, what: &str) -> bool {
        if let Some(&i) = self.snap.index.get(&id) {
            self.select(i);
            return true;
        }
        if self.full().index.contains_key(&id) {
            match self.locate(id) {
                Some(i) => {
                    self.select(i);
                    self.status = format!(
                        "{what} is hidden by the filter; showing the nearest commit below it"
                    );
                }
                None => self.status = format!("{what} is hidden by the filter"),
            }
            return false;
        }
        self.status = format!("{} is not loaded (try a larger -n)", &id.to_string()[..8]);
        false
    }

    /// Index in `snap` of commit `id`, or of the nearest commit shown below it when the
    /// file filter hides it.
    fn locate(&self, id: Oid) -> Option<usize> {
        if let Some(&i) = self.snap.index.get(&id) {
            return Some(i);
        }
        let full = self.unfiltered.as_ref()?;
        self.nearest.get(*full.index.get(&id)?).copied().flatten()
    }

    /// The whole loaded history, whatever the file filter shows of it.
    pub fn full(&self) -> &Snapshot {
        self.unfiltered.as_ref().unwrap_or(&self.snap)
    }

    /// How many of the loaded commits have had their changed files scanned, of how many.
    pub fn scan_progress(&self) -> (usize, usize) {
        let total = self.full().commits.len();
        (self.scan_next.min(total), total)
    }

    fn scan_done(&self) -> bool {
        self.scan_next >= self.full().commits.len()
    }

    /// Work between frames, done in slices so keys keep working: while the filter box
    /// is open or filters are set, scans the commits' changed files for at most
    /// `budget`, and once all are scanned shows what the filters leave. Returns whether
    /// there is more to do.
    pub fn work(&mut self, budget: Duration) -> bool {
        let coloring = self.receive_colors();
        let wanted = matches!(self.mode, Mode::Filter) || !self.filters.is_empty();
        if wanted && !self.scan_done() {
            self.scan(budget);
        }
        // Not while another box is open: it holds positions in the current history
        if self.filter_pending
            && self.scan_done()
            && matches!(self.mode, Mode::Normal | Mode::Help { .. })
        {
            self.apply_filters();
        }
        coloring || (wanted && !self.scan_done())
    }

    /// Takes bat's colors for the file shown whole once they are ready; true while bat
    /// is still working on them.
    fn receive_colors(&mut self) -> bool {
        let Some(file) = self.diff.as_mut().and_then(|d| d.file.as_mut()) else {
            return false;
        };
        let mut busy = false;
        if let Some(colors) = &file.coloring {
            match colors.try_recv() {
                Ok(lines) => {
                    // The same text as shown so far, now with colors
                    file.lines = lines;
                    file.colored = true;
                    file.coloring = None;
                }
                Err(TryRecvError::Empty) => busy = true,
                // bat failed: the file stays uncolored
                Err(TryRecvError::Disconnected) => file.coloring = None,
            }
        }
        if let Some((colors, old)) = &file.removed_coloring {
            match colors.try_recv() {
                Ok(lines) => {
                    // The removed lines' colors, from the whole text they were in
                    for ((_, line), &i) in file.removed.iter_mut().zip(old) {
                        if let Some(colored) = lines.get(i).filter(|l| l.text == line.text) {
                            *line = colored.clone();
                        }
                    }
                    file.removed_colored = true;
                    file.removed_coloring = None;
                }
                Err(TryRecvError::Empty) => busy = true,
                Err(TryRecvError::Disconnected) => file.removed_coloring = None,
            }
        }
        busy
    }

    /// Scans the changed files of the next commits for at most `budget`.
    fn scan(&mut self, budget: Duration) {
        let start = Instant::now();
        let full = self.unfiltered.as_ref().unwrap_or(&self.snap);
        while let Some(c) = full.commits.get(self.scan_next) {
            if !self.paths.contains(&c.id) {
                // A commit that can't be read changes nothing the filter can see
                let paths = repo::changed_paths(&self.repo, c.id).unwrap_or_default();
                self.paths.insert(c.id, paths);
            }
            self.scan_next += 1;
            if start.elapsed() >= budget {
                break;
            }
        }
    }

    /// Shows the commits the file filters leave (all of them without filters), keeping
    /// the selected commit, or else the nearest one shown below it.
    fn apply_filters(&mut self) {
        self.filter_pending = false;
        let current = self.snap.commits.get(self.selected).map(|c| c.id);
        let full = match self.unfiltered.take() {
            Some(full) => full,
            None => std::mem::take(&mut self.snap),
        };
        if self.filters.is_empty() {
            self.snap = full;
            self.nearest.clear();
        } else {
            let keep = self
                .paths
                .keep(full.commits.iter().map(|c| c.id), &self.filters);
            let (view, nearest) = full.filtered(&keep);
            self.snap = view;
            self.nearest = nearest;
            self.unfiltered = Some(full);
        }
        let target = current.and_then(|id| self.locate(id));
        if target.and_then(|i| self.snap.commits.get(i)).map(|c| c.id) != current {
            // Another commit: its details, diff and merge cycle start over
            self.detail = None;
            if self.diff.take().is_some() {
                self.diff_maximized = false;
                self.focus = Focus::Graph;
            }
            self.merge_cycle = None;
        }
        self.selected = target.unwrap_or(0);
        self.select(self.selected);
        self.recompute_matches();
    }

    /// Shows the history for the changed filters: now when no scan is needed, otherwise
    /// once it is done.
    fn filters_changed(&mut self) {
        self.filter_pending = true;
        if self.filters.is_empty() || self.scan_done() {
            self.apply_filters();
        }
    }

    pub fn on_mouse(&mut self, ev: MouseEvent) {
        if let Mode::Help { scroll } = &mut self.mode {
            match ev.kind {
                MouseEventKind::ScrollDown => *scroll = (*scroll + 3).min(self.help_max),
                MouseEventKind::ScrollUp => *scroll = scroll.saturating_sub(3),
                _ => {}
            }
            return;
        }
        if !matches!(self.mode, Mode::Normal) {
            return;
        }
        // ctrl + wheel scrolls faster, as in track and monitor.
        let lines = if ev.modifiers.contains(KeyModifiers::CONTROL) {
            15
        } else {
            3
        };
        let (x, y) = (ev.column, ev.row);
        match ev.kind {
            // Pressing starts a selection; the click below still does its usual thing.
            MouseEventKind::Down(MouseButton::Left) => {
                self.status.clear();
                self.selection = self
                    .panes
                    .iter()
                    .find(|p| p.contains(x, y))
                    .map(|p| Selection::new(p.pane, p.content_pos(x, y)));
            }
            MouseEventKind::Drag(MouseButton::Left) if self.selection.is_some() => {
                self.drag_selection(x, y);
                return;
            }
            MouseEventKind::Up(MouseButton::Left) if self.selection.is_some() => {
                self.finish_selection();
                return;
            }
            _ => {}
        }
        match ev.kind {
            MouseEventKind::ScrollDown => self.scroll(lines),
            MouseEventKind::ScrollUp => self.scroll(-lines),
            MouseEventKind::ScrollRight => self.hscroll(HSTEP as isize),
            MouseEventKind::ScrollLeft => self.hscroll(-(HSTEP as isize)),
            MouseEventKind::Down(_) if inside(self.files_area, ev.column, ev.row, 1) => {
                // Click a file to show its diff in place of the graph.
                let i = self.files_offset + (ev.row - self.files_area.y - 1) as usize;
                if self.detail.as_ref().is_some_and(|d| i < d.files.len()) {
                    self.file_selected = i;
                    self.open_diff(Some(i));
                    self.focus = Focus::Files;
                }
            }
            MouseEventKind::Down(_) if inside(self.commit_area, ev.column, ev.row, 0) => {
                self.focus = Focus::Commit;
            }
            MouseEventKind::Down(_)
                if self.diff.is_some() && inside(self.diff_area, ev.column, ev.row, 0) =>
            {
                self.focus = Focus::Diff;
            }
            MouseEventKind::Down(_) if self.diff.is_none() => {
                // Only clicks on the commit list itself select a commit (not its
                // border, the footer or another pane's border). A connector row
                // selects the commit above it.
                let Some(list) = self.pane_layout(Pane::Graph).filter(|p| p.contains(x, y)) else {
                    return;
                };
                let r = list.row_offset + (y - list.area.y) as usize;
                let rows = &self.snap.rows;
                let commit = rows[..rows.len().min(r + 1)]
                    .iter()
                    .rev()
                    .find_map(|row| row.commit);
                if let Some(i) = commit {
                    self.focus = Focus::Graph;
                    self.select(i);
                }
            }
            _ => {}
        }
    }

    fn pane_layout(&self, pane: Pane) -> Option<PaneLayout> {
        self.panes.iter().find(|p| p.pane == pane).copied()
    }

    fn drag_selection(&mut self, x: u16, y: u16) {
        let Some(sel) = &self.selection else { return };
        let pane = sel.pane;
        // Dragging past the top or bottom edge scrolls the panes that scroll freely.
        if let Some(layout) = self.pane_layout(pane) {
            let delta = if y < layout.area.y {
                -1
            } else if y >= layout.area.bottom() {
                1
            } else {
                0
            };
            match pane {
                _ if delta == 0 => {}
                Pane::Commit => self.scroll_commit(delta),
                Pane::Diff if self.diff.is_some() => self.scroll(delta),
                _ => {}
            }
        }
        if let Some(sel) = &mut self.selection {
            sel.dragged = true;
            // Resolved after the next layout, which reflects the scrolling above
            sel.pending = Some((x, y));
        }
    }

    /// Moves the selection cursor to the latest drag position, using the last layout.
    pub fn resolve_drag(&mut self) {
        let Some(sel) = &self.selection else { return };
        let (Some((x, y)), Some(layout)) = (sel.pending, self.pane_layout(sel.pane)) else {
            return;
        };
        if let Some(sel) = &mut self.selection {
            sel.cursor = layout.content_pos(x, y);
            sel.pending = None;
        }
    }

    /// The full text of a content row of the selection's pane.
    pub fn selection_row_text(&self, sel: &Selection, row: usize) -> Option<String> {
        match sel.pane {
            // A whole file's text, without its line numbers
            Pane::Diff => match self.diff.as_ref()? {
                DiffView {
                    file: Some(file), ..
                } => file.row_text(row, self.show_changes).map(str::to_string),
                d => d.lines.get(row).map(|l| l.text.clone()),
            },
            _ => sel.rows.get(&row).cloned(),
        }
    }

    /// Copies the selected text to the clipboard.
    fn finish_selection(&mut self) {
        self.resolve_drag();
        let Some(sel) = self.selection.take() else {
            return;
        };
        if !sel.dragged {
            return;
        }
        let text = sel.text(|row| self.selection_row_text(&sel, row));
        if text.is_empty() {
            return;
        }
        self.status = crate::terminal::copy(&mut std::io::stdout(), &text);
    }

    fn scroll(&mut self, delta: isize) {
        let changes = self.show_changes;
        if let Some(d) = &mut self.diff {
            d.scroll = d
                .scroll
                .saturating_add_signed(delta)
                .min(d.rows(changes).saturating_sub(1));
        } else {
            self.move_by(delta);
        }
    }

    fn hscroll(&mut self, delta: isize) {
        let width = self.diff_text.width as usize;
        let changes = self.show_changes;
        if let Some(d) = &mut self.diff {
            let max = d.width(changes).saturating_sub(width);
            d.hscroll = d.hscroll.saturating_add_signed(delta).min(max);
        }
    }

    fn close_diff(&mut self) {
        self.diff = None;
        self.diff_maximized = false;
        self.focus = Focus::Files;
    }

    /// Whether the diff currently fills the whole area.
    pub fn diff_fullscreen(&self) -> bool {
        self.diff.is_some() && self.diff_maximized && self.focus == Focus::Diff
    }

    /// → : move focus to the next pane (graph → commit → files → diff),
    /// opening the selected file's diff when entering the diff pane.
    fn focus_right(&mut self) {
        self.focus = match self.focus {
            Focus::Graph => Focus::Commit,
            Focus::Commit => Focus::Files,
            Focus::Files | Focus::Diff => {
                if self.diff.is_none() {
                    self.open_diff(Some(self.file_selected));
                }
                if self.diff.is_some() {
                    Focus::Diff
                } else {
                    Focus::Files
                }
            }
        };
    }

    /// ← : move focus to the previous pane (diff → files → commit → graph).
    /// Going back to the graph closes the diff that replaced it.
    fn focus_left(&mut self) {
        self.focus = match self.focus {
            Focus::Diff => {
                self.diff_maximized = false;
                Focus::Files
            }
            Focus::Files => Focus::Commit,
            Focus::Commit | Focus::Graph => {
                self.diff = None;
                self.diff_maximized = false;
                Focus::Graph
            }
        };
    }

    fn scroll_commit(&mut self, delta: isize) {
        let v = (self.commit_scroll as isize).saturating_add(delta);
        self.commit_scroll = v.clamp(0, self.commit_max as isize) as u16;
    }

    fn move_by(&mut self, delta: isize) {
        match self.focus {
            Focus::Diff => {}
            Focus::Commit => self.scroll_commit(delta),
            Focus::Graph => self.select(self.selected.saturating_add_signed(delta)),
            Focus::Files => {
                let n = self.detail.as_ref().map_or(0, |d| d.files.len());
                if n > 0 {
                    self.file_selected = self.file_selected.saturating_add_signed(delta).min(n - 1);
                }
            }
        }
    }

    pub fn on_key(&mut self, key: KeyEvent) {
        self.selection = None;
        match &mut self.mode {
            Mode::Normal => self.key_normal(key),
            Mode::Help { scroll } => match key.code {
                // Scroll when the help doesn't fit; any other key closes it.
                KeyCode::Down | KeyCode::Char('j') => *scroll = (*scroll + 1).min(self.help_max),
                KeyCode::Up | KeyCode::Char('k') => *scroll = scroll.saturating_sub(1),
                KeyCode::PageDown => *scroll = (*scroll + 10).min(self.help_max),
                KeyCode::PageUp => *scroll = scroll.saturating_sub(10),
                KeyCode::Char('g') => *scroll = 0,
                KeyCode::Char('G') => *scroll = self.help_max,
                KeyCode::Char('c') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                    self.quit = true
                }
                _ => self.mode = Mode::Normal,
            },
            Mode::Search => self.key_search(key),
            Mode::Filter => self.key_filter(key),
            Mode::Goto => self.key_goto(key),
            Mode::Branches { .. } => self.key_branches(key),
            Mode::Confirm { .. } => {
                let Mode::Confirm { action, .. } = std::mem::replace(&mut self.mode, Mode::Normal)
                else {
                    unreachable!()
                };
                if matches!(key.code, KeyCode::Char('y') | KeyCode::Char('Y')) {
                    match action {
                        Pending::Checkout { id, branch } => {
                            match repo::checkout(&self.repo, id, branch.as_deref()) {
                                Ok(msg) => {
                                    self.reload();
                                    self.status = msg;
                                }
                                Err(e) => self.status = format!("{e:#}"),
                            }
                        }
                    }
                } else {
                    self.status = "Cancelled".into();
                }
            }
        }
    }

    fn key_normal(&mut self, key: KeyEvent) {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let half = (self.page / 2).max(1) as isize;
        self.status.clear();
        if self.diff.is_some() {
            self.key_diff(key, ctrl, half);
            return;
        }
        match key.code {
            KeyCode::Char('q') => self.quit = true,
            KeyCode::Char('c') if ctrl => self.quit = true,
            KeyCode::Char('?') => self.mode = Mode::Help { scroll: 0 },
            KeyCode::Down | KeyCode::Char('j') => self.move_by(1),
            KeyCode::Up | KeyCode::Char('k') => self.move_by(-1),
            KeyCode::Char('d') if ctrl => self.move_by(half),
            KeyCode::Char('u') if ctrl => self.move_by(-half),
            KeyCode::PageDown | KeyCode::Char('f') if key.code == KeyCode::PageDown || ctrl => {
                self.move_by(self.page as isize)
            }
            KeyCode::PageUp | KeyCode::Char('b') if key.code == KeyCode::PageUp || ctrl => {
                self.move_by(-(self.page as isize))
            }
            KeyCode::Char('g') => self.move_by(isize::MIN / 2),
            KeyCode::Char('G') => self.move_by(isize::MAX / 2),
            KeyCode::Right => self.focus_right(),
            KeyCode::Left => self.focus_left(),
            KeyCode::Enter => match self.focus {
                Focus::Graph | Focus::Commit => {
                    if self.detail.as_ref().is_some_and(|d| !d.files.is_empty()) {
                        self.focus = Focus::Files;
                    }
                }
                Focus::Files | Focus::Diff => {
                    self.open_diff(Some(self.file_selected));
                    if self.diff.is_some() {
                        self.focus = Focus::Diff;
                    }
                }
            },
            // The selected file whole, as of the commit
            KeyCode::Char('f') if self.focus == Focus::Files => {
                self.open_diff(Some(self.file_selected));
                if self.diff.is_some() {
                    self.toggle_file();
                    self.focus = Focus::Diff;
                }
            }
            // Esc first hides the search highlights (n / N show them again), then goes
            // back to the commits, then removes the newest file filter.
            KeyCode::Esc if self.search.is_some() && !self.search_hidden => {
                self.search_hidden = true
            }
            KeyCode::Esc if self.focus != Focus::Graph => self.focus = Focus::Graph,
            KeyCode::Esc => {
                if let Some(removed) = self.filters.pop() {
                    self.filters_changed();
                    self.status = format!("Filter removed: {}", removed.label());
                }
            }
            KeyCode::Char('D') => {
                self.open_diff(None);
                if self.diff.is_some() {
                    self.focus = Focus::Diff;
                }
            }
            KeyCode::Char('/') => {
                self.search_origin = Some(SearchOrigin {
                    selected: self.selected,
                    offset: self.offset,
                    focus: self.focus,
                    search: self.search.clone(),
                    matches: self.matches.clone(),
                    hidden: self.search_hidden,
                });
                self.editor.clear();
                self.mode = Mode::Search;
            }
            KeyCode::Char('n') => self.next_match(true, false),
            KeyCode::Char('N') => self.next_match(false, false),
            // The file filter box; changed files are scanned while it is open
            KeyCode::Char('&') => {
                self.editor.clear();
                self.mode = Mode::Filter;
            }
            KeyCode::Char('b') => {
                self.editor.clear();
                self.mode = Mode::Branches { selected: 0 }
            }
            KeyCode::Char('H') => {
                if let Some(h) = self.snap.head
                    && self.select_id(h, "HEAD")
                {
                    self.status = format!("HEAD → {}", self.snap.head_name);
                }
            }
            KeyCode::Char('p') => self.goto_parent(0),
            KeyCode::Char('m') => self.cycle_merged_parent(),
            KeyCode::Char('c') => self.child(),
            KeyCode::Char('o') => self.ask_checkout(),
            KeyCode::Char('y') => self.yank(),
            KeyCode::Char('r') => self.refresh(),
            _ => {}
        }
    }

    /// Keys while a diff is shown in place of the graph. Focus is either
    /// the diff panel or the file list beside it.
    fn key_diff(&mut self, key: KeyEvent, ctrl: bool, half: isize) {
        match key.code {
            KeyCode::Tab => return self.cycle_diff_file(1),
            KeyCode::BackTab => return self.cycle_diff_file(-1),
            KeyCode::Char('z') => {
                self.diff_maximized = !self.diff_maximized;
                self.focus = Focus::Diff;
                return;
            }
            KeyCode::Right => return self.focus_right(),
            KeyCode::Left => return self.focus_left(),
            KeyCode::Esc => return self.close_diff(),
            KeyCode::Char('q') => self.quit = true,
            KeyCode::Char('c') if ctrl => self.quit = true,
            KeyCode::Char('?') => self.mode = Mode::Help { scroll: 0 },
            KeyCode::Char('y') => self.yank(),
            KeyCode::Char('r') => return self.refresh(),
            KeyCode::Char('f') => {
                self.toggle_file();
                self.focus = Focus::Diff;
                return;
            }
            // The whole file's own keys
            KeyCode::Char('#' | ':' | 'd') if !ctrl && !self.whole_file() => {
                self.status = "#, : and d work in the whole file (f)".into();
                return;
            }
            KeyCode::Char('#') => return self.line_numbers = !self.line_numbers,
            KeyCode::Char(':') => {
                self.editor.clear();
                return self.mode = Mode::Goto;
            }
            KeyCode::Char('d') if !ctrl => return self.toggle_changes(),
            _ => {}
        }
        if self.focus == Focus::Files {
            let n = self.detail.as_ref().map_or(0, |d| d.files.len());
            match key.code {
                KeyCode::Down | KeyCode::Char('j') => self.step_diff_file(1),
                KeyCode::Up | KeyCode::Char('k') => self.step_diff_file(-1),
                KeyCode::Char('g') if n > 0 => self.goto_diff_file(0),
                KeyCode::Char('G') if n > 0 => self.goto_diff_file(n - 1),
                KeyCode::Enter => self.focus = Focus::Diff,
                _ => {}
            }
            return;
        }
        if self.focus == Focus::Commit {
            match key.code {
                KeyCode::Down | KeyCode::Char('j') => self.scroll_commit(1),
                KeyCode::Up | KeyCode::Char('k') => self.scroll_commit(-1),
                KeyCode::Char('g') => self.commit_scroll = 0,
                KeyCode::Char('G') => self.scroll_commit(isize::MAX / 2),
                _ => {}
            }
            return;
        }
        let page = self.page as isize;
        let wide = (self.diff_text.width as isize / 2).max(1);
        let changes = self.show_changes;
        let d = self.diff.as_mut().unwrap();
        let max = d.rows(changes).saturating_sub(1);
        let mut scroll = |delta: isize| d.scroll = d.scroll.saturating_add_signed(delta).min(max);
        match key.code {
            KeyCode::Down | KeyCode::Char('j') => scroll(1),
            KeyCode::Up | KeyCode::Char('k') => scroll(-1),
            KeyCode::Char('d') if ctrl => scroll(half),
            KeyCode::Char('u') if ctrl => scroll(-half),
            KeyCode::Char('f') if ctrl => scroll(page),
            KeyCode::Char('b') if ctrl => scroll(-page),
            KeyCode::PageDown => scroll(page),
            KeyCode::PageUp => scroll(-page),
            KeyCode::Char('g') => d.scroll = 0,
            KeyCode::Char('G') => d.scroll = max,
            KeyCode::Char('h') => self.hscroll(-(HSTEP as isize)),
            KeyCode::Char('l') => self.hscroll(HSTEP as isize),
            KeyCode::Char('H') => self.hscroll(-wide),
            KeyCode::Char('L') => self.hscroll(wide),
            KeyCode::Home => self.hscroll(isize::MIN / 2),
            KeyCode::End => self.hscroll(isize::MAX / 2),
            _ => {}
        }
    }

    fn step_diff_file(&mut self, delta: isize) {
        let n = self.detail.as_ref().map_or(0, |d| d.files.len());
        let j = match self.diff.as_ref().and_then(|d| d.file_index) {
            Some(i) => i.saturating_add_signed(delta),
            // From the whole-commit diff, start at the highlighted file.
            None => self.file_selected,
        };
        if j < n {
            self.goto_diff_file(j);
        }
    }

    /// Next/previous file in the diff, wrapping around at either end.
    fn cycle_diff_file(&mut self, delta: isize) {
        let n = self.detail.as_ref().map_or(0, |d| d.files.len()) as isize;
        if n == 0 {
            return;
        }
        let j = match self.diff.as_ref().and_then(|d| d.file_index) {
            Some(i) => (i as isize + delta).rem_euclid(n) as usize,
            // From the whole-commit diff, start at the highlighted file.
            None => self.file_selected,
        };
        self.goto_diff_file(j);
    }

    fn goto_diff_file(&mut self, j: usize) {
        if self.diff.as_ref().and_then(|d| d.file_index) != Some(j) {
            self.file_selected = j;
            self.open_diff(Some(j));
        }
    }

    fn open_diff(&mut self, file: Option<usize>) {
        // Moving to another file keeps showing files whole
        let whole = file.is_some() && self.whole_file();
        let Some(detail) = &self.detail else { return };
        let f = file.and_then(|i| detail.files.get(i));
        if file.is_some() && f.is_none() {
            return;
        }
        let short = &detail.id.to_string()[..8];
        let title = match f {
            Some(f) => format!(
                "{short} {}  [{}/{}]",
                f.path,
                file.unwrap() + 1,
                detail.files.len()
            ),
            None => format!("{short} (all files)"),
        };
        match repo::file_diff(&self.repo, detail.id, f) {
            Ok(lines) => {
                // In display columns: CJK text is twice as wide as its characters
                let max_width = lines
                    .iter()
                    .map(|l| ratatui::text::Line::raw(l.text.as_str()).width())
                    .max()
                    .unwrap_or(0);
                self.diff = Some(DiffView {
                    title,
                    lines,
                    scroll: 0,
                    hscroll: 0,
                    max_width,
                    file_index: file,
                    file: None,
                });
                if whole {
                    self.toggle_file();
                }
            }
            Err(e) => self.status = format!("Diff failed: {e:#}"),
        }
    }

    /// A file is shown whole (`f`) in place of its diff.
    pub fn whole_file(&self) -> bool {
        self.diff.as_ref().is_some_and(|d| d.file.is_some())
    }

    /// f: the diff's file shown whole, as of the commit, or back to its diff. Either way
    /// the lines that were on screen stay in view.
    fn toggle_file(&mut self) {
        let (page, changes) = (self.page, self.show_changes);
        let Some(d) = self.diff.as_mut() else { return };
        if let Some(file) = d.file.take() {
            d.scroll = diff_scroll_for(&d.lines, d.scroll, &file, changes, page);
            return;
        }
        let file = self
            .detail
            .as_ref()
            .and_then(|detail| Some((detail.id, detail.files.get(d.file_index?)?)));
        let Some((id, f)) = file else {
            self.status = "f shows one file whole: pick one with tab first".into();
            return;
        };
        let at = match repo::file_at(&self.repo, id, f) {
            Ok(at) => at,
            Err(e) => {
                self.status = format!("Can't show the file: {e:#}");
                return;
            }
        };
        if self.bat.is_none() && matches!(at.content, FileContent::Text(_)) && !self.bat_hinted {
            self.bat_hinted = true;
            self.status = "Install bat for syntax colors (see the README)".into();
        }
        let view = file_view(at, f, self.bat.as_deref());
        d.scroll = file_scroll_for(&d.lines, d.scroll, &view, changes);
        d.file = Some(view);
    }

    /// d: shows the lines the commit removed among the others, with marks on the lines it
    /// added or changed, or hides them again; the line at the top stays there.
    fn toggle_changes(&mut self) {
        let changes = !self.show_changes;
        if let Some(d) = self.diff.as_mut()
            && let Some(file) = &d.file
        {
            let top = file.line_of_row(d.scroll, self.show_changes);
            d.scroll = file.row_of_line(top, changes);
        }
        self.show_changes = changes;
    }

    /// Keys in the go-to-line box (`:` in the whole file), as in track and monitor.
    fn key_goto(&mut self, key: KeyEvent) {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        match key.code {
            KeyCode::Esc => self.mode = Mode::Normal,
            KeyCode::Char('c') if ctrl => self.mode = Mode::Normal,
            KeyCode::Backspace if self.editor.text().is_empty() => self.mode = Mode::Normal,
            KeyCode::Enter => {
                self.mode = Mode::Normal;
                let text = self.editor.text().trim().to_string();
                match text.parse::<usize>() {
                    Ok(n) if n > 0 => self.goto_line(n),
                    _ if text.is_empty() => {}
                    _ => self.status = format!("Invalid line number: {text}"),
                }
            }
            _ => {
                edit_input(&mut self.editor, key);
            }
        }
    }

    /// Puts line `n` of the whole file in the middle of the view, as `:` does in track
    /// and monitor (near the end, the view stays full).
    fn goto_line(&mut self, n: usize) {
        let (page, changes) = (self.page, self.show_changes);
        let Some(d) = self.diff.as_mut() else { return };
        let Some(file) = &d.file else { return };
        let total = if file.note { 0 } else { file.lines.len() };
        if n > total {
            self.status = format!("Line {n} is past the end (last is {total})");
            return;
        }
        // Rows, not lines: with d, removed lines are rows too
        d.scroll = file
            .row_of_line(n - 1, changes)
            .saturating_sub(page / 2)
            .min(file.rows(changes).saturating_sub(page));
    }

    /// Jump to the merge's second parent; pressing `m` again right after
    /// moves on to the next merged parent, wrapping back to the first.
    fn cycle_merged_parent(&mut self) {
        let Some(current) = self.snap.commits.get(self.selected).map(|c| c.id) else {
            return;
        };
        let (merge, idx) = match self.merge_cycle {
            Some((merge, last, landed)) if landed == current => {
                let n = self
                    .snap
                    .index
                    .get(&merge)
                    .map_or(0, |&i| self.snap.commits[i].parents.len());
                (merge, if last + 1 < n { last + 1 } else { 1 })
            }
            _ => {
                if self.snap.commits[self.selected].parents.len() < 2 {
                    self.merge_cycle = None;
                    self.status = "Not a merge commit".into();
                    return;
                }
                (current, 1)
            }
        };
        // The merge may have vanished after a reload.
        let Some(parents) = self
            .snap
            .index
            .get(&merge)
            .map(|&i| &self.snap.commits[i].parents)
        else {
            self.merge_cycle = None;
            return;
        };
        let Some(&target) = parents.get(idx) else {
            self.merge_cycle = None;
            return;
        };
        let total = parents.len() - 1;
        let jumped = self.select_id(target, "The merged parent");
        let landed = self.snap.commits[self.selected].id;
        self.merge_cycle = Some((merge, idx, landed));
        if jumped {
            let short = &merge.to_string()[..7];
            self.status = if total > 1 {
                format!("Merged parent {idx}/{total} of {short} (m: next)")
            } else {
                format!("Merged parent of {short}")
            };
        }
    }

    fn goto_parent(&mut self, n: usize) {
        let Some(c) = self.snap.commits.get(self.selected) else {
            return;
        };
        match c.parents.get(n).copied() {
            Some(p) => {
                self.select_id(p, "The parent");
            }
            None => {
                self.status = if n == 0 {
                    "Root commit".into()
                } else {
                    "Not a merge commit".into()
                }
            }
        }
    }

    fn child(&mut self) {
        let Some(c) = self.snap.commits.get(self.selected) else {
            return;
        };
        let id = c.id;
        // Children always appear above the commit in topological order; pick the nearest.
        let child = (0..self.selected)
            .rev()
            .find(|&i| self.snap.commits[i].parents.contains(&id));
        match child {
            Some(i) => self.select(i),
            None => self.status = "No child commit".into(),
        }
    }

    fn ask_checkout(&mut self) {
        let Some(c) = self.snap.commits.get(self.selected) else {
            return;
        };
        let labels = self.snap.refs.get(&c.id);
        if labels.is_some_and(|ls| ls.iter().any(|l| l.kind == RefKind::Stash)) {
            self.status = "This is a stash; use `git stash apply` / `pop` to restore it".into();
            return;
        }
        let branch = self
            .snap
            .refs
            .get(&c.id)
            .and_then(|labels| {
                // A detached HEAD is labelled "HEAD" too, but it is not a branch
                labels.iter().find(|l| {
                    l.kind == RefKind::Local || (l.kind == RefKind::Head && l.name != "HEAD")
                })
            })
            .map(|l| l.name.clone());
        let prompt = match &branch {
            Some(b) => format!("Checkout branch '{b}'? (y/N)"),
            None => format!("Checkout {} (detached HEAD)? (y/N)", c.short),
        };
        self.mode = Mode::Confirm {
            prompt,
            action: Pending::Checkout { id: c.id, branch },
        };
    }

    /// Copy the commit hash to the clipboard using the OSC 52 terminal escape.
    fn yank(&mut self) {
        let Some(c) = self.snap.commits.get(self.selected) else {
            return;
        };
        let hash = c.id.to_string();
        crate::terminal::copy(&mut std::io::stdout(), &hash);
        self.status = format!("Copied {hash}");
    }

    pub fn recompute_matches(&mut self) {
        self.matches = match &self.search {
            Some(m) => find_matches(&self.snap, m),
            None => Vec::new(),
        };
    }

    /// Keys while the search box is open: edit, search while typing, submit or cancel.
    fn key_search(&mut self, key: KeyEvent) {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let before = self.editor.text().to_string();
        match key.code {
            KeyCode::Esc => return self.cancel_search(),
            KeyCode::Char('c') if ctrl => return self.cancel_search(),
            KeyCode::Backspace if self.editor.text().is_empty() => return self.cancel_search(),
            KeyCode::Enter => {
                let text = self.editor.text().to_string();
                push_history(&mut self.search_history, text.trim());
                self.mode = Mode::Normal;
                if text.trim().is_empty() {
                    // An empty search clears it.
                    self.restore_origin();
                    self.search = None;
                    self.matches.clear();
                } else if self.matches.is_empty() {
                    let label = self.search.as_ref().map(Matcher::label).unwrap_or_default();
                    self.status = format!("Pattern not found: {label}");
                }
                self.search_origin = None;
                return;
            }
            KeyCode::Up => self.editor.history_prev(&self.search_history),
            KeyCode::Down => self.editor.history_next(&self.search_history),
            _ => {
                edit_input(&mut self.editor, key);
            }
        }
        if self.editor.text() != before {
            self.preview_search();
        }
    }

    /// Keys in the file filter box: edited like the search box, enter adds the filter
    /// (like track's `&`), and an empty enter removes them all.
    fn key_filter(&mut self, key: KeyEvent) {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        match key.code {
            KeyCode::Esc => self.mode = Mode::Normal,
            KeyCode::Char('c') if ctrl => self.mode = Mode::Normal,
            KeyCode::Backspace if self.editor.text().is_empty() => self.mode = Mode::Normal,
            KeyCode::Up => self.editor.history_prev(&self.filter_history),
            KeyCode::Down => self.editor.history_next(&self.filter_history),
            KeyCode::Enter => {
                // Spaces are significant in patterns; an all-blank pattern counts as empty
                let text = self.editor.text();
                let query = if text.trim().is_empty() {
                    String::new()
                } else {
                    text.to_string()
                };
                self.mode = Mode::Normal;
                match Matcher::new(&query, true) {
                    Some(filter) => {
                        push_history(&mut self.filter_history, &query);
                        self.filters.push(filter);
                        self.filters_changed();
                    }
                    None if query.is_empty() => {
                        if !self.filters.is_empty() {
                            self.filters.clear();
                            self.filters_changed();
                            self.status = "All filters cleared".into();
                        }
                    }
                    // A lone `!` has nothing to hide
                    None => self.status = "Empty pattern".into(),
                }
            }
            _ => {
                edit_input(&mut self.editor, key);
            }
        }
    }

    /// Keys in the branch picker: the filter is edited like the search box,
    /// ↑/↓ select, enter jumps, and esc (or ctrl-c) cancels.
    fn key_branches(&mut self, key: KeyEvent) {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let Mode::Branches { mut selected } = self.mode else {
            return;
        };
        let visible = branch_matches(&self.snap, self.editor.text());
        let before = self.editor.text().to_string();
        match key.code {
            KeyCode::Esc => return self.mode = Mode::Normal,
            KeyCode::Char('c') if ctrl => return self.mode = Mode::Normal,
            KeyCode::Backspace if self.editor.text().is_empty() => {
                return self.mode = Mode::Normal;
            }
            KeyCode::Down => selected = (selected + 1).min(visible.len().saturating_sub(1)),
            KeyCode::Up => selected = selected.saturating_sub(1),
            KeyCode::Enter => {
                let target = visible.get(selected).map(|&i| {
                    let b = &self.snap.branches[i];
                    (b.target, b.label.name.clone())
                });
                self.mode = Mode::Normal;
                if let Some((id, name)) = target
                    && self.select_id(id, &name)
                {
                    self.focus = Focus::Graph;
                    self.diff = None;
                    self.status = format!("Jumped to {name}");
                }
                return;
            }
            _ => {
                edit_input(&mut self.editor, key);
            }
        }
        if self.editor.text() != before {
            selected = 0;
        }
        self.mode = Mode::Branches { selected };
    }

    /// Search while typing: highlight the matches and select the first one at or
    /// after the commit selected when the search started (wrapping around).
    fn preview_search(&mut self) {
        self.restore_origin();
        self.search = Matcher::new(self.editor.text(), false);
        self.search_hidden = false;
        self.recompute_matches();
        let from = self.selected;
        if let Some(&target) = self
            .matches
            .iter()
            .find(|&&i| i >= from)
            .or(self.matches.first())
        {
            self.focus = Focus::Graph;
            self.select(target);
        }
    }

    /// Back to the selection (and search) from before the search box opened.
    fn restore_origin(&mut self) {
        let Some(o) = &self.search_origin else { return };
        let (selected, offset, focus) = (o.selected, o.offset, o.focus);
        self.select(selected);
        self.offset = offset;
        self.focus = focus;
    }

    fn cancel_search(&mut self) {
        self.restore_origin();
        if let Some(o) = self.search_origin.take() {
            self.search = o.search;
            self.matches = o.matches;
            self.search_hidden = o.hidden;
        }
        self.mode = Mode::Normal;
    }

    /// Position of the selected commit among the matches, if it is one.
    pub fn match_position(&self) -> Option<usize> {
        self.matches.binary_search(&self.selected).ok()
    }

    fn next_match(&mut self, forward: bool, inclusive: bool) {
        if self.matches.is_empty() {
            self.status = match &self.search {
                None => "No active search (press / to search)".into(),
                Some(m) => format!("Pattern not found: {}", m.label()),
            };
            return;
        }
        let cur = self.selected;
        let found = if forward {
            self.matches
                .iter()
                .copied()
                .find(|&i| if inclusive { i >= cur } else { i > cur })
        } else {
            self.matches.iter().rev().copied().find(|&i| i < cur)
        };
        let target = found.unwrap_or_else(|| {
            if forward {
                self.status = "Search hit BOTTOM, continuing at TOP".into();
                self.matches[0]
            } else {
                self.status = "Search hit TOP, continuing at BOTTOM".into();
                *self.matches.last().unwrap()
            }
        });
        self.focus = Focus::Graph;
        self.search_hidden = false;
        self.select(target);
    }
}

/// Editing keys shared by the search box and the branch picker, the same as in
/// track's and monitor's input boxes. Returns false for keys it doesn't handle.
fn edit_input(editor: &mut LineEditor, key: KeyEvent) -> bool {
    let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
    match key.code {
        KeyCode::Backspace => editor.backspace(),
        KeyCode::Delete => editor.delete(),
        KeyCode::Left => editor.left(),
        KeyCode::Right => editor.right(),
        KeyCode::Home => editor.home(),
        KeyCode::End => editor.end(),
        KeyCode::Char('a') if ctrl => editor.home(),
        KeyCode::Char('e') if ctrl => editor.end(),
        KeyCode::Char('u') if ctrl => editor.kill_to_start(),
        KeyCode::Char('w') if ctrl => editor.delete_word(),
        KeyCode::Char(c) if !ctrl => editor.insert(c),
        _ => return false,
    }
    true
}

/// A file to show whole: uncolored at first, and colored once bat is done with it. The
/// lines the commit removed are colored from the text before it, so that they are colored
/// like the lines around them were.
fn file_view(at: FileAt, f: &FileChange, bat: Option<&Path>) -> FileView {
    let colorable = |text: &str| !text.is_empty() && text.len() <= highlight::MAX_COLORED;
    let (lines, note, coloring) = match at.content {
        FileContent::Text(text) => {
            let lines = highlight::plain_lines(&text);
            let coloring = bat
                .filter(|_| colorable(&text))
                .map(|bat| highlight::color(bat, &f.path, text));
            (lines, false, coloring)
        }
        FileContent::Note(text) => (
            vec![SourceLine {
                text,
                spans: Vec::new(),
            }],
            true,
            None,
        ),
    };
    let removed: Vec<(usize, SourceLine)> = at
        .removed
        .iter()
        .map(|r| (r.before, highlight::plain_line(&r.text)))
        .collect();
    // A renamed file's old name picks the language its old text is in
    let old_path = f.old_path.as_deref().unwrap_or(&f.path);
    let removed_coloring = bat
        .zip(at.old_text)
        .filter(|(_, text)| colorable(text))
        .map(|(bat, text)| {
            let old = at.removed.iter().map(|r| r.old).collect();
            (highlight::color(bat, old_path, text), old)
        });
    FileView {
        max_width: widest(lines.iter()),
        removed_width: widest(removed.iter().map(|(_, l)| l)),
        lines,
        marks: at.marks,
        removed,
        before: at.before,
        note,
        coloring,
        removed_coloring,
        colored: false,
        removed_colored: false,
    }
}

/// The width of the widest of `lines`, in display columns: CJK text is twice as wide as
/// its characters.
fn widest<'a>(lines: impl Iterator<Item = &'a SourceLine>) -> usize {
    lines
        .map(|l| ratatui::text::Line::raw(l.text.as_str()).width())
        .max()
        .unwrap_or(0)
}

/// A diff line's number in the file after the commit, or before it.
fn line_no(line: &DiffLine, before: bool) -> Option<usize> {
    let n = if before { line.old_no } else { line.new_no };
    n.map(|n| n as usize)
}

/// Where the whole file starts, for the diff scrolled to `scroll`: the first diff line on
/// screen that is in the file stays on its screen row.
fn file_scroll_for(lines: &[DiffLine], scroll: usize, file: &FileView, changes: bool) -> usize {
    lines
        .iter()
        .skip(scroll)
        .enumerate()
        .find_map(|(row, l)| {
            let i = line_no(l, file.before)?.checked_sub(1)?;
            Some(file.row_of_line(i, changes).saturating_sub(row))
        })
        .unwrap_or(0)
}

/// Where the diff starts, for the whole file scrolled to `scroll`: the first diff line at
/// or below the file's top line, on the row it had in the file (at most a third of `page`
/// down); past the last change, the end of the diff.
fn diff_scroll_for(
    lines: &[DiffLine],
    scroll: usize,
    file: &FileView,
    changes: bool,
    page: usize,
) -> usize {
    let top = file.line_of_row(scroll, changes);
    lines
        .iter()
        .enumerate()
        .find_map(|(i, l)| {
            let n = line_no(l, file.before)?;
            (n > top).then(|| {
                let row = file.row_of_line(n - 1, changes).saturating_sub(scroll);
                i.saturating_sub(row.min(page / 3))
            })
        })
        .unwrap_or_else(|| lines.len().saturating_sub(page))
}

/// What the search box restores on cancel.
struct SearchOrigin {
    selected: usize,
    offset: usize,
    focus: Focus,
    search: Option<Matcher>,
    matches: Vec<usize>,
    hidden: bool,
}

/// Commits whose message, author, email, hash or ref names match the search,
/// in graph order.
pub fn find_matches(snap: &Snapshot, search: &Matcher) -> Vec<usize> {
    snap.commits
        .iter()
        .enumerate()
        .filter(|(_, c)| {
            search.is_match(&c.summary)
                || search.is_match(&c.body)
                || search.is_match(&c.author)
                || search.is_match(&c.email)
                || search.is_match(&c.id.to_string())
                || snap
                    .refs
                    .get(&c.id)
                    .is_some_and(|ls| ls.iter().any(|l| search.is_match(&l.name)))
        })
        .map(|(i, _)| i)
        .collect()
}

/// The picker's refs whose name matches `filter`, a pattern like the search's (regex,
/// smart case, an invalid one matched literally); all of them when it is empty.
pub fn branch_matches(snap: &Snapshot, filter: &str) -> Vec<usize> {
    let matcher = Matcher::new(filter, false);
    snap.branches
        .iter()
        .enumerate()
        .filter(|(_, b)| matcher.as_ref().is_none_or(|m| m.is_match(&b.label.name)))
        .map(|(i, _)| i)
        .collect()
}

/// Whether (x, y) lies in `r`, excluding a border of `border` cells.
fn inside(r: Rect, x: u16, y: u16, border: u16) -> bool {
    x >= r.x + border
        && x + border < r.x + r.width
        && y >= r.y + border
        && y + border < r.y + r.height
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::repo::testing::{commit, flow_repo, scratch_dir, with_branches};
    use crate::repo::{BranchEntry, RefLabel};

    fn app(name: &str) -> (std::path::PathBuf, App) {
        let (dir, repo) = flow_repo(name);
        let opts = LoadOptions {
            all: true,
            limit: 1000,
            primary: None,
            compact: true,
            stash: false,
        };
        (dir, App::new(repo, opts).unwrap())
    }

    fn press(app: &mut App, code: KeyCode) {
        app.on_key(KeyEvent::new(code, KeyModifiers::NONE));
    }

    fn type_text(app: &mut App, text: &str) {
        text.chars().for_each(|c| press(app, KeyCode::Char(c)));
    }

    fn add_filter(app: &mut App, pattern: &str) {
        press(app, KeyCode::Char('&'));
        type_text(app, pattern);
        press(app, KeyCode::Enter);
    }

    fn summaries(app: &App) -> Vec<&str> {
        app.snap
            .commits
            .iter()
            .map(|c| c.summary.as_str())
            .collect()
    }

    fn selected(app: &App) -> &str {
        &app.snap.commits[app.selected].summary
    }

    #[test]
    fn file_filter_scans_then_shows_and_esc_removes_it() {
        let (dir, mut app) = app("app-filter");
        assert_eq!(selected(&app), "c4"); // HEAD
        // The box opens at once; changed files are scanned between frames
        add_filter(&mut app, "readme");
        assert!(app.filter_pending);
        assert_eq!(app.scan_progress(), (0, 8));
        assert_eq!(app.snap.commits.len(), 8);
        while app.work(Duration::from_millis(1)) {}
        assert!(!app.filter_pending);
        assert_eq!(summaries(&app), ["Merge branch 'feature'", "f2", "c1"]);
        // The selected commit (c4) is hidden: the nearest one shown below it instead
        assert_eq!(selected(&app), "Merge branch 'feature'");
        press(&mut app, KeyCode::Char('H'));
        assert_eq!(
            app.status,
            "HEAD is hidden by the filter; showing the nearest commit below it"
        );
        // A hidden branch from the picker (a regex): its nearest commit shown
        press(&mut app, KeyCode::Char('b'));
        type_text(&mut app, "^w");
        press(&mut app, KeyCode::Enter);
        assert_eq!(selected(&app), "c1"); // w1 -> c3 -> c2 -> c1
        assert!(app.status.starts_with("wip is hidden by the filter"));

        // Once scanned, filters apply at once; they stack, and `!` excludes
        press(&mut app, KeyCode::Esc);
        assert_eq!(app.status, "Filter removed: readme");
        add_filter(&mut app, "readme|notes");
        assert_eq!(
            summaries(&app),
            ["w1", "Merge branch 'feature'", "f2", "c1"]
        );
        add_filter(&mut app, "!notes");
        assert_eq!(summaries(&app), ["Merge branch 'feature'", "f2", "c1"]);

        // esc: search highlights first, then back to the commits, then the newest filter
        press(&mut app, KeyCode::Char('/'));
        // Anchored: "f2" alone also matches inside commit hashes
        type_text(&mut app, "^f2$");
        press(&mut app, KeyCode::Enter);
        app.focus = Focus::Files;
        press(&mut app, KeyCode::Esc);
        assert!(app.search_hidden && app.filters.len() == 2);
        press(&mut app, KeyCode::Esc);
        assert!(app.focus == Focus::Graph && app.filters.len() == 2);
        press(&mut app, KeyCode::Esc);
        assert_eq!(app.status, "Filter removed: !notes");
        assert_eq!(app.snap.commits.len(), 4);
        // The search follows what is shown
        assert_eq!(app.matches, [2]);

        // An empty enter removes them all
        add_filter(&mut app, "");
        assert_eq!(app.status, "All filters cleared");
        assert_eq!(app.snap.commits.len(), 8);
        // A lone `!` has nothing to hide
        add_filter(&mut app, "!");
        assert_eq!(app.status, "Empty pattern");
        assert!(app.filters.is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn picker_filters_with_a_regex() {
        let entry = |name: &str| BranchEntry {
            label: RefLabel {
                name: name.into(),
                kind: RefKind::Local,
            },
            target: Oid::ZERO_SHA1,
        };
        let snap = with_branches(
            [
                "main",
                "origin/main",
                "release/1.0",
                "v1.2.3",
                "feature/c++",
            ]
            .map(entry)
            .to_vec(),
        );
        let names = |filter: &str| -> Vec<&str> {
            branch_matches(&snap, filter)
                .into_iter()
                .map(|i| snap.branches[i].label.name.as_str())
                .collect()
        };
        assert_eq!(names("").len(), 5);
        assert_eq!(names("^origin/"), ["origin/main"]);
        assert_eq!(names("main$"), ["main", "origin/main"]);
        assert_eq!(names(r"^v\d"), ["v1.2.3"]);
        // Smart case, and an invalid regex is matched literally
        assert_eq!(names("MAIN"), Vec::<&str>::new());
        assert_eq!(names("c++"), ["feature/c++"]);
    }

    /// A repository whose HEAD commit changes line 30 of a 60-line file and removes its
    /// line 45, and changes README.md.
    fn code_app(name: &str) -> (std::path::PathBuf, App) {
        let dir = scratch_dir(name);
        let repo = Repository::init(&dir).unwrap();
        let lines = |f: &dyn Fn(usize) -> Option<String>| -> String {
            (1..=60).filter_map(f).map(|l| l + "\n").collect()
        };
        let before = lines(&|i| Some(format!("line {i}")));
        let after = lines(&|i| match i {
            30 => Some("line 30 changed".into()),
            45 => None,
            i => Some(format!("line {i}")),
        });
        let c1 = commit(
            &repo,
            &[],
            &[("src/a.rs", Some(&before)), ("README.md", Some("readme\n"))],
            1,
            "c1",
        );
        let c2 = commit(
            &repo,
            &[c1],
            &[
                ("src/a.rs", Some(&after)),
                ("README.md", Some("readme v2\n")),
            ],
            2,
            "c2",
        );
        repo.branch("main", &repo.find_commit(c2).unwrap(), true)
            .unwrap();
        repo.set_head("refs/heads/main").unwrap();
        let opts = LoadOptions {
            all: true,
            limit: 1000,
            primary: None,
            compact: true,
            stash: false,
        };
        let mut app = App::new(repo, opts).unwrap();
        // Uncolored: these tests don't depend on bat
        app.bat = None;
        (dir, app)
    }

    /// Draws a frame (so the panes have sizes) and returns the screen's rows.
    fn draw(
        app: &mut App,
        term: &mut ratatui::Terminal<ratatui::backend::TestBackend>,
    ) -> Vec<String> {
        term.draw(|f| crate::ui::draw(f, app)).unwrap();
        let buf = term.backend().buffer();
        (0..buf.area.height)
            .map(|y| (0..buf.area.width).map(|x| buf[(x, y)].symbol()).collect())
            .collect()
    }

    #[test]
    fn f_shows_the_whole_file_with_numbers_marks_and_go_to_line() {
        use ratatui::Terminal;
        use ratatui::backend::TestBackend;
        let (dir, mut app) = code_app("app-whole-file");
        let mut term = Terminal::new(TestBackend::new(100, 40)).unwrap();
        assert_eq!(selected(&app), "c2");
        let files: Vec<&str> = app
            .detail
            .as_ref()
            .unwrap()
            .files
            .iter()
            .map(|f| f.path.as_str())
            .collect();
        assert_eq!(files, ["README.md", "src/a.rs"]);
        // The diff of src/a.rs
        app.focus = Focus::Files;
        app.file_selected = 1;
        press(&mut app, KeyCode::Enter);
        draw(&mut app, &mut term);
        // The whole file's own keys say where they work
        press(&mut app, KeyCode::Char('#'));
        assert_eq!(app.status, "#, : and d work in the whole file (f)");

        // f: the whole file, numbered, its first lines on screen where the diff showed them
        // (the diff's 4 header lines and the hunk header come first, then line 27)
        assert_eq!(app.diff.as_ref().unwrap().lines[5].text, " line 27");
        press(&mut app, KeyCode::Char('f'));
        assert!(app.whole_file() && app.focus == Focus::Diff);
        assert_eq!(app.status, "Install bat for syntax colors (see the README)");
        assert_eq!(app.diff.as_ref().unwrap().scroll, 27 - 1 - 5);
        let screen = draw(&mut app, &mut term);
        assert!(
            screen
                .iter()
                .any(|r| r.contains("src/a.rs  [2/2]  whole file"))
        );
        let row = |screen: &[String], text: &str| -> String {
            screen
                .iter()
                .find(|r| r.contains(text))
                .cloned()
                .unwrap_or_default()
        };
        assert!(
            row(&screen, "line 30 changed").starts_with("│ 30 │ line 30 changed"),
            "{screen:?}"
        );

        // # hides the numbers, and shows them again
        press(&mut app, KeyCode::Char('#'));
        let screen = draw(&mut app, &mut term);
        assert!(row(&screen, "line 30 changed").starts_with("│line 30 changed"));
        press(&mut app, KeyCode::Char('#'));

        // d shows what the commit changed: the old line 30, red and without a number,
        // right above what it was changed to
        press(&mut app, KeyCode::Char('d'));
        let screen = draw(&mut app, &mut term);
        assert!(
            row(&screen, "line 29").starts_with("│ 29 │ line 29"),
            "{screen:?}"
        );
        let y = screen
            .iter()
            .position(|r| r.starts_with("│    ▌ line 30 "))
            .expect("the old line 30");
        assert!(screen[y + 1].starts_with("│ 30 ▌ line 30 changed"));
        // Red without bat's colors, and dim, unlike the file's own lines
        let cell = &term.backend().buffer()[(7, y as u16)];
        assert_eq!(
            (cell.symbol(), cell.fg),
            ("l", ratatui::style::Color::LightRed)
        );
        let dim = |x: u16, y: usize| {
            let cell = &term.backend().buffer()[(x, y as u16)];
            cell.modifier.contains(ratatui::style::Modifier::DIM)
        };
        assert!(dim(7, y) && !dim(7, y + 1));
        assert!(screen.iter().any(|r| r.contains("whole file · changes")));
        // Copied text leaves the numbers out, and has the removed lines shown
        let sel = Selection::new(Pane::Diff, (29, 0));
        assert_eq!(app.selection_row_text(&sel, 29).as_deref(), Some("line 30"));
        assert_eq!(
            app.selection_row_text(&sel, 30).as_deref(),
            Some("line 30 changed")
        );

        // : goes to a line, in the middle of the view; the 2 removed lines above line 45
        // (the old line 30, and the old line 45 right above it) are rows too
        press(&mut app, KeyCode::Char(':'));
        assert!(matches!(app.mode, Mode::Goto));
        type_text(&mut app, "45");
        press(&mut app, KeyCode::Enter);
        let screen = draw(&mut app, &mut term);
        assert_eq!(app.diff.as_ref().unwrap().scroll, 46 - app.page / 2);
        let y = screen
            .iter()
            .position(|r| r.starts_with("│ 45 │ line 46"))
            .expect("line 45");
        assert!(screen[y - 1].starts_with("│    ▌ line 45 "), "{screen:?}");
        for (text, status) in [
            ("500", "Line 500 is past the end (last is 59)"),
            ("0", "Invalid line number: 0"),
            ("x", "Invalid line number: x"),
        ] {
            press(&mut app, KeyCode::Char(':'));
            type_text(&mut app, text);
            press(&mut app, KeyCode::Enter);
            assert_eq!(app.status, status);
        }

        // d keeps the line at the top: G puts the last line there, on row 60 with the 2
        // removed lines and on row 58 without them
        press(&mut app, KeyCode::Char('G'));
        assert_eq!(app.diff.as_ref().unwrap().scroll, 60);
        press(&mut app, KeyCode::Char('d'));
        assert_eq!(app.diff.as_ref().unwrap().scroll, 58);
        press(&mut app, KeyCode::Char('d'));
        assert_eq!(app.diff.as_ref().unwrap().scroll, 60);

        // tab: the next file, still whole, its old line above the new one (and the bat
        // hint isn't repeated)
        press(&mut app, KeyCode::Tab);
        assert!(app.whole_file());
        assert_eq!(app.diff.as_ref().unwrap().file_index, Some(0));
        let screen = draw(&mut app, &mut term);
        let y = screen
            .iter()
            .position(|r| r.contains("  1 ▌ readme v2"))
            .expect("readme v2");
        assert!(screen[y - 1].contains("    ▌ readme "), "{screen:?}");
        assert!(app.status.is_empty());

        // f again: back to the diff
        press(&mut app, KeyCode::Char('f'));
        assert!(!app.whole_file());
        // The whole commit's diff has no single file to show
        press(&mut app, KeyCode::Esc);
        press(&mut app, KeyCode::Char('D'));
        press(&mut app, KeyCode::Char('f'));
        assert_eq!(
            app.status,
            "f shows one file whole: pick one with tab first"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn removed_lines_get_rows_where_they_were() {
        // a B c e new f, after b was changed to B, d removed, and g removed at the end
        let file = FileView {
            lines: ["a", "B", "c", "e", "new", "f"]
                .into_iter()
                .map(highlight::plain_line)
                .collect(),
            marks: Vec::new(),
            removed: [(1, "b"), (3, "d"), (6, "g")]
                .into_iter()
                .map(|(i, s)| (i, highlight::plain_line(s)))
                .collect(),
            max_width: 3,
            removed_width: 1,
            before: false,
            note: false,
            coloring: None,
            removed_coloring: None,
            colored: false,
            removed_colored: false,
        };
        let shown: Vec<&str> = (0..file.rows(true))
            .map(|r| file.row_text(r, true).unwrap())
            .collect();
        assert_eq!(shown, ["a", "b", "B", "c", "d", "e", "new", "f", "g"]);
        assert_eq!(file.row(4, true), FileRow::Removed(1));
        let rows: Vec<usize> = (0..6).map(|i| file.row_of_line(i, true)).collect();
        assert_eq!(rows, [0, 2, 3, 5, 6, 7]);
        // A removed line goes with the line it came before; at the end, the last line
        let lines: Vec<usize> = (0..9).map(|r| file.line_of_row(r, true)).collect();
        assert_eq!(lines, [0, 1, 1, 2, 3, 3, 4, 5, 5]);
        assert_eq!(file.row_text(9, true), None);
        // Without d, a row is a line
        assert_eq!(file.rows(false), 6);
        assert_eq!(file.row(4, false), FileRow::Line(4));
        assert_eq!(
            (file.row_of_line(4, false), file.line_of_row(4, false)),
            (4, 4)
        );
        assert_eq!(file.row_text(4, false), Some("new"));
    }

    #[test]
    fn bat_colors_the_whole_file_in_the_background() {
        let (dir, mut app) = code_app("app-bat");
        app.bat = highlight::find_bat();
        if app.bat.is_none() {
            return; // bat isn't installed here
        }
        app.focus = Focus::Files;
        app.file_selected = 1;
        press(&mut app, KeyCode::Char('f'));
        assert!(app.whole_file() && app.status.is_empty());
        // Shown uncolored at once, colored once bat is done
        let colored = |app: &App| {
            let file = app.diff.as_ref().unwrap().file.as_ref().unwrap();
            file.lines.iter().any(|l| !l.spans.is_empty())
        };
        assert!(!colored(&app));
        let start = Instant::now();
        while app.work(Duration::from_millis(1)) && start.elapsed() < Duration::from_secs(10) {
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(colored(&app));
        let file = app.diff.as_ref().unwrap().file.as_ref().unwrap();
        assert_eq!(file.lines[29].text, "line 30 changed");
        // The removed lines too, colored from the text before the commit
        assert!(file.colored && file.removed_colored);
        let old = &file.removed[0].1;
        assert_eq!(old.text, "line 30");
        let &(at, _, style) = old.spans.first().expect("the old line 30 colored");
        let fg = style.fg.expect("a color");
        // d shows them with those colors rather than red
        use ratatui::Terminal;
        use ratatui::backend::TestBackend;
        let mut term = Terminal::new(TestBackend::new(100, 40)).unwrap();
        press(&mut app, KeyCode::Char('d'));
        let screen = draw(&mut app, &mut term);
        let y = screen
            .iter()
            .position(|r| r.starts_with("│    ▌ line 30 "))
            .expect("the old line 30");
        let cell = &term.backend().buffer()[(7 + at as u16, y as u16)];
        assert_eq!(cell.fg, fg);
        assert!(cell.modifier.contains(ratatui::style::Modifier::DIM));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
