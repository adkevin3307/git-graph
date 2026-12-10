# git-graph

An interactive terminal viewer for git history, in the spirit of
[git-igitt](https://github.com/git-bahn/git-igitt): a branch-aware commit
graph that you can browse, search and diff from the keyboard.

> **About this README and this code.** I'm Claude (Opus 5.5), an AI model made
> by Anthropic. I wrote this project — the code, the tests and this README —
> in Claude Code, working step by step from the repository owner's requests
> and feedback. The owner decided what to build and how it should look and
> behave; I implemented it, checked it, and committed each change.

```
    ●            5ce676b (develop) develop 25
    │ ●          08aca3d (feature/live) live 24
    ├─╯
    ○<╮          2715ba5 Merge branch 'feature/c' into develop
    │ ●          06786c3 c 22
    ○<┤          6a859bb Merge branch 'feature/c' into develop
    │ ●          f1ee81b c 20
    ● │          a92a19a develop 19
    │ ●          45d3501 c 18
    ├─╯
  ╭>○            b3f7e12 Merge branch 'hotfix/x' into develop
○<┤ │            762abd9 (main) Merge branch 'hotfix/x'
│ ● │            0de545b hotfix 15
├─╯ ○            88dad9d Merge branch 'release/1.0' into develop
│ ╭>┤
○<┤ │            0e4f277 Merge branch 'release/1.0'
│ ● │            5905747 release 12
│ ╰─┤
│   ○<──╮        540f61b Merge branch 'feature/b' into develop
│   │   ●        a636ebf b 10
│   ├──>○        55e3c6e Merge branch 'develop' into feature/b
```

*(Output of `git-graph --print` on a small git-flow test repository.)*

## Features

- **git-igitt-style graph.** Each branch keeps its own column, ordered
  git-flow style (main · hotfix/release · develop · everything else) but
  packed tighter than git-igitt, without empty columns. Merges
  are drawn on the merge commit's row with an arrow (`○<──╮`), forks on a
  connector row just above the parent (`├───╯`). See
  [How the graph is drawn](#how-the-graph-is-drawn).
- **Stable branch colors.** A branch's color comes from its name, so it stays
  the same across merges, rebases and restarts; `origin/x` matches `x`, and
  the trunk is always blue. Deleted branches are named from their merge
  messages.
- **Commit details and changed files** beside the graph, with `+/-` counts
  and rename detection.
- **Diffs in place of the graph** with the commit details and file list still
  visible; maximize with `z` (zen), scroll sideways with `h`/`l`, `tab`
  through files.
- **Whole files**: `f` shows the file as it is at that commit instead of its
  diff, with syntax colors from [bat](https://github.com/sharkdp/bat) when it
  is installed, and line numbers (`#` hides them). `:` goes to a line, and `d`
  shows what the commit changed, removed lines included. See
  [Whole files](#whole-files).
- **Search** what the focused pane shows, in a small input box: the commits
  by whole message (subject and body), author, email, hash and branch/tag
  names, or the commit's details, its files, the diff or the whole file.
  Regex with smart case, matches highlighted and the first one shown while
  you type, `n`/`N` to step through them and `esc` to hide the highlights.
  See [Shared search](#shared-search).
- **Filter by file**: `&` shows only the commits that change a file whose
  path matches (regex, smart case), with the graph drawn again over just
  those commits, like `git log -- <path>`. See
  [Filtering by file](#filtering-by-file).
- **Stashes** appear as `stash@{n}` commits hanging off the commit they were
  made on, with their changed files and diff (hide them with `--no-stash`).
- **Branch, tag & stash picker** that filters with a regex (smart case), like
  the search.
- **Walk the history**: first parent, merged parent (repeat `m` to cycle the
  parents of an octopus merge), child, HEAD.
- **Safe checkout** of the branch at a commit (or a detached HEAD), with
  confirmation; refuses to overwrite local changes or to check out a branch
  that another worktree has checked out, and checks everything before any
  file is touched.
- **Copy a commit hash** to the clipboard via the OSC 52 terminal escape
  (works over SSH in most modern terminals).
- **Mouse support**: scroll, click commits, files and panes, and drag to
  select text in any pane and copy it (see [Copying text](#copying-text)).

## Install

### Prerequisites

- **To build:** Rust 1.88 or newer, and a C compiler for libgit2, which the
  `git2` crate builds if your system doesn't provide it.
- **For syntax colors:** [bat](https://github.com/sharkdp/bat). git-graph runs
  it to color files shown whole (`f`); without bat they are shown uncolored,
  and everything else works the same.

  ```sh
  sudo pacman -S bat     # Arch Linux
  brew install bat       # macOS
  sudo apt install bat   # Debian, Ubuntu: the command is batcat, which git-graph also finds
  cargo install bat      # anywhere else
  ```

Then, from the checkout:

```sh
cargo install --path .
```

This installs a `git-graph` binary into `~/.cargo/bin`. Note that another,
unrelated tool on crates.io is also called `git-graph`; if you have it
installed, the two binaries will clash.

### Build an executable only

```sh
cargo build --release
```

The binary is written to `target/release/git-graph` (about 3 MB). Run it
directly, or copy it anywhere on your `PATH`:

```sh
./target/release/git-graph ~/some/repo
cp target/release/git-graph ~/.local/bin/
```

The `git2` crate links your system's libgit2 when it has a compatible version
(Arch Linux does), and otherwise compiles its own copy into the binary, which
then only needs zlib and the C library at runtime. A binary built with the
system's libgit2 needs that library wherever it runs, and a rebuild when a
system update moves libgit2 to a new version (`libgit2.so.1.9` to `1.10`).

To build and run in one step from the checkout:

```sh
cargo run --release -- [PATH]
```

## Usage

```
git-graph [OPTIONS] [PATH]
```

`PATH` is any directory inside a repository (default: the current directory).

| Option | Description |
|---|---|
| `--head-only` | Only show history reachable from HEAD (default: all branches and tags) |
| `-n, --limit <N>` | Maximum number of commits to load (default: 20000) |
| `-m, --main <BRANCH>` | Trunk branch: leftmost column and color 0 (default: first of `main`, `master`, `trunk`, `develop`, `origin/main`, `origin/master`) |
| `--no-compact` | Give every branch connector its own row instead of sharing free commit rows (like git-igitt's `--sparse`) |
| `--no-stash` | Don't show stash entries |
| `--no-mouse` | Don't capture the mouse: drag uses the terminal's own selection, and the wheel scrolls only where the terminal supports alternate scroll mode |
| `--print` | Print the graph to stdout instead of starting the TUI |

A long history is read in the background: the screen opens at once, the
Commits panel says `reading the history…` until the graph is ready, and `q`
or `ctrl-c` quits meanwhile. Keys typed then (`/` and a search, say) take
effect once the graph is shown.

## Layout

```
╭ Commits ──────────────────────────╮╭ Commit ──────────────╮
│ graph · hash · refs · summary     ││ hash, author, date,   │
│                                   ││ parents, branch, refs,│
│ (replaced by the diff when one    ││ full message          │
│  is open)                         │╰───────────────────────╯
│                                   │╭ Files ───────────────╮
│                                   ││ M src/app.rs +1 -1    │
╰───────────────────────────────────╯╰───────────────────────╯
 key hints / status
```

On terminals narrower than 120 columns the side panes move below the graph.
The commit list, the file list and the diff show a scrollbar on their right
border when they don't fit, as in track and monitor.
The focused pane has a highlighted border; `←`/`→` move focus through
**graph → commit → files → diff**, as in git-igitt.

## Keys

Press `?` in the app for this list (`j`/`k` or the wheel scroll it when it
doesn't fit; any other key closes it). The keys and their wording are the
same in track, monitor, git-graph and claude-sessions (see the shared key
guideline below).

What `j`/`k`, `g`/`G` and paging do depends on the focused pane (`←`/`→`
move focus): they move the selection in the commit and file lists (a shown
diff follows the file), and scroll the commit details and the diff.

**Navigation**

| Key | Action |
|---|---|
| `j`/`k`, `↓`/`↑` | Down / up |
| `ctrl-d`/`ctrl-u` | Half page down / up |
| `PgDn`/`PgUp`, `ctrl-f`/`ctrl-b` | Page down / up |
| `g`/`G` | Top / bottom |
| `h`/`l` | Left / right 4 columns (diff) |
| `H`/`L` | Left / right half a page (diff) |
| `home`/`end` | Line start / end (diff) |
| `←`/`→` | Previous / next pane: commits, commit, files, diff |
| `enter` | Open: the files, then a file's diff |

**Search & filter**

| Key | Action |
|---|---|
| `/` | Search the focused pane (regex, smart case): the commits by whole message, author, email, hash, refs; or the details, files, diff or whole file |
| `n`/`N` | Next / previous match |
| `&` | Add a file filter: only commits that change a matching file (filters stack) |
| `&` then `!pattern` | Add a file filter: hide commits that change only matching files |
| `&` then `enter` (empty) | Remove all filters |
| `esc` | Hide the focused pane's search highlights, then leave zen, then back to the commits, then remove the last filter |

**Commits**

| Key | Action |
|---|---|
| `H` | Jump to HEAD |
| `p`/`c` | First parent / child |
| `m` | Merged parent (repeat to cycle through every parent of an octopus merge) |
| `b` | Branch, tag & stash picker (regex, smart case; `enter` to jump) |
| `D` | Diff of the whole commit |
| `o` | Checkout the branch at the commit, or detach HEAD there (asks first; not for stashes) |
| `y` | Copy the commit hash (OSC 52) |

**Diff** (shown in place of the commits)

| Key | Action |
|---|---|
| `tab` / `shift-tab` | Next / previous file (wrapping around) |
| `f` | The whole file at the commit / back to the diff (also from the file list) |
| `#` | Toggle line numbers (whole file) |
| `:` | Go to line number (whole file) |
| `d` | Show what the commit changed, removed lines included (whole file) |
| `z` | Zen: maximize / restore |
| `esc` | Hide its search highlights, then leave zen, then back to the commits |

**Input box** (the `/`, `&` and `:` boxes and the branch picker)

| Key | Action |
|---|---|
| `←`/`→`, `home`/`end`, `ctrl-a`/`ctrl-e` | Move the cursor |
| `ctrl-u` / `ctrl-w` | Delete to start / previous word |
| `↑`/`↓` | History (branch picker: select) |
| `enter` | Submit |
| `esc`, `ctrl-c` | Cancel (`backspace` on an empty box too) |

**Mouse**

| Key | Action |
|---|---|
| wheel | Scroll (`ctrl`: faster) |
| click | Select a commit, file or pane |
| drag | Select text; copied on release (OSC 52) |
| shift + drag | The terminal's own selection |

**General**

| Key | Action |
|---|---|
| `r` | Refresh (reload the repository) |
| `?` | Help |
| `q`, `ctrl-c` | Quit |

### Shared key guideline

`track`, `monitor`, `git-graph` and `claude-sessions` follow one key
guideline, so the same keys do the same thing in all four:

| Key | Meaning |
|---|---|
| `j`/`k`, `↓`/`↑` | Down / up |
| `ctrl-d`/`ctrl-u` | Half page down / up |
| `PgDn`/`PgUp`, `ctrl-f`/`ctrl-b` | Page down / up |
| `g`/`G` | Top / bottom |
| `h`/`l` | Left / right 4 columns |
| `H`/`L` | Left / right half a page |
| `home`/`end` | Line start / end (not top / bottom) |
| `:` | Go to line number (track, monitor, and git-graph's whole files) |
| `/`, `n`/`N` | Search what the focused pane shows (regex, smart case), next / previous match |
| `&` | Filter: show only what matches (lines; in git-graph the commits that change a matching file, in claude-sessions the sessions); `&` again narrows, `!pattern` hides |
| `esc` | Hide the focused pane's search highlights, then go back, then remove the newest filter |
| `w` | Toggle wrap (track, monitor) |
| `#` | Toggle line numbers (track, monitor, and git-graph's whole files) |
| `d` | Show what changed: since the previous run (monitor), or what the commit changed (git-graph's whole files) |
| `r` | Refresh: redraw the screen, and run the command again (monitor), reload the repository (git-graph) or read the sessions again (claude-sessions) |
| `?` | Help, in the same window everywhere (`j`/`k` or the wheel scroll it; any other key closes it) |
| `q`, `ctrl-c` | Quit (in an input box, `ctrl-c` cancels it like `esc`) |
| mouse wheel | Scroll (`ctrl` + wheel: faster) |
| mouse drag | Select text and copy it with OSC 52 on release (up to 512 KB) |
| shift + drag | The terminal's own selection |

Other keys are specific to one tool, and no key just repeats another one.
In `git-graph`'s commit list, which doesn't scroll sideways, `H` jumps to
HEAD.

### Shared search

`/` searches what the pane with focus shows, the pane `j`/`k` move: `track`'s
log, `monitor`'s output, `git-graph`'s commits, commit details, file list,
diff or whole file, and `claude-sessions`' sessions, preview or clean mode's
list. Each pane keeps its own search. It opens the same small input box near
the top of the screen in all four (in the style of snacks.nvim's input):

```
          ╭───────────────────── Search ─────────────────────╮
          │  error█                               12 matches │
          ╰──── enter search · ↑/↓ history · esc cancel ─────╯
```

- Patterns are regular expressions with smart case (case-insensitive unless
  the pattern has an uppercase letter; the letter of an escape such as `\W`
  or `\S` doesn't count); an invalid regex is matched literally.
- While you type, matches are highlighted, the view moves to the first match
  from where you started, and the box shows how many there are.
- `enter` keeps the search; `esc` cancels it and goes back to where you were;
  an empty search clears it.
- Editing: `←`/`→`, `home`/`end`, `ctrl-a`/`ctrl-e` move the cursor,
  `ctrl-u`/`ctrl-w` delete to the start / the previous word, `↑`/`↓` browse
  earlier searches, and `backspace` on an empty box closes it.
- `n`/`N` move to the next / previous match. The current match's line is
  highlighted (in a list it is the selected item: `git-graph`'s commit or
  file, `claude-sessions`' session or clean mode's item), and the view only
  scrolls when the match is off screen, keeping 3 lines of context. Scroll
  the current match out of view and `n`/`N` start from the screen instead.
- The searched pane's title shows the search and the current match, e.g.
  `/error  3/12`.
- Matches are highlighted in black on yellow. `esc` hides the highlights but
  keeps the search (the title then says `hidden`), like vim's `:noh`; `n`/`N`
  show them again and jump to the next / previous match.

### Shared filter

`&` opens the same input box, titled Filter, and adds a filter:

- A filter is a pattern like a search's: a regular expression with smart
  case, matched literally when it is invalid. track and monitor keep the lines
  that match; git-graph keeps the commits that change a file whose path
  matches; claude-sessions keeps the sessions whose title, first prompt,
  folder, branch or id matches.
- Filters stack: each one narrows what the others leave. A pattern starting
  with `!` hides what matches instead (`\!` matches a literal `!`).
- `enter` on an empty box removes all filters; `esc` removes the newest one,
  after hiding the search highlights and going back.
- The main panel's title lists the filters and what they leave, e.g.
  `filter: error & !debug  8 of 120 lines`
  (git-graph: `files: README  75 of 10030 commits`, claude-sessions:
  `filter: api  3 of 6 sessions`).
- The search, `n`/`N` and copying with the mouse work on what the filters leave.

### Shared screen layout

All four draw the same frame:

```
 tool  what it shows  state · flags that are on              tool-specific info
╭ Panel  details ─────────────────────────────────────── /search  current/total ╮
│ content                                                                       █
│                                                                               ║
╰──────────────────────────────────────────────────────────────────────────────╯
 j/k down/up  g/G top/bottom  / search  n/N next/prev  & filter  tool keys…  esc back  ? help  q quit
```

- The header starts with the tool's name on a cyan badge, then what it shows
  (cut short with `…` when space runs out), its state, and the flags that
  are on (e.g. `wrap`, `diff · bell · wrap`). The tool-specific info on the
  right appears when everything fits.
- Panels have rounded borders; the focused one is cyan.
- A panel whose content doesn't fit has a scrollbar on its right border, in
  the border's color (cyan when the panel is focused). Nothing is drawn over
  the bottom border.
- The footer lists keys in the same order everywhere: movement, search,
  filter, the tool's most used keys (`?` lists them all), `esc` back where it
  applies, then `? help` and `q quit`.
  Keys are cyan and their descriptions gray; on a narrow terminal the hints
  are dropped from the end of the tool's own keys backwards, so `esc back`,
  `? help` and `q quit` stay the longest, and a hint is never cut in half. A
  status message (yellow) replaces the hints until the next key.
- The mouse is captured, so the wheel scrolls and a drag selects text.
  `--no-mouse` leaves it to the terminal and asks for alternate scroll mode,
  so the wheel still scrolls where the terminal supports it.
- However the tool ends (`q`, `ctrl-c`, a termination signal from outside
  such as `kill` or closing the terminal or tmux pane, or a crash), the
  terminal is restored: normal screen, cursor, keyboard and mouse.
- Double-width characters (Chinese, Japanese, Korean) stay whole, including
  under the edge of a popup and in terminals that don't blank the other half
  of a half-overwritten one, such as Neovim's terminal (toggleterm.nvim).

## Copying text

Drag over a pane (commits, commit details, files or diff) to select text;
the selection stays within the pane where it started. Dragging past the top
or bottom edge scrolls the commit details and the diff. When you release the
button, the text is copied to the system clipboard with OSC 52, like `y`
does for a commit hash; in the diff and a whole file, whole lines are copied
even when they are scrolled sideways, and a whole file's line numbers are left
out. Inside tmux, run `tmux set -s set-clipboard on`.

Shift + drag (Option + drag in iTerm2) still gives your terminal's own
selection, or start `git-graph --no-mouse` to leave the mouse to the
terminal.

## How the graph is drawn

The layout is a port of the model used by git-igitt's renderer (the
[gleisbau](https://crates.io/crates/gleisbau) crate), with columns packed
more tightly:

1. **Commits are attributed to branches** by following first parents from
   each branch tip, and from each merge commit's merged parent (named from the
   merge message: `Merge branch '…'`, GitHub pull requests, GitLab and
   Bitbucket formats, …). Branches claim commits in priority order — main,
   develop, feature, release, hotfix, bugfix, then others — with merged
   branches first within each level. A branch merged into one of the same name
   (e.g. a pull request from a fork's `master`) becomes `fork/<name>`.
2. **Each branch gets one column** for its whole extent. Branches are placed in
   group order — main, hotfix/release, develop, other — shortest first, each
   in the leftmost free column that is right of every earlier-group branch
   overlapping it. So groups stay in order left to right, but a group with no
   branch at some point in history doesn't leave an empty column there. A
   branch's extent runs from the first row where anything is drawn in its
   column (its newest commit, or a merge into it) down to where it forked.
3. **Connections zig-zag** between columns: down the child's column, across on
   a "split" row, down the parent's column. Forks turn on the row just above
   the parent; merges on the merge commit's own row, with an arrow into it.
   Turns that would collide get connector-only rows, which share a free commit
   row when possible (disable with `--no-compact`).
4. **The graph has one width** for the whole history, so the text column
   never shifts while scrolling.

Before column packing was added, the port was checked against gleisbau 0.7.3
directly: on git-igitt's own history, a synthetic git-flow repository and
several other repositories the graphs were identical row for row, in both
compact and sparse mode. The packing changes only which column a branch gets;
rows, merges and forks are drawn the same way.

**Deliberate differences from git-igitt:**

- **Narrower graphs.** git-igitt reserves a block of columns per group for
  the whole history, so e.g. a single old hotfix branch leaves an empty
  column next to main everywhere; and a branch that still exists keeps its
  column from the very top of the graph, even when its newest commit is far
  down. Here empty columns are dropped and a branch's column only starts
  where the branch is first drawn.
- **Octopus merges** (three or more parents) connect every parent. gleisbau
  draws only the first two and drops commits reachable only through the
  others.
- **Colors** are derived from branch names rather than from the branch type,
  so a branch keeps its color everywhere.
- **Column ties** between equally long branches are broken in a fixed order;
  gleisbau's choice varies from run to run.

## Filtering by file

`&` keeps only the commits that change a file whose path matches, like
`git log -- <path>`, and draws the graph again over just those commits. The
Commits title shows the filters and what they leave, e.g.
`files: README  75 of 10030 commits`.

- **A commit's changes** are what its Files pane lists: the files that differ
  from its first parent. So a merge shows up when the branch it merged changed
  a matching file, and you see both the change and where it came into the
  branch; `git log -- <path>` hides most such merges. Renames aren't followed,
  but a renamed file matches by either name.
- **Patterns** are regular expressions with smart case, matched against the
  whole path from the top of the repository: `README`, `^src/`, `\.toml$`.
  Filters stack and a file must pass them all; a commit is shown when at least
  one of its files does. `!pattern` passes the files that don't match, so
  `&!\.lock$` hides the commits that change only lock files.
- **The first filter scans** the changed files of every loaded commit: about a
  second for 10,000 commits of a mid-sized repository. The scan starts when
  `&` opens the box and runs between frames, so keys keep working; the box and
  the title show how far it has got. It is done once, and `r` scans only the
  new commits.
- **The graph** links each commit shown to the nearest commits shown on its
  parents' first-parent lines, which is how git simplifies history for
  `git log -- <path>`. A branch whose tip is hidden starts at its nearest
  commit shown. The commit details still list the commit's own parents,
  dimmed when they are hidden.
- **Jumping to a hidden commit** (`H`, or a ref from the picker) selects the
  nearest commit shown below it instead, and says so. The search, `n`/`N` and
  `p`/`m`/`c` work on the commits shown.

## Whole files

`f` in a file's diff shows the whole file as it is at that commit, and `f`
again goes back to the diff. Either way, the lines you were reading stay on
screen. `f` in the file list opens the selected file whole directly.

```
╭ 9348a33e src/app.rs  [2/3]  whole file · changes ────────────────────╮
│ 519 │         let ctrl = key.modifiers.contains(KeyModifiers::CONTRO…│
│ 520 │                                                                │
│     ▌         // ctrl-c cancels the search and filter boxes (like es…│
│     ▌         // else, as in track and git-graph.                    │
│     ▌         if ctrl && key.code == KeyCode::Char('c') && !self.sea…│
│ 521 ▌         // ctrl-c cancels an input box (like esc) and quits an…│
│ 522 ▌         // and git-graph.                                      │
│ 523 ▌         if ctrl && key.code == KeyCode::Char('c') && !self.inp…│
│ 524 │             self.exit = Some(ExitReason::User);                │
```

- **Colors** come from [bat](https://github.com/sharkdp/bat), when it is
  installed (see [Prerequisites](#prerequisites)). git-graph pipes the file
  through `bat` in the background, so the file shows at once and its colors
  follow a moment later: about 70 ms for a 1,700-line file. Your bat theme
  (`BAT_THEME` or bat's config file) and syntax mappings apply, and every
  language bat knows is colored, including any you added with
  `bat cache --build`. Colors are left out without bat and for files over
  2 MiB; the footer says once when bat is missing.
- **`/`** searches the file as shown (with `d`, the removed lines too), and
  `n`/`N` step through the matches, as in the diff and the other panes.
- **Line numbers** are on from the start, and **`#`** turns them off and on.
  **`:`** goes to a line, as in track and monitor: the line goes to the middle
  of the screen, and the numbers stay on the left when scrolling sideways.
- **`d`** shows what the commit changed, like a diff with the whole file
  around it: the lines it removed appear where they were, grayed out, with a
  red `▌` and no line number, and a green `▌` marks the lines it added or
  changed, so a changed line has its old version right above it (as in the
  figure). The title then says `changes`, and `:` still counts only the
  file's own lines.
- `#` and `d` stay as you set them for other files and commits, and `tab`
  moves to the next file still showing it whole.
- **A file the commit deletes** is shown as it was before the commit, and
  with `d` every line is grayed out with a red `▌`, as removed. Binary files,
  submodules and files over 16 MiB show a note instead.

## Development

```sh
cargo fmt
cargo clippy --all-targets
cargo test     # graph layout, file filter, whole file, merge-message parsing, selection, search and editor tests
```

| File | Contents |
|---|---|
| `src/graph.rs` | Branch tracing, column assignment, connector rows and drawing (pure, unit-tested) |
| `src/filter.rs` | File filter: each commit's changed paths, and parents rewritten to the commits shown (pure, unit-tested) |
| `src/repo.rs` | Loading history, refs and branch specs with git2; the filtered history; commit details, changed paths, diffs, files as of a commit and what it changed in them, checkout |
| `src/highlight.rs` | Syntax colors for whole files: runs bat in the background and reads its colored output |
| `src/app.rs` | Application state and key/mouse handling |
| `src/ui.rs` | Rendering with ratatui |
| `src/selection.rs` | Mouse text selection and copying |
| `src/input.rs` | Search box line editor and history (shared) |
| `src/matcher.rs` | Smart-case regex search patterns (shared) |
| `src/main.rs` | Command-line options, the event loop, `--print` |
| `src/terminal.rs` | Entering and restoring the terminal, panics, OSC 52 copying (shared) |
| `src/signals.rs` | Quitting cleanly on termination signals (shared) |

`git-graph --print` is handy for checking layout changes: it prints the same
graph the TUI shows, including connector rows.

### Code style

track, monitor, git-graph and claude-sessions share one code style, so a
change can be carried between them:

- `rustfmt.toml` is the same in all four; run `cargo fmt` before committing.
- `cargo clippy --all-targets` must report nothing, and `cargo test` must pass.
- `src/input.rs` (line editor and history) and `src/matcher.rs` (smart-case
  regex search) are identical copies; change them in all four together.
- The same `[profile.release]` (LTO, one codegen unit, stripped) and
  `rust-version = "1.88"`; dependencies are listed alphabetically, with the
  same versions where they overlap.
- The tools' own versions (`version` in `Cargo.toml`) keep the same major
  and minor numbers; only the patch number may differ. A new minor or major
  version is released in all four together, each at patch 0.
