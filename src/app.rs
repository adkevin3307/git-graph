use std::path::{Path, PathBuf};
use std::sync::mpsc::{Receiver, TryRecvError};
use std::time::{Duration, Instant};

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
    self, CommitDetail, DiffLine, FileAt, FileContent, LoadOptions, Mark, RefKind, RefLabel,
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
    /// Help overlay, scrolled down by `scroll` lines.
    Help {
        scroll: u16,
    },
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
    /// The file shown, in the file list.
    pub file_index: usize,
    /// The file as of the commit, shown whole instead of the diff (`f`).
    pub file: Option<FileView>,
    /// Files are shown whole (`f`): moving to another file keeps showing them whole.
    pub wants_whole: bool,
    /// The commit leaves the file as it was (`a` lists those too): without a diff, it is
    /// shown whole either way.
    pub unchanged: bool,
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
    /// The file list shows all the commit's files (`a`), not only the ones it changes.
    pub all_files: bool,
    pub file_selected: usize,
    pub diff: Option<DiffView>,
    /// The active search and the commits it matches, in graph order.
    pub search: Option<Matcher>,
    pub matches: Vec<usize>,
    /// Esc hides the search highlights (like vim's :noh); n / N show them again.
    pub search_hidden: bool,
    /// The searches in the panes beside the commit list: the commit's details, its
    /// files, and the diff or whole file (`/` searches the pane that has focus).
    pub detail_search: Option<PaneSearch>,
    pub files_search: Option<PaneSearch>,
    pub diff_search: Option<PaneSearch>,
    /// The pane the search box searches: the one that had focus when it opened.
    pub search_pane: Focus,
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
    /// Rows the branch picker's list shows, a page for PgUp/PgDn (set when it is drawn).
    pub picker_page: usize,
    /// How far the branch picker's list is scrolled sideways (←/→), in columns.
    pub picker_hscroll: usize,
    /// Largest useful `picker_hscroll`, from the last draw.
    pub picker_hmax: usize,
    /// Where each pane's text was drawn last frame (for mouse selection).
    pub panes: Vec<PaneLayout>,
    /// Text being selected with the mouse.
    pub selection: Option<Selection>,
}

impl App {
    #[cfg(test)]
    pub fn new(repo: Repository, opts: LoadOptions) -> anyhow::Result<Self> {
        let snap = repo::load(&repo, &opts)?;
        Ok(Self::with_history(repo, opts, snap))
    }

    /// The app for a history already read (see [`repo::load`]).
    pub fn with_history(repo: Repository, opts: LoadOptions, snap: Snapshot) -> Self {
        let mut app = App {
            repo,
            opts,
            snap,
            selected: 0,
            offset: 0,
            focus: Focus::Graph,
            mode: Mode::Normal,
            detail: None,
            all_files: false,
            file_selected: 0,
            diff: None,
            search: None,
            matches: Vec::new(),
            search_hidden: false,
            detail_search: None,
            files_search: None,
            diff_search: None,
            search_pane: Focus::Graph,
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
            picker_page: 0,
            picker_hscroll: 0,
            picker_hmax: 0,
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
        app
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
                    // details and an open file of it no longer apply
                    self.detail = None;
                    if self.diff.is_some() {
                        self.close_diff();
                    }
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
        let id = self.snap.commits.get(self.selected).map(|c| c.id);
        self.detail = id.and_then(|id| repo::detail(&self.repo, id).ok());
        if self.all_files
            && let Some(d) = &mut self.detail
        {
            match repo::all_files(&self.repo, d.id, &d.files) {
                Ok(files) => d.files = files,
                Err(e) => self.status = format!("Can't list the files: {e:#}"),
            }
        }
    }

    /// a: the file list shows all the commit's files, or only the changed ones again. The
    /// file selected, or shown in place of the commits, stays so while it is listed.
    fn toggle_all_files(&mut self) {
        self.all_files = !self.all_files;
        let shown = self.diff.as_ref().map(|d| d.file_index);
        let path = self
            .detail
            .as_ref()
            .and_then(|d| d.files.get(shown.unwrap_or(self.file_selected)))
            .map(|f| f.raw_path.clone());
        let scroll = self.commit_scroll;
        self.load_detail();
        self.commit_scroll = scroll;
        let Some(detail) = &self.detail else { return };
        let found = path.and_then(|p| detail.files.iter().position(|f| f.raw_path == p));
        match (shown, found) {
            // Still listed, where the diff's title says
            (Some(_), Some(i)) => {
                self.file_selected = i;
                let title = file_title(detail, i);
                if let Some(d) = &mut self.diff {
                    d.file_index = i;
                    d.title = title;
                }
            }
            // A file the commit doesn't change, no longer listed: back to the list
            (Some(_), None) => self.close_diff(),
            (_, Some(i)) => self.file_selected = i,
            (_, None) => {}
        }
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
        let Some(colors) = &file.coloring else {
            return false;
        };
        match colors.try_recv() {
            Ok(lines) => {
                // The same text as shown so far, now with colors
                file.lines = lines;
                file.coloring = None;
                false
            }
            Err(TryRecvError::Empty) => true,
            // bat failed: the file stays uncolored
            Err(TryRecvError::Disconnected) => {
                file.coloring = None;
                false
            }
        }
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
        // ctrl + wheel scrolls faster, as in track and monitor.
        let lines = if ev.modifiers.contains(KeyModifiers::CONTROL) {
            15
        } else {
            3
        };
        // The branch picker: the wheel moves the selection, and sideways scrolls the list
        if let Mode::Branches { selected } = self.mode {
            let last = branch_matches(&self.snap, self.editor.text())
                .len()
                .saturating_sub(1);
            let selected = match ev.kind {
                MouseEventKind::ScrollDown => (selected + lines as usize).min(last),
                MouseEventKind::ScrollUp => selected.saturating_sub(lines as usize),
                MouseEventKind::ScrollRight => {
                    self.picker_hscroll_by(HSTEP as isize);
                    selected
                }
                MouseEventKind::ScrollLeft => {
                    self.picker_hscroll_by(-(HSTEP as isize));
                    selected
                }
                _ => selected,
            };
            self.mode = Mode::Branches { selected };
            return;
        }
        if !matches!(self.mode, Mode::Normal) {
            return;
        }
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
                // Click a file to open it in place of the graph, or to show it instead of
                // the one open
                let i = self.files_offset + (ev.row - self.files_area.y - 1) as usize;
                if self.detail.as_ref().is_some_and(|d| i < d.files.len()) {
                    self.file_selected = i;
                    self.open_diff(i);
                    if self.diff.is_some() {
                        self.focus = Focus::Diff;
                    }
                }
            }
            // An open file keeps the focus until esc closes it
            MouseEventKind::Down(_)
                if self.diff.is_none() && inside(self.commit_area, ev.column, ev.row, 0) =>
            {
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

    /// Scrolls the branch picker's list sideways, within its longest row.
    fn picker_hscroll_by(&mut self, delta: isize) {
        let max = self.picker_hmax;
        self.picker_hscroll = self
            .picker_hscroll
            .min(max)
            .saturating_add_signed(delta)
            .min(max);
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

    /// → : move focus to the next pane (graph → commit → files), stopping at the files: a
    /// file opens with enter. While one is open, ← and → scroll it instead.
    fn focus_right(&mut self) {
        self.focus = match self.focus {
            Focus::Graph => Focus::Commit,
            Focus::Commit | Focus::Files | Focus::Diff => Focus::Files,
        };
    }

    /// ← : move focus to the previous pane (files → commit → graph).
    fn focus_left(&mut self) {
        self.focus = match self.focus {
            Focus::Files | Focus::Diff => Focus::Commit,
            Focus::Commit | Focus::Graph => Focus::Graph,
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
        }
    }

    fn key_normal(&mut self, key: KeyEvent) {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let half = (self.page / 2).max(1) as isize;
        self.status.clear();
        // Of ctrl or alt with a character, only ctrl-c (quit) and ctrl-d/u/f/b (paging)
        let own = ctrl && matches!(key.code, KeyCode::Char('c' | 'd' | 'u' | 'f' | 'b'));
        if chord(&key) && !own {
            return;
        }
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
                    self.open_diff(self.file_selected);
                    if self.diff.is_some() {
                        self.focus = Focus::Diff;
                    }
                }
            },
            // The selected file whole, as of the commit
            KeyCode::Char('f') if self.focus == Focus::Files => {
                self.open_diff(self.file_selected);
                if let Some(d) = &mut self.diff {
                    // A file the commit doesn't change is whole already
                    if d.file.is_some() {
                        d.wants_whole = true;
                    } else {
                        self.toggle_file();
                    }
                    self.focus = Focus::Diff;
                }
            }
            // Esc first hides the search highlights of the pane that has focus (n / N show
            // them again), then in the commits removes the newest file filter. It leaves the
            // focus where it is.
            KeyCode::Esc
                if self.focus == Focus::Graph && self.search.is_some() && !self.search_hidden =>
            {
                self.search_hidden = true
            }
            KeyCode::Esc if self.pane_search(self.focus).is_some_and(|s| !s.hidden) => {
                self.hide_pane_search(self.focus)
            }
            KeyCode::Esc if self.focus == Focus::Graph => {
                if let Some(removed) = self.filters.pop() {
                    self.filters_changed();
                    self.status = format!("Filter removed: {}", removed.label());
                }
            }
            KeyCode::Char('a') => self.toggle_all_files(),
            KeyCode::Char('/') => self.open_search(),
            KeyCode::Char('n') => self.search_next(true),
            KeyCode::Char('N') => self.search_next(false),
            // The file filter box; changed files are scanned while it is open
            KeyCode::Char('&') => {
                self.editor.clear();
                self.mode = Mode::Filter;
            }
            KeyCode::Char('b') => {
                self.editor.clear();
                self.picker_hscroll = 0;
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
            KeyCode::Char('y') => self.yank(),
            KeyCode::Char('r') => self.refresh(),
            _ => {}
        }
    }

    /// Keys while a file is open in place of the graph, its diff or the whole file. It
    /// keeps the focus until esc closes it, back to the file list beside it.
    fn key_diff(&mut self, key: KeyEvent, ctrl: bool, half: isize) {
        match key.code {
            KeyCode::Tab => return self.cycle_diff_file(1),
            KeyCode::BackTab => return self.cycle_diff_file(-1),
            KeyCode::Char('z') => return self.diff_maximized = !self.diff_maximized,
            // Esc first hides the search highlights
            KeyCode::Esc if self.pane_search(self.focus).is_some_and(|s| !s.hidden) => {
                return self.hide_pane_search(self.focus);
            }
            // then leaves zen (z), and only then closes the diff
            KeyCode::Esc if self.diff_fullscreen() => return self.diff_maximized = false,
            KeyCode::Esc => return self.close_diff(),
            // The search is in the diff or the whole file
            KeyCode::Char('/') => return self.open_search(),
            KeyCode::Char('n') => return self.search_next(true),
            KeyCode::Char('N') => return self.search_next(false),
            KeyCode::Char('q') => self.quit = true,
            KeyCode::Char('c') if ctrl => self.quit = true,
            KeyCode::Char('?') => self.mode = Mode::Help { scroll: 0 },
            KeyCode::Char('y') => self.yank(),
            KeyCode::Char('r') => return self.refresh(),
            KeyCode::Char('a') => return self.toggle_all_files(),
            // Not ctrl-f, which pages down
            KeyCode::Char('f') if !ctrl => return self.toggle_file(),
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
            KeyCode::Left | KeyCode::Char('h') => self.hscroll(-(HSTEP as isize)),
            KeyCode::Right | KeyCode::Char('l') => self.hscroll(HSTEP as isize),
            KeyCode::Char('H') => self.hscroll(-wide),
            KeyCode::Char('L') => self.hscroll(wide),
            KeyCode::Home => self.hscroll(isize::MIN / 2),
            KeyCode::End => self.hscroll(isize::MAX / 2),
            _ => {}
        }
    }

    /// Next/previous file in the diff, wrapping around at either end.
    fn cycle_diff_file(&mut self, delta: isize) {
        let n = self.detail.as_ref().map_or(0, |d| d.files.len()) as isize;
        let Some(i) = self.diff.as_ref().map(|d| d.file_index) else {
            return;
        };
        if n == 0 {
            return;
        }
        self.goto_diff_file((i as isize + delta).rem_euclid(n) as usize);
    }

    fn goto_diff_file(&mut self, j: usize) {
        if self.diff.as_ref().map(|d| d.file_index) != Some(j) {
            self.file_selected = j;
            self.open_diff(j);
        }
    }

    /// The diff of file `i` of the list.
    fn open_diff(&mut self, i: usize) {
        // Moving to another file keeps showing files whole once f asked for it
        let wants_whole = self.diff.as_ref().is_some_and(|d| d.wants_whole);
        let Some(detail) = &self.detail else { return };
        let Some(f) = detail.files.get(i) else { return };
        let title = file_title(detail, i);
        // A file the commit leaves as it was has no diff: it is shown whole
        let unchanged = f.status == repo::UNCHANGED;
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
                    file_index: i,
                    file: None,
                    wants_whole,
                    unchanged,
                });
                if wants_whole || unchanged {
                    self.show_whole();
                }
            }
            Err(e) => self.status = format!("Diff failed: {e:#}"),
        }
    }

    /// A file is shown whole (`f`) in place of its diff.
    pub fn whole_file(&self) -> bool {
        self.diff.as_ref().is_some_and(|d| d.file.is_some())
    }

    /// f: the diff's file shown whole, as of the commit, or back to its diff, and the next
    /// files the same way (a file the commit doesn't change has no diff). Either way the
    /// lines that were on screen stay in view.
    fn toggle_file(&mut self) {
        let (page, changes) = (self.page, self.show_changes);
        let Some(d) = self.diff.as_mut() else { return };
        if d.file.is_none() {
            self.show_whole();
            if let Some(d) = self.diff.as_mut() {
                d.wants_whole = d.file.is_some();
            }
            return;
        }
        if d.unchanged {
            self.status = "The commit doesn't change this file: it has no diff".into();
            return;
        }
        if let Some(file) = d.file.take() {
            d.scroll = diff_scroll_for(&d.lines, d.scroll, &file, changes, page);
            d.wants_whole = false;
        }
    }

    /// Shows the diff's file whole, as of the commit, with the lines that were on screen
    /// still in view.
    fn show_whole(&mut self) {
        let changes = self.show_changes;
        let Some(d) = self.diff.as_mut() else { return };
        let file = self
            .detail
            .as_ref()
            .and_then(|detail| Some((detail.id, detail.files.get(d.file_index)?)));
        let Some((id, f)) = file else { return };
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
        let view = file_view(at, &f.path, self.bat.as_deref());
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
                if self.search_pane != Focus::Graph {
                    let pane = self.search_pane;
                    if text.trim().is_empty() {
                        // An empty search clears it.
                        if let Some(at) = self.search_origin.as_ref().map(|o| o.pane_at) {
                            self.set_pane_at(pane, at);
                        }
                        if let Some(slot) = self.pane_search_mut(pane) {
                            *slot = None;
                        }
                    } else if let Some(s) = self.pane_search(pane).filter(|s| s.rows.is_empty()) {
                        self.status = format!("Pattern not found: {}", s.matcher.label());
                    }
                    self.search_origin = None;
                    return;
                }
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

    /// Keys in the branch picker: the filter is edited like the search box, ↑/↓ select,
    /// PgUp/PgDn (ctrl-b/f) a page up or down, ←/→ scroll the list sideways rather than
    /// move the cursor, enter jumps, and esc (or ctrl-c) cancels.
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
            KeyCode::PageDown | KeyCode::Char('f') if key.code == KeyCode::PageDown || ctrl => {
                selected = (selected + self.picker_page.max(1)).min(visible.len().saturating_sub(1))
            }
            KeyCode::PageUp | KeyCode::Char('b') if key.code == KeyCode::PageUp || ctrl => {
                selected = selected.saturating_sub(self.picker_page.max(1))
            }
            KeyCode::Left => self.picker_hscroll_by(-(HSTEP as isize)),
            KeyCode::Right => self.picker_hscroll_by(HSTEP as isize),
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
        if self.search_pane != Focus::Graph {
            return self.preview_pane_search();
        }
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
        if self.search_pane != Focus::Graph {
            return self.cancel_pane_search();
        }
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

    /// `/`: the search box, for the pane that has focus.
    fn open_search(&mut self) {
        self.search_pane = self.focus;
        self.search_origin = Some(SearchOrigin {
            selected: self.selected,
            offset: self.offset,
            focus: self.focus,
            search: self.search.clone(),
            matches: self.matches.clone(),
            hidden: self.search_hidden,
            pane_search: self.pane_search(self.focus).cloned(),
            pane_at: self.pane_at(self.focus),
        });
        self.editor.clear();
        self.mode = Mode::Search;
    }

    /// n / N: the next or previous match in the pane that has focus.
    fn search_next(&mut self, forward: bool) {
        match self.focus {
            Focus::Graph => self.next_match(forward, false),
            pane => self.pane_jump(
                pane,
                if forward {
                    PaneJump::Next
                } else {
                    PaneJump::Prev
                },
            ),
        }
    }

    /// The search in `pane`, one of those beside the commit list.
    pub fn pane_search(&self, pane: Focus) -> Option<&PaneSearch> {
        match pane {
            Focus::Commit => self.detail_search.as_ref(),
            Focus::Files => self.files_search.as_ref(),
            Focus::Diff => self.diff_search.as_ref(),
            Focus::Graph => None,
        }
    }

    fn pane_search_mut(&mut self, pane: Focus) -> Option<&mut Option<PaneSearch>> {
        match pane {
            Focus::Commit => Some(&mut self.detail_search),
            Focus::Files => Some(&mut self.files_search),
            Focus::Diff => Some(&mut self.diff_search),
            Focus::Graph => None,
        }
    }

    /// What `pane` shows, a row per line: the commit's details (wrapped when drawn), its
    /// files, or the diff or whole file (with `d`, the lines the commit removed too).
    pub fn pane_text(&self, pane: Focus) -> Vec<String> {
        match pane {
            Focus::Commit => crate::ui::commit_lines(self).iter().map(plain).collect(),
            Focus::Files => self
                .detail
                .as_ref()
                .map_or_else(Vec::new, |d| d.files.iter().map(file_row_text).collect()),
            Focus::Diff => {
                let Some(d) = &self.diff else {
                    return Vec::new();
                };
                let changes = self.show_changes;
                match &d.file {
                    Some(file) if file.note => file.lines.iter().map(|l| l.text.clone()).collect(),
                    Some(file) => (0..file.rows(changes))
                        .map(|row| match file.row(row, changes) {
                            FileRow::Line(i) => file.lines[i].text.clone(),
                            FileRow::Removed(j) => file.removed[j].1.text.clone(),
                        })
                        .collect(),
                    None => d.lines.iter().map(|l| l.text.clone()).collect(),
                }
            }
            Focus::Graph => Vec::new(),
        }
    }

    /// What `pane` shows, cheap to tell apart: while it is the same, so are the rows.
    fn pane_key(&self, pane: Focus) -> String {
        match (pane, &self.diff) {
            // A diff or file never changes: which one it is, and how it is shown
            (Focus::Diff, Some(d)) => format!(
                "{}\n{}\n{}\n{}",
                d.title,
                d.file.is_some(),
                self.show_changes,
                d.rows(self.show_changes)
            ),
            // The commit's files, all of them or the changed ones (`a`)
            (Focus::Files, _) => self
                .detail
                .as_ref()
                .map_or(String::new(), |d| format!("{} {}", d.id, self.all_files)),
            // A few short lines: the text itself
            _ => self.pane_text(pane).join("\n"),
        }
    }

    /// Finds the matches in `pane` again once it shows something else than they were
    /// found in (another commit or file, the whole file, `d`, `r`).
    pub fn sync_pane_search(&mut self, pane: Focus) {
        if self.pane_search(pane).is_none() {
            return;
        }
        let key = self.pane_key(pane);
        if self.pane_search(pane).is_some_and(|s| s.key == key) {
            return;
        }
        let text = self.pane_text(pane);
        if let Some(Some(s)) = self.pane_search_mut(pane) {
            s.rows = matching_rows(&s.matcher, &text);
            s.current = None;
            s.key = key;
        }
    }

    /// Where `pane` is: its scroll, or the file list's selected file.
    fn pane_at(&self, pane: Focus) -> usize {
        match pane {
            Focus::Commit => self.commit_scroll as usize,
            Focus::Files => self.file_selected,
            Focus::Diff => self.diff.as_ref().map_or(0, |d| d.scroll),
            Focus::Graph => 0,
        }
    }

    fn set_pane_at(&mut self, pane: Focus, at: usize) {
        match pane {
            Focus::Commit => self.commit_scroll = u16::try_from(at).unwrap_or(u16::MAX),
            Focus::Files => self.select_file(at),
            Focus::Diff => {
                if let Some(d) = &mut self.diff {
                    d.scroll = at;
                }
            }
            Focus::Graph => {}
        }
    }

    /// Selects file `i` of the list, opening its diff when one is open.
    fn select_file(&mut self, i: usize) {
        if self.diff.is_some() {
            self.goto_diff_file(i);
        } else {
            self.file_selected = i;
        }
    }

    /// The commit's details: the first wrapped row of each line, how many rows it takes,
    /// and how many rows the pane shows.
    fn detail_rows(&self) -> (Vec<(usize, usize)>, usize) {
        let width = self.commit_area.width.saturating_sub(2);
        let lines = crate::ui::commit_lines(self);
        let height = self.commit_area.height.saturating_sub(2) as usize;
        (crate::ui::wrapped_rows(&lines, width), height.max(1))
    }

    /// The row of the commit's details (wrapped) that holds the first match of its search
    /// in `line`: in a long line, not its first row.
    fn detail_match_row(&self, line: usize) -> Option<usize> {
        let lines = crate::ui::commit_lines(self);
        let width = self.commit_area.width.saturating_sub(2);
        let (start, _) = *crate::ui::wrapped_rows(&lines, width).get(line)?;
        let text = plain(lines.get(line)?);
        let Some(m) = self
            .detail_search
            .as_ref()
            .and_then(|s| s.matcher.find_ranges(&text).into_iter().next())
        else {
            return Some(start);
        };
        // Up to the end of the word the match ends in: wrapped alone, it breaks where it
        // does in the whole line
        let end = text[m.end..]
            .find(char::is_whitespace)
            .map_or(text.len(), |i| m.end + i);
        let prefix = ratatui::text::Line::raw(text[..end].to_string());
        let rows = crate::ui::wrapped_rows(&[prefix], width)[0].1;
        Some(start + rows - 1)
    }

    /// The current match of the search in `pane`, while it is on screen: n and N go on
    /// from it. Scrolled away, they start from the screen instead. In the file list it is
    /// the selected file, when that matches.
    pub fn pane_cursor(&self, pane: Focus) -> Option<usize> {
        let s = self.pane_search(pane)?;
        match pane {
            Focus::Files => s.rows.binary_search(&self.file_selected).ok(),
            Focus::Diff => {
                let d = self.diff.as_ref()?;
                let height = (self.diff_text.height as usize).max(1);
                let i = s.current?;
                let row = *s.rows.get(i)?;
                (row >= d.scroll && row < d.scroll + height).then_some(i)
            }
            Focus::Commit => {
                let (_, height) = self.detail_rows();
                let i = s.current?;
                let at = self.detail_match_row(*s.rows.get(i)?)?;
                let top = self.commit_scroll as usize;
                (at >= top && at < top + height).then_some(i)
            }
            Focus::Graph => None,
        }
    }

    /// Moves to a match of the search in `pane` and shows it: the first one from where
    /// the pane was when the search box opened, or the next / previous one.
    fn pane_jump(&mut self, pane: Focus, jump: PaneJump) {
        self.sync_pane_search(pane);
        let Some(s) = self.pane_search(pane) else {
            self.status = "No active search (press / to search)".into();
            return;
        };
        if s.rows.is_empty() {
            if !matches!(jump, PaneJump::First) {
                self.status = format!("Pattern not found: {}", s.matcher.label());
            }
            return;
        }
        let rows = s.rows.clone();
        let n = rows.len();
        // Rows on screen: where n / N start when the current match isn't
        let (top, bottom) = match pane {
            Focus::Files => (self.file_selected, self.file_selected + 1),
            Focus::Diff => {
                let at = self.diff.as_ref().map_or(0, |d| d.scroll);
                (at, at + (self.diff_text.height as usize).max(1))
            }
            _ => {
                // The lines whose first row is on screen
                let (wrapped, height) = self.detail_rows();
                let at = self.commit_scroll as usize;
                let top = wrapped.iter().position(|&(s, _)| s >= at).unwrap_or(0);
                let bottom = wrapped
                    .iter()
                    .position(|&(s, _)| s >= at + height)
                    .unwrap_or(wrapped.len());
                (top, bottom)
            }
        };
        let cursor = self.pane_cursor(pane);
        let target = match jump {
            PaneJump::First => {
                let from = self
                    .search_origin
                    .as_ref()
                    .map_or(top, |o| self.origin_row(pane, o.pane_at));
                rows.iter().position(|&r| r >= from).unwrap_or(0)
            }
            PaneJump::Next => {
                let next = match (pane, cursor) {
                    (Focus::Files, _) => rows.iter().position(|&r| r > self.file_selected),
                    (_, Some(i)) => Some(i + 1).filter(|&i| i < n),
                    (_, None) => rows.iter().position(|&r| r >= top),
                };
                next.unwrap_or_else(|| {
                    self.status = "Search hit BOTTOM, continuing at TOP".into();
                    0
                })
            }
            PaneJump::Prev => {
                let prev = match (pane, cursor) {
                    (Focus::Files, _) => rows.iter().rposition(|&r| r < self.file_selected),
                    (_, Some(i)) => i.checked_sub(1),
                    (_, None) => rows.iter().rposition(|&r| r < bottom),
                };
                prev.unwrap_or_else(|| {
                    self.status = "Search hit TOP, continuing at BOTTOM".into();
                    n - 1
                })
            }
        };
        if let Some(Some(s)) = self.pane_search_mut(pane) {
            s.current = Some(target);
            s.hidden = false;
        }
        self.reveal_pane_row(pane, rows[target]);
    }

    /// The row of `pane` that the search box started from, given where the pane was.
    fn origin_row(&self, pane: Focus, at: usize) -> usize {
        match pane {
            // The first line whose first row was on screen
            Focus::Commit => {
                let (wrapped, _) = self.detail_rows();
                wrapped.iter().position(|&(s, _)| s >= at).unwrap_or(0)
            }
            _ => at,
        }
    }

    /// Scrolls `pane` only as far as needed to show `row` with a few rows around it, the
    /// way track shows its search matches; in the file list, selects it.
    fn reveal_pane_row(&mut self, pane: Focus, row: usize) {
        let (start, rows, top, height, max) = match pane {
            Focus::Files => return self.select_file(row),
            Focus::Diff => {
                let Some(d) = &self.diff else { return };
                let total = d.rows(self.show_changes);
                let height = (self.diff_text.height as usize).max(1);
                (row, 1, d.scroll, height, total.saturating_sub(1))
            }
            // In a long line, the wrapped row its match is on
            Focus::Commit => {
                let (_, height) = self.detail_rows();
                let Some(at) = self.detail_match_row(row) else {
                    return;
                };
                let max = self.commit_max as usize;
                (at, 1, self.commit_scroll as usize, height, max)
            }
            Focus::Graph => return,
        };
        let margin = 3.min(height / 4);
        let fits = start >= top + margin && start + rows + margin <= top + height;
        if fits {
            return;
        }
        let at = if start < top + margin || rows + 2 * margin > height {
            start.saturating_sub(margin)
        } else {
            (start + rows + margin).saturating_sub(height)
        };
        self.set_pane_at(pane, at.min(max));
    }

    /// Esc: hides the highlights of the search in `pane` (n / N show them again).
    fn hide_pane_search(&mut self, pane: Focus) {
        if let Some(Some(s)) = self.pane_search_mut(pane) {
            s.hidden = true;
        }
    }

    /// Search while typing in a pane beside the commit list: highlight the matches and
    /// show the first one from where the pane was when the search box opened.
    fn preview_pane_search(&mut self) {
        let pane = self.search_pane;
        let origin = self.search_origin.as_ref().map(|o| o.pane_at);
        // Back to where the pane was (the file list only moves to a match: selecting a
        // file opens its diff when one is open)
        if let Some(at) = origin
            && pane != Focus::Files
        {
            self.set_pane_at(pane, at);
        }
        let search = Matcher::new(self.editor.text(), false).map(|matcher| PaneSearch {
            matcher,
            rows: Vec::new(),
            current: None,
            hidden: false,
            key: String::new(),
        });
        if let Some(slot) = self.pane_search_mut(pane) {
            *slot = search;
        }
        self.sync_pane_search(pane);
        if self.pane_search(pane).is_some_and(|s| !s.rows.is_empty()) {
            self.pane_jump(pane, PaneJump::First);
        } else if let Some(at) = origin
            && pane == Focus::Files
            && at != self.file_selected
        {
            self.select_file(at);
        }
    }

    /// Back to the pane and its search as they were before the search box opened.
    fn cancel_pane_search(&mut self) {
        let pane = self.search_pane;
        if let Some(o) = self.search_origin.take() {
            self.set_pane_at(pane, o.pane_at);
            if let Some(slot) = self.pane_search_mut(pane) {
                *slot = o.pane_search;
            }
        }
        self.mode = Mode::Normal;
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

/// Ctrl or alt with a character. Such a key does only its own binding, never the plain
/// key's action, as in track: ctrl-q doesn't quit. (Ctrl and alt together are AltGr on
/// some keyboards, which types ordinary characters.)
pub fn chord(key: &KeyEvent) -> bool {
    matches!(key.code, KeyCode::Char(_))
        && key.modifiers.contains(KeyModifiers::CONTROL)
            != key.modifiers.contains(KeyModifiers::ALT)
}

/// A file to show whole: uncolored at first, and colored once bat is done with it.
/// The diff's title for file `i` of the commit: the commit, the file, and where it is in
/// the list.
fn file_title(detail: &CommitDetail, i: usize) -> String {
    format!(
        "{} {}  [{}/{}]",
        &detail.id.to_string()[..8],
        detail.files[i].path,
        i + 1,
        detail.files.len()
    )
}

fn file_view(at: FileAt, path: &str, bat: Option<&Path>) -> FileView {
    let (lines, note, coloring) = match at.content {
        FileContent::Text(text) => {
            let lines = highlight::plain_lines(&text);
            let coloring = bat
                .filter(|_| !lines.is_empty() && text.len() <= highlight::MAX_COLORED)
                .map(|bat| highlight::color(bat, path, text));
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
        .into_iter()
        .map(|(i, text)| (i, highlight::plain_line(&text)))
        .collect();
    FileView {
        max_width: widest(lines.iter()),
        removed_width: widest(removed.iter().map(|(_, l)| l)),
        lines,
        marks: at.marks,
        removed,
        before: at.before,
        note,
        coloring,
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
    /// For a pane beside the commit list: its search, and where it was (its scroll, or
    /// the file list's selected file).
    pane_search: Option<PaneSearch>,
    pane_at: usize,
}

/// A search in a pane beside the commit list (`/` while it has focus): the pattern, the
/// rows of the pane's text that match it, and the current one.
#[derive(Clone)]
pub struct PaneSearch {
    pub matcher: Matcher,
    /// The rows that match, in order.
    pub rows: Vec<usize>,
    /// The current match: an index in `rows`.
    pub current: Option<usize>,
    /// Esc hid the highlights; n / N show them again.
    pub hidden: bool,
    /// What `rows` were found in: once the pane shows something else, they are found again.
    key: String,
}

/// Where n / N go in a pane beside the commit list.
#[derive(Clone, Copy)]
enum PaneJump {
    /// The first match from where the pane was when the search box opened (a new search).
    First,
    Next,
    Prev,
}

/// The rows of `text` that `matcher` matches.
fn matching_rows(matcher: &Matcher, text: &[String]) -> Vec<usize> {
    text.iter()
        .enumerate()
        .filter(|(_, t)| matcher.is_match(t))
        .map(|(i, _)| i)
        .collect()
}

/// The text of a line, without its styles.
fn plain(line: &ratatui::text::Line) -> String {
    line.spans.iter().map(|s| s.content.as_ref()).collect()
}

/// A changed file as the file list shows it.
pub fn file_row_text(fc: &repo::FileChange) -> String {
    if fc.status == repo::UNCHANGED {
        return format!("  {}", fc.path);
    }
    let old = fc
        .old_path
        .as_ref()
        .map_or(String::new(), |o| format!("{o} → "));
    format!(
        "{} {old}{} +{} -{}",
        fc.status, fc.path, fc.added, fc.removed
    )
}

/// What a tag's label reads, between its brackets: `tag: v1.0`.
pub fn tag_text(name: &str) -> String {
    format!("tag: {name}")
}

/// Whether `search` matches ref `l`: by its name, or a tag also as its label reads,
/// `tag: v1.0`. The search in the commits and the picker's filter both go by it.
pub fn ref_matches(search: &Matcher, l: &RefLabel) -> bool {
    search.is_match(&l.name) || (l.kind == RefKind::Tag && search.is_match(&tag_text(&l.name)))
}

/// Commits whose message, author, email, hash or refs match the search, in graph
/// order.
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
                    .is_some_and(|ls| ls.iter().any(|l| ref_matches(search, l)))
        })
        .map(|(i, _)| i)
        .collect()
}

/// The picker's refs that match `filter`, a pattern like the search's (regex, smart
/// case, an invalid one matched literally), by name or as a tag's label reads (`tag:`
/// lists the tags); all of them when it is empty.
pub fn branch_matches(snap: &Snapshot, filter: &str) -> Vec<usize> {
    let matcher = Matcher::new(filter, false);
    snap.branches
        .iter()
        .enumerate()
        .filter(|(_, b)| matcher.as_ref().is_none_or(|m| ref_matches(m, &b.label)))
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
    use crate::repo::BranchEntry;
    use crate::repo::testing::{commit, flow_repo, scratch_dir, with_branches};

    fn app(name: &str) -> (std::path::PathBuf, App) {
        let (dir, repo) = flow_repo(name);
        (dir, open_app(repo))
    }

    /// The app on `repo`, with every branch and tag and no stashes.
    fn open_app(repo: Repository) -> App {
        let opts = LoadOptions {
            all: true,
            limit: 1000,
            primary: None,
            compact: true,
            stash: false,
        };
        App::new(repo, opts).unwrap()
    }

    /// `flow_repo` with two tags, `v1.0` (lightweight) on c2 and `v2.0` (annotated) on c4,
    /// and a branch `v1-fix` on f2, whose name `v1` matches too.
    fn tagged_app(name: &str) -> (std::path::PathBuf, App) {
        let (dir, repo) = flow_repo(name);
        let at = |spec: &str| repo.revparse_single(spec).unwrap();
        repo.tag_lightweight("v1.0", &at("main~3"), false).unwrap();
        let sig = git2::Signature::new("t", "t@example.com", &git2::Time::new(600, 0)).unwrap();
        repo.tag("v2.0", &at("main"), &sig, "Version 2.0", false)
            .unwrap();
        let f2 = at("main~1^2").peel_to_commit().unwrap();
        repo.branch("v1-fix", &f2, false).unwrap();
        drop(f2);
        (dir, open_app(repo))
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

        // esc: the focused pane's search highlights first, then in the commits the newest
        // filter. It leaves the focus where it is: the details and the file list have no
        // search of their own here, so esc does nothing there.
        press(&mut app, KeyCode::Char('/'));
        // Anchored: "f2" alone also matches inside commit hashes
        type_text(&mut app, "^f2$");
        press(&mut app, KeyCode::Enter);
        for focus in [Focus::Files, Focus::Commit] {
            app.focus = focus;
            press(&mut app, KeyCode::Esc);
            assert!(app.focus == focus && !app.search_hidden && app.filters.len() == 2);
        }
        press(&mut app, KeyCode::Left);
        press(&mut app, KeyCode::Esc);
        assert!(app.search_hidden && app.filters.len() == 2);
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
        let entry = |(name, kind): (&str, RefKind)| BranchEntry {
            label: RefLabel {
                name: name.into(),
                kind,
            },
            target: Oid::ZERO_SHA1,
        };
        let snap = with_branches(
            [
                ("main", RefKind::Local),
                ("origin/main", RefKind::Remote),
                ("release/1.0", RefKind::Local),
                ("feature/c++", RefKind::Local),
                ("v1.2.3", RefKind::Tag),
                ("v2.0", RefKind::Tag),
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
        assert_eq!(names("").len(), 6);
        assert_eq!(names("^origin/"), ["origin/main"]);
        assert_eq!(names("main$"), ["main", "origin/main"]);
        assert_eq!(names(r"^v\d"), ["v1.2.3", "v2.0"]);
        // Tags also as their labels read: tag: lists them alone (with its space, as shown)
        assert_eq!(names("tag:"), ["v1.2.3", "v2.0"]);
        assert_eq!(names("^tag: v1"), ["v1.2.3"]);
        assert_eq!(names("tag:v1"), Vec::<&str>::new());
        // Smart case, and an invalid regex is matched literally
        assert_eq!(names("MAIN"), Vec::<&str>::new());
        assert_eq!(names("c++"), ["feature/c++"]);
    }

    #[test]
    fn tags_read_tag_and_the_search_finds_them_by_it() {
        use ratatui::Terminal;
        use ratatui::backend::TestBackend;
        let (dir, mut app) = tagged_app("app-tag-labels");
        let mut term = Terminal::new(TestBackend::new(160, 30)).unwrap();
        let screen = draw(&mut app, &mut term).join("\n");
        // In the commits, and in the details of the commit selected (c4, HEAD)
        assert!(screen.contains(" <tag: v1.0> c2 "), "{screen}");
        assert!(
            screen.contains("refs      [HEAD → main] <tag: v2.0> "),
            "{screen}"
        );
        // The search finds them as their labels read, the lightweight and the annotated one
        press(&mut app, KeyCode::Char('/'));
        type_text(&mut app, "^tag: v");
        press(&mut app, KeyCode::Enter);
        let found: Vec<&str> = app
            .matches
            .iter()
            .map(|&i| app.snap.commits[i].summary.as_str())
            .collect();
        assert_eq!(found, ["c4", "c2"]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn t_opens_nothing() {
        // t, which picked among the tags alone, is gone: b lists them with the branches
        let (dir, mut app) = tagged_app("app-no-t");
        press(&mut app, KeyCode::Char('t'));
        assert!(matches!(app.mode, Mode::Normal) && app.status.is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// `flow_repo` with `n` more tags, `r01`, `r02`, ... on c2, named `prefix` and the
    /// number: more refs than the picker shows at once.
    fn many_refs_app(name: &str, n: usize, prefix: &str) -> (std::path::PathBuf, App) {
        let (dir, repo) = flow_repo(name);
        let c2 = repo.revparse_single("main~3").unwrap();
        for i in 1..=n {
            repo.tag_lightweight(&format!("{prefix}{i:02}"), &c2, false)
                .unwrap();
        }
        drop(c2);
        (dir, open_app(repo))
    }

    #[test]
    fn the_branch_picker_is_wider_and_longer_than_the_search_box() {
        use ratatui::Terminal;
        use ratatui::backend::TestBackend;
        let (dir, mut app) = many_refs_app("app-picker-size", 25, "r");
        let mut term = Terminal::new(TestBackend::new(125, 40)).unwrap();
        // The width of the box whose top border has `title`
        let width = |screen: &[String], title: &str| {
            let row = screen.iter().find(|r| r.contains(title)).unwrap();
            let start = row.chars().position(|c| c == '╭').unwrap();
            let end = row.chars().position(|c| c == '╮').unwrap();
            end - start + 1
        };
        press(&mut app, KeyCode::Char('b'));
        let screen = draw(&mut app, &mut term);
        assert_eq!(width(&screen, " Branches "), 80);
        assert_eq!(app.picker_page, 20);
        press(&mut app, KeyCode::Esc);
        press(&mut app, KeyCode::Char('/'));
        let screen = draw(&mut app, &mut term);
        assert_eq!(width(&screen, " Search "), 60);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn page_keys_move_a_page_through_the_branch_picker() {
        use ratatui::Terminal;
        use ratatui::backend::TestBackend;
        let (dir, mut app) = tagged_app("app-picker-page");
        // On a short screen the list shows three of the five refs: a page
        let mut term = Terminal::new(TestBackend::new(100, 10)).unwrap();
        press(&mut app, KeyCode::Char('b'));
        draw(&mut app, &mut term);
        assert_eq!(app.picker_page, 3);
        let picked = |app: &App| match app.mode {
            Mode::Branches { selected } => selected,
            _ => usize::MAX,
        };
        // Stopping at either end
        let moves = [
            (KeyCode::PageDown, 3),
            (KeyCode::PageDown, 4),
            (KeyCode::PageUp, 1),
            (KeyCode::PageUp, 0),
            (KeyCode::PageDown, 3),
        ];
        for (key, want) in moves {
            press(&mut app, key);
            draw(&mut app, &mut term);
            assert_eq!(picked(&app), want);
        }
        // The fourth, main, v1-fix and wip coming before it, is shown selected
        let screen = draw(&mut app, &mut term).join("\n");
        assert!(screen.contains("▶ <tag: v1.0>"), "{screen}");
        // ctrl-b and ctrl-f page too, and the wheel moves three refs (as the input box
        // has no use for them)
        let ctrl = |app: &mut App, c: char| {
            app.on_key(KeyEvent::new(KeyCode::Char(c), KeyModifiers::CONTROL))
        };
        let wheel = |app: &mut App, kind: MouseEventKind| {
            app.on_mouse(MouseEvent {
                kind,
                column: 50,
                row: 6,
                modifiers: KeyModifiers::NONE,
            })
        };
        ctrl(&mut app, 'b');
        assert_eq!(picked(&app), 0);
        ctrl(&mut app, 'f');
        assert_eq!(picked(&app), 3);
        wheel(&mut app, MouseEventKind::ScrollUp);
        assert_eq!(picked(&app), 0);
        wheel(&mut app, MouseEventKind::ScrollDown);
        wheel(&mut app, MouseEventKind::ScrollDown);
        assert_eq!(picked(&app), 4);
        assert!(app.editor.text().is_empty());
        // a page up from wip: v1-fix, made on f2
        ctrl(&mut app, 'b');
        press(&mut app, KeyCode::Enter);
        assert_eq!(selected(&app), "f2");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn left_right_scroll_the_branch_picker_sideways() {
        use ratatui::Terminal;
        use ratatui::backend::TestBackend;
        // Tags longer than the picker's 76 columns of text
        let long = "release-candidate-with-a-name-much-longer-than-the-picker-is-wide-";
        let (dir, mut app) = many_refs_app("app-picker-sideways", 3, long);
        let mut term = Terminal::new(TestBackend::new(125, 30)).unwrap();
        // main and the three tags
        press(&mut app, KeyCode::Char('b'));
        type_text(&mut app, "a");
        draw(&mut app, &mut term);
        // <tag: name>, two spaces and a short hash, less the 76 columns shown
        assert_eq!(app.picker_hmax, (long.len() + 2 + 7) + 2 + 8 - 76);
        // → scrolls the rows (not the ▶) by four columns, and the cursor stays put
        press(&mut app, KeyCode::Right);
        let screen = draw(&mut app, &mut term).join("\n");
        assert_eq!(app.picker_hscroll, HSTEP);
        assert!(screen.contains("▶ D → main]"), "{screen}");
        assert!(screen.contains(" ← col 5 "), "{screen}");
        assert_eq!(app.editor.cursor(), 1);
        // as far as the longest row needs, and back with ← (or the wheel sideways)
        for _ in 0..40 {
            press(&mut app, KeyCode::Right);
        }
        assert_eq!(app.picker_hscroll, app.picker_hmax);
        let screen = draw(&mut app, &mut term).join("\n");
        assert!(screen.contains("-01>  "), "{screen}");
        for _ in 0..40 {
            press(&mut app, KeyCode::Left);
        }
        app.on_mouse(MouseEvent {
            kind: MouseEventKind::ScrollRight,
            column: 50,
            row: 8,
            modifiers: KeyModifiers::NONE,
        });
        assert_eq!(app.picker_hscroll, HSTEP);
        press(&mut app, KeyCode::Left);
        let screen = draw(&mut app, &mut term).join("\n");
        assert!(screen.contains("▶ [HEAD → main]") && !screen.contains("← col"));
        // A picker opened again starts at the left
        press(&mut app, KeyCode::Right);
        press(&mut app, KeyCode::Esc);
        press(&mut app, KeyCode::Char('b'));
        assert_eq!(app.picker_hscroll, 0);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn b_lists_the_tags_alone_for_tag() {
        use ratatui::Terminal;
        use ratatui::backend::TestBackend;
        let (dir, mut app) = tagged_app("app-picker-tags");
        let mut term = Terminal::new(TestBackend::new(100, 30)).unwrap();
        // By name, v1 lists the branch v1-fix first, then the tag v1.0
        press(&mut app, KeyCode::Char('b'));
        type_text(&mut app, "v1");
        let screen = draw(&mut app, &mut term).join("\n");
        assert!(screen.contains(" 2/5│"), "{screen}");
        assert!(screen.contains("▶ [v1-fix]"), "{screen}");
        // tag: lists the two tags alone, as their labels read
        press(&mut app, KeyCode::Esc);
        press(&mut app, KeyCode::Char('b'));
        type_text(&mut app, "tag:");
        let screen = draw(&mut app, &mut term).join("\n");
        assert!(screen.contains(" 2/5│"), "{screen}");
        assert!(screen.contains("▶ <tag: v1.0>"), "{screen}");
        assert!(screen.contains("  <tag: v2.0>"), "{screen}");
        // and tag: v1 the one, which enter jumps to
        type_text(&mut app, " v1");
        let screen = draw(&mut app, &mut term).join("\n");
        assert!(screen.contains(" 1/5│"), "{screen}");
        press(&mut app, KeyCode::Enter);
        assert_eq!(selected(&app), "c2");
        assert_eq!(app.status, "Jumped to v1.0");
        let _ = std::fs::remove_dir_all(&dir);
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
        // Grayed out, unlike the file's own lines
        let gray = ratatui::style::Color::Rgb(153, 153, 153);
        let fg = |y: usize| term.backend().buffer()[(7, y as u16)].fg;
        assert_eq!((fg(y), fg(y + 1)), (gray, ratatui::style::Color::Reset));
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
        assert_eq!(app.diff.as_ref().unwrap().file_index, 0);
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
        // and D, which showed the whole commit's diff, does nothing
        press(&mut app, KeyCode::Esc);
        assert!(app.diff.is_none());
        press(&mut app, KeyCode::Char('D'));
        assert!(app.diff.is_none());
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
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn slash_searches_the_diff_and_the_whole_file_it_is_in() {
        use ratatui::Terminal;
        use ratatui::backend::TestBackend;
        let (dir, mut app) = code_app("app-search-diff");
        let mut term = Terminal::new(TestBackend::new(100, 40)).unwrap();
        // The diff of src/a.rs, focused
        app.focus = Focus::Files;
        app.file_selected = 1;
        press(&mut app, KeyCode::Enter);
        assert!(app.focus == Focus::Diff);
        draw(&mut app, &mut term);
        let title = |app: &mut App, term: &mut Terminal<TestBackend>| -> String {
            let screen = draw(app, term);
            screen
                .iter()
                .find(|r| r.contains("src/a.rs"))
                .cloned()
                .unwrap_or_default()
        };

        // / searches the diff, not the commits
        press(&mut app, KeyCode::Char('/'));
        type_text(&mut app, "changed");
        press(&mut app, KeyCode::Enter);
        assert!(app.search.is_none());
        let s = app.diff_search.as_ref().unwrap();
        assert_eq!(s.rows.len(), 1);
        let row = s.rows[0];
        assert_eq!(app.pane_text(Focus::Diff)[row], "+line 30 changed");
        assert!(title(&mut app, &mut term).contains("/changed  1/1"));

        // The whole file (f): the same search, found again in what is shown
        press(&mut app, KeyCode::Char('f'));
        draw(&mut app, &mut term);
        assert_eq!(app.diff_search.as_ref().unwrap().rows, [29]);
        // n and N go round the matches, from the screen once the current one is away
        press(&mut app, KeyCode::Char('/'));
        type_text(&mut app, "line 5");
        press(&mut app, KeyCode::Enter);
        let rows = app.diff_search.as_ref().unwrap().rows.clone();
        assert_eq!(rows.len(), 11); // line 5, line 50 ... line 59
        // The first match from where the file was: line 50 (line 5 is above it)
        assert_eq!(app.pane_cursor(Focus::Diff), Some(1));
        draw(&mut app, &mut term);
        press(&mut app, KeyCode::Char('n'));
        assert_eq!(app.pane_cursor(Focus::Diff), Some(2));
        let d = app.diff.as_ref().unwrap();
        // Shown with 3 rows below it at least
        assert!(d.scroll <= rows[2] && rows[2] + 3 < d.scroll + app.diff_text.height as usize);
        press(&mut app, KeyCode::Char('N'));
        press(&mut app, KeyCode::Char('N'));
        assert_eq!(app.pane_cursor(Focus::Diff), Some(0));
        assert!(app.status.is_empty());
        press(&mut app, KeyCode::Char('N'));
        assert_eq!(app.status, "Search hit TOP, continuing at BOTTOM");
        assert_eq!(app.pane_cursor(Focus::Diff), Some(10));
        assert!(title(&mut app, &mut term).contains("/line 5  11/11"));

        // d shows the removed line 45: a search finds it then
        press(&mut app, KeyCode::Char('/'));
        type_text(&mut app, "line 45");
        press(&mut app, KeyCode::Enter);
        assert_eq!(app.status, "Pattern not found: line 45");
        press(&mut app, KeyCode::Char('d'));
        draw(&mut app, &mut term);
        assert_eq!(app.diff_search.as_ref().unwrap().rows.len(), 1);

        // esc in the box goes back to where the file was, with the search before it
        let at = app.diff.as_ref().unwrap().scroll;
        press(&mut app, KeyCode::Char('/'));
        type_text(&mut app, "line 2");
        press(&mut app, KeyCode::Esc);
        assert_eq!(app.diff.as_ref().unwrap().scroll, at);
        assert_eq!(app.diff_search.as_ref().unwrap().matcher.label(), "line 45");

        // r reads the repository again: the same file, the same matches
        let rows = app.diff_search.as_ref().unwrap().rows.clone();
        press(&mut app, KeyCode::Char('r'));
        draw(&mut app, &mut term);
        assert_eq!(app.diff_search.as_ref().unwrap().rows, rows);
        // tab: the next file (README.md, whole too), searched again
        press(&mut app, KeyCode::Tab);
        draw(&mut app, &mut term);
        assert!(app.diff.as_ref().unwrap().title.contains("README.md"));
        assert!(app.diff_search.as_ref().unwrap().rows.is_empty());
        press(&mut app, KeyCode::Char('/'));
        type_text(&mut app, "readme");
        press(&mut app, KeyCode::Enter);
        // With d still on, the old line the commit removed shows too
        assert_eq!(app.pane_text(Focus::Diff), ["readme", "readme v2"]);
        assert_eq!(app.diff_search.as_ref().unwrap().rows, [0, 1]);

        // esc hides the highlights first, then closes the diff
        press(&mut app, KeyCode::Esc);
        assert!(app.diff.is_some() && app.diff_search.as_ref().unwrap().hidden);
        let screen = draw(&mut app, &mut term);
        assert!(
            screen.iter().any(|r| r.contains("/readme  hidden")),
            "{screen:?}"
        );
        press(&mut app, KeyCode::Esc);
        assert!(app.diff.is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn slash_searches_the_details_and_the_file_list_when_they_have_focus() {
        use ratatui::Terminal;
        use ratatui::backend::TestBackend;
        let (dir, mut app) = code_app("app-search-panes");
        let mut term = Terminal::new(TestBackend::new(100, 40)).unwrap();
        draw(&mut app, &mut term);
        // The details: the message line, not the commit list
        app.focus = Focus::Commit;
        press(&mut app, KeyCode::Char('/'));
        type_text(&mut app, "^c2$");
        press(&mut app, KeyCode::Enter);
        assert!(app.search.is_none());
        let s = app.detail_search.as_ref().unwrap();
        assert_eq!(s.rows.len(), 1);
        assert_eq!(app.pane_text(Focus::Commit)[s.rows[0]], "c2");
        let screen = draw(&mut app, &mut term);
        assert!(
            screen.iter().any(|r| r.contains("/^c2$  1/1")),
            "{screen:?}"
        );
        // Another commit: found again in its details
        app.focus = Focus::Graph;
        press(&mut app, KeyCode::Char('j'));
        assert_eq!(selected(&app), "c1");
        let screen = draw(&mut app, &mut term);
        assert!(
            screen.iter().any(|r| r.contains("/^c2$  no match")),
            "{screen:?}"
        );
        assert!(app.detail_search.as_ref().unwrap().rows.is_empty());
        press(&mut app, KeyCode::Char('k'));

        // The file list: the selection moves to the matching file
        app.focus = Focus::Files;
        app.file_selected = 0;
        press(&mut app, KeyCode::Char('/'));
        type_text(&mut app, r"a\.rs");
        assert_eq!(app.file_selected, 1);
        press(&mut app, KeyCode::Enter);
        assert_eq!(app.pane_cursor(Focus::Files), Some(0));
        press(&mut app, KeyCode::Char('n'));
        assert_eq!(app.status, "Search hit BOTTOM, continuing at TOP");
        assert_eq!(app.file_selected, 1);
        // esc in the box puts the selection back
        press(&mut app, KeyCode::Char('/'));
        type_text(&mut app, "README");
        assert_eq!(app.file_selected, 0);
        press(&mut app, KeyCode::Esc);
        assert_eq!(app.file_selected, 1);
        // The commit list keeps its own search
        app.focus = Focus::Graph;
        press(&mut app, KeyCode::Char('/'));
        type_text(&mut app, "^c1$");
        press(&mut app, KeyCode::Enter);
        assert_eq!(selected(&app), "c1");
        assert_eq!(app.files_search.as_ref().unwrap().matcher.label(), r"a\.rs");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn ctrl_or_alt_with_a_letter_does_only_its_own_binding() {
        use ratatui::Terminal;
        use ratatui::backend::TestBackend;
        let (dir, mut app) = code_app("app-chords");
        let mut term = Terminal::new(TestBackend::new(100, 40)).unwrap();
        draw(&mut app, &mut term);
        let (ctrl, alt) = (KeyModifiers::CONTROL, KeyModifiers::ALT);
        let key = |app: &mut App, c: char, m: KeyModifiers| {
            app.on_key(KeyEvent::new(KeyCode::Char(c), m))
        };
        // The commits: not the plain key's action (ctrl-q doesn't quit, alt-b opens no
        // picker, ...)
        for (c, m) in [('q', ctrl), ('q', alt), ('b', alt), ('/', ctrl), ('j', alt)] {
            key(&mut app, c, m);
        }
        assert!(!app.quit && matches!(app.mode, Mode::Normal));
        assert_eq!(selected(&app), "c2");
        // The diff: ctrl-f pages down rather than showing the whole file, ctrl-z is no zen
        app.focus = Focus::Files;
        app.file_selected = 1;
        press(&mut app, KeyCode::Enter);
        draw(&mut app, &mut term);
        key(&mut app, 'f', ctrl);
        assert!(!app.whole_file() && app.diff.as_ref().unwrap().scroll > 0);
        key(&mut app, 'b', ctrl);
        assert_eq!(app.diff.as_ref().unwrap().scroll, 0);
        key(&mut app, 'z', ctrl);
        key(&mut app, 'q', alt);
        assert!(!app.diff_fullscreen() && !app.quit);
        // Back to the commits
        press(&mut app, KeyCode::Esc);
        app.focus = Focus::Graph;
        press(&mut app, KeyCode::Char('j'));
        assert_eq!(selected(&app), "c1");
        // Ctrl and alt together are AltGr, which types the character: j moves down
        app.focus = Focus::Graph;
        press(&mut app, KeyCode::Char('k'));
        key(&mut app, 'j', ctrl | alt);
        assert_eq!(selected(&app), "c1");
        key(&mut app, 'c', ctrl);
        assert!(app.quit);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn z_for_zen_is_in_the_footers_where_it_works() {
        use ratatui::Terminal;
        use ratatui::backend::TestBackend;
        let (dir, mut app) = code_app("app-zen");
        // As wide as the whole file's footer: every hint fits
        let mut term = Terminal::new(TestBackend::new(145, 30)).unwrap();
        let mut footer = |app: &mut App| draw(app, &mut term).pop().unwrap().trim_end().to_string();
        // The diff, which keeps the focus (no ←/→ panes), and the whole file
        app.focus = Focus::Files;
        app.file_selected = 1;
        press(&mut app, KeyCode::Enter);
        let diff = footer(&mut app);
        assert!(
            diff.ends_with("  h/l left/right  f whole file  z zen  tab next file  ? help"),
            "{diff}"
        );
        press(&mut app, KeyCode::Char('f'));
        app.status.clear();
        let whole = footer(&mut app);
        assert!(
            whole.ends_with("  h/l left/right  : go to line  d changes  f diff  z zen  # numbers  tab next file  ? help")
        );
        // z: the diff alone, the same footer; z again: back
        press(&mut app, KeyCode::Char('z'));
        assert!(app.diff_fullscreen());
        assert_eq!(footer(&mut app), whole);
        press(&mut app, KeyCode::Char('z'));
        assert!(!app.diff_fullscreen() && app.whole_file());
        // Gone with the diff: z works only while one is open
        press(&mut app, KeyCode::Esc);
        assert!(app.diff.is_none());
        assert!(!footer(&mut app).contains("z zen"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_lists_all_the_files_of_the_commit_and_shows_unchanged_ones_whole() {
        let (dir, mut app) = app("app-all-files");
        app.bat = None;
        let files = |app: &App| -> Vec<(char, String)> {
            let d = app.detail.as_ref().unwrap();
            d.files.iter().map(|f| (f.status, f.path.clone())).collect()
        };
        let title = |app: &App| app.diff.as_ref().unwrap().title.clone();
        let own = |list: &[(char, &str)]| -> Vec<(char, String)> {
            list.iter().map(|&(c, p)| (c, p.to_string())).collect()
        };
        assert_eq!(selected(&app), "c4");
        assert_eq!(files(&app), own(&[('M', "src/a.rs")]));
        // a: every file of c4, the one it changes still selected
        press(&mut app, KeyCode::Char('a'));
        assert_eq!(
            files(&app),
            own(&[(' ', "README.md"), ('M', "src/a.rs"), (' ', "src/b.rs")])
        );
        assert_eq!(app.file_selected, 1);
        // A file c4 doesn't change has no diff: it opens whole, as it is at c4
        app.focus = Focus::Files;
        press(&mut app, KeyCode::Char('k'));
        press(&mut app, KeyCode::Enter);
        assert!(app.whole_file() && app.diff.as_ref().unwrap().unchanged);
        assert!(title(&app).ends_with("README.md  [1/3]"));
        assert_eq!(app.pane_text(Focus::Diff), ["v2"]);
        // and f has no diff to go back to
        press(&mut app, KeyCode::Char('f'));
        assert!(app.whole_file() && app.status.contains("no diff"));
        // tab: the next file's diff, as f never asked for whole files
        press(&mut app, KeyCode::Tab);
        assert!(!app.whole_file() && title(&app).ends_with("src/a.rs  [2/3]"));
        // Once f does, all are whole, through the unchanged ones too
        press(&mut app, KeyCode::Char('f'));
        press(&mut app, KeyCode::Tab);
        assert!(app.whole_file() && title(&app).ends_with("src/b.rs  [3/3]"));
        press(&mut app, KeyCode::Tab);
        press(&mut app, KeyCode::Tab);
        assert!(app.whole_file() && title(&app).ends_with("src/a.rs  [2/3]"));
        // a again: only the changed files, the one open staying open
        press(&mut app, KeyCode::Char('a'));
        assert_eq!(files(&app), own(&[('M', "src/a.rs")]));
        assert!(app.whole_file() && title(&app).ends_with("src/a.rs  [1/1]"));
        press(&mut app, KeyCode::Char('a'));
        assert!(title(&app).ends_with("src/a.rs  [2/3]"));
        // An unchanged file open isn't listed with only the changed ones: back to the list
        press(&mut app, KeyCode::BackTab);
        assert!(title(&app).ends_with("README.md  [1/3]"));
        press(&mut app, KeyCode::Char('a'));
        assert!(app.diff.is_none() && app.focus == Focus::Files);
        // f in the list on an unchanged file: whole, and so are the next files
        press(&mut app, KeyCode::Char('a'));
        app.file_selected = 2;
        press(&mut app, KeyCode::Char('f'));
        assert!(app.whole_file() && title(&app).ends_with("src/b.rs  [3/3]"));
        press(&mut app, KeyCode::BackTab);
        assert!(app.whole_file() && title(&app).ends_with("src/a.rs  [2/3]"));
        // While it is on, every commit lists all its files: the merge's (esc closes the
        // file, back to the file list, and ← twice goes to the commits)
        press(&mut app, KeyCode::Esc);
        assert!(app.diff.is_none() && app.focus == Focus::Files);
        press(&mut app, KeyCode::Left);
        press(&mut app, KeyCode::Left);
        press(&mut app, KeyCode::Char('j'));
        assert_eq!(selected(&app), "Merge branch 'feature'");
        assert_eq!(
            files(&app),
            own(&[('M', "README.md"), (' ', "src/a.rs"), ('A', "src/b.rs")])
        );
        // and the file list's search goes through them all
        app.focus = Focus::Files;
        press(&mut app, KeyCode::Char('/'));
        type_text(&mut app, "a.rs");
        press(&mut app, KeyCode::Enter);
        assert_eq!(app.file_selected, 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_is_in_the_file_lists_footer_in_half_a_wide_window() {
        use ratatui::Terminal;
        use ratatui::backend::TestBackend;
        let (dir, mut app) = app("app-all-files-footer");
        app.bat = None;
        app.focus = Focus::Files;
        for width in [124, 127] {
            let mut term = Terminal::new(TestBackend::new(width, 30)).unwrap();
            let mut footer =
                |app: &mut App| draw(app, &mut term).pop().unwrap().trim_end().to_string();
            for (all, hint) in [(false, "  a all  "), (true, "  a changed  ")] {
                app.all_files = all;
                let list = footer(&mut app);
                assert!(list.contains(hint), "{width}: {list}");
                assert!(list.ends_with("  ? help"), "{width}: {list}");
            }
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn footers_leave_esc_and_q_out_and_list_more_in_half_a_wide_window() {
        use ratatui::Terminal;
        use ratatui::backend::TestBackend;
        let (dir, mut app) = app("app-footers");
        app.bat = None;
        for width in [124, 127] {
            let mut term = Terminal::new(TestBackend::new(width, 30)).unwrap();
            let mut footer =
                |app: &mut App| draw(app, &mut term).pop().unwrap().trim_end().to_string();
            app.focus = Focus::Graph;
            let commits = footer(&mut app);
            assert!(
                commits.ends_with("  enter open  a all  b branches  ? help"),
                "{width}: {commits}"
            );
            app.focus = Focus::Files;
            let files = footer(&mut app);
            assert!(
                files.contains("  a all  & filter  b branches  "),
                "{width}: {files}"
            );
            press(&mut app, KeyCode::Enter);
            press(&mut app, KeyCode::Char('f'));
            app.status.clear();
            let whole = footer(&mut app);
            assert!(
                whole.ends_with("  h/l left/right  : go to line  d changes  f diff  z zen  ? help"),
                "{width}: {whole}"
            );
            for line in [&commits, &files, &whole] {
                assert!(!line.contains("esc back") && !line.contains("q quit"));
                assert!(line.ends_with("  ? help"));
            }
            press(&mut app, KeyCode::Esc);
            assert!(app.diff.is_none());
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn arrows_go_through_three_panes_and_scroll_an_open_file() {
        use ratatui::Terminal;
        use ratatui::backend::TestBackend;
        let (dir, mut app) = code_app("app-arrows");
        let mut term = Terminal::new(TestBackend::new(100, 40)).unwrap();
        draw(&mut app, &mut term);
        // → goes from the commits to the commit and the files, where it stops: no file opens
        assert!(app.focus == Focus::Graph);
        for focus in [Focus::Commit, Focus::Files, Focus::Files] {
            press(&mut app, KeyCode::Right);
            assert!(app.focus == focus && app.diff.is_none());
        }
        // ← goes back, stopping at the commits
        for focus in [Focus::Commit, Focus::Graph, Focus::Graph] {
            press(&mut app, KeyCode::Left);
            assert!(app.focus == focus);
        }
        // enter opens a file from the list, with the focus
        press(&mut app, KeyCode::Right);
        press(&mut app, KeyCode::Right);
        press(&mut app, KeyCode::Char('j'));
        press(&mut app, KeyCode::Enter);
        assert!(app.focus == Focus::Diff);
        assert!(
            app.diff
                .as_ref()
                .unwrap()
                .title
                .ends_with("src/a.rs  [2/2]")
        );
        // It keeps it: ← and → scroll it sideways like h and l (on a screen narrower than
        // its lines), and the file stays open
        let mut term = Terminal::new(TestBackend::new(24, 40)).unwrap();
        draw(&mut app, &mut term);
        let hscroll = |app: &App| app.diff.as_ref().unwrap().hscroll;
        press(&mut app, KeyCode::Right);
        assert_eq!(hscroll(&app), HSTEP);
        press(&mut app, KeyCode::Char('l'));
        assert_eq!(hscroll(&app), 2 * HSTEP);
        press(&mut app, KeyCode::Left);
        press(&mut app, KeyCode::Char('h'));
        assert_eq!(hscroll(&app), 0);
        press(&mut app, KeyCode::Left);
        assert!(app.focus == Focus::Diff && app.diff.is_some());
        // A click on the commit's details leaves it the focus; one on a file shows that
        // file, which takes it
        let mut term = Terminal::new(TestBackend::new(100, 40)).unwrap();
        draw(&mut app, &mut term);
        let click = |app: &mut App, area: fn(&App) -> Rect, row: u16| {
            let area = area(app);
            app.on_mouse(MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Left),
                column: area.x + 2,
                row: area.y + row,
                modifiers: KeyModifiers::NONE,
            })
        };
        click(&mut app, |app| app.commit_area, 1);
        assert!(app.focus == Focus::Diff);
        click(&mut app, |app| app.files_area, 1);
        assert!(app.focus == Focus::Diff);
        assert!(
            app.diff
                .as_ref()
                .unwrap()
                .title
                .ends_with("README.md  [1/2]")
        );
        // esc closes it, back to the file list; a click on a file opens it with the focus
        press(&mut app, KeyCode::Esc);
        assert!(app.diff.is_none() && app.focus == Focus::Files);
        draw(&mut app, &mut term);
        click(&mut app, |app| app.files_area, 2);
        assert!(app.focus == Focus::Diff);
        assert!(
            app.diff
                .as_ref()
                .unwrap()
                .title
                .ends_with("src/a.rs  [2/2]")
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn esc_in_zen_hides_the_highlights_then_leaves_zen_then_closes_the_diff() {
        use ratatui::Terminal;
        use ratatui::backend::TestBackend;
        let (dir, mut app) = code_app("app-zen-esc");
        let mut term = Terminal::new(TestBackend::new(100, 40)).unwrap();
        // The diff of src/a.rs in zen, searched
        app.focus = Focus::Files;
        app.file_selected = 1;
        press(&mut app, KeyCode::Enter);
        press(&mut app, KeyCode::Char('z'));
        draw(&mut app, &mut term);
        press(&mut app, KeyCode::Char('/'));
        type_text(&mut app, "changed");
        press(&mut app, KeyCode::Enter);
        draw(&mut app, &mut term);
        assert!(app.diff_fullscreen() && !app.diff_search.as_ref().unwrap().hidden);
        // esc: the highlights go, zen stays
        press(&mut app, KeyCode::Esc);
        assert!(app.diff_fullscreen() && app.diff_search.as_ref().unwrap().hidden);
        // esc: zen goes, the diff stays, with focus
        press(&mut app, KeyCode::Esc);
        assert!(!app.diff_fullscreen() && app.diff.is_some() && app.focus == Focus::Diff);
        let screen = draw(&mut app, &mut term);
        assert!(screen.iter().any(|r| r.contains("╭ Commit")));
        assert!(screen.iter().any(|r| r.contains("╭ Files")));
        // esc: closed, back to the file list
        press(&mut app, KeyCode::Esc);
        assert!(app.diff.is_none() && app.focus == Focus::Files);
        // The same from the whole file: zen first
        press(&mut app, KeyCode::Enter);
        press(&mut app, KeyCode::Char('f'));
        press(&mut app, KeyCode::Char('z'));
        press(&mut app, KeyCode::Esc);
        assert!(!app.diff_fullscreen() && app.whole_file());
        press(&mut app, KeyCode::Esc);
        assert!(app.diff.is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn searched_panes_draw_at_any_size() {
        use ratatui::Terminal;
        use ratatui::backend::TestBackend;
        let (dir, mut app) = code_app("app-search-sizes");
        let mut term = Terminal::new(TestBackend::new(100, 40)).unwrap();
        draw(&mut app, &mut term);
        // A search in the details, in the file list and in the whole file
        for (focus, pattern) in [(Focus::Commit, "c"), (Focus::Files, "a")] {
            app.focus = focus;
            press(&mut app, KeyCode::Char('/'));
            type_text(&mut app, pattern);
            press(&mut app, KeyCode::Enter);
        }
        app.file_selected = 1;
        press(&mut app, KeyCode::Enter);
        press(&mut app, KeyCode::Char('f'));
        press(&mut app, KeyCode::Char('/'));
        type_text(&mut app, "line");
        for (w, h) in [
            (1, 1),
            (2, 3),
            (10, 4),
            (40, 6),
            (80, 24),
            (200, 50),
            (3, 60),
        ] {
            let mut term = Terminal::new(TestBackend::new(w, h)).unwrap();
            // The search box open, then the search kept
            draw(&mut app, &mut term);
            if matches!(app.mode, Mode::Search) {
                press(&mut app, KeyCode::Enter);
            }
            draw(&mut app, &mut term);
            press(&mut app, KeyCode::Char('n'));
            draw(&mut app, &mut term);
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_match_deep_in_a_long_wrapped_line_of_the_details_is_shown() {
        use crate::repo::testing::{commit, scratch_dir};
        use ratatui::Terminal;
        use ratatui::backend::TestBackend;
        let dir = scratch_dir("app-search-wrap");
        let repo = Repository::init(&dir).unwrap();
        // One paragraph that wraps to many more rows than the pane has
        let body: String = (0..150).map(|i| format!("word{i} ")).collect();
        let message = format!("summary\n\n{body}needle at the end\n");
        let c = commit(&repo, &[], &[("a", Some("a\n"))], 1, &message);
        repo.branch("main", &repo.find_commit(c).unwrap(), true)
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
        let mut term = Terminal::new(TestBackend::new(80, 24)).unwrap();
        draw(&mut app, &mut term);
        app.focus = Focus::Commit;
        press(&mut app, KeyCode::Char('/'));
        type_text(&mut app, "needle");
        press(&mut app, KeyCode::Enter);
        let screen = draw(&mut app, &mut term);
        assert!(screen.iter().any(|r| r.contains("needle")), "{screen:?}");
        assert_eq!(app.pane_cursor(Focus::Commit), Some(0));
        // From the top again, n finds it the same way
        app.commit_scroll = 0;
        draw(&mut app, &mut term);
        press(&mut app, KeyCode::Char('n'));
        let screen = draw(&mut app, &mut term);
        assert!(screen.iter().any(|r| r.contains("needle")), "{screen:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
