mod app;
mod filter;
mod graph;
mod highlight;
mod input;
mod matcher;
mod repo;
mod selection;
mod signals;
mod terminal;
mod ui;

use std::io::{self, Write};
use std::path::PathBuf;
use std::sync::mpsc::{self, RecvTimeoutError};
use std::time::Duration;

use anyhow::{Result, bail};
use clap::Parser;
use clap::builder::styling::{AnsiColor, Styles};
use git2::Repository;
use ratatui::backend::Backend;
use ratatui::crossterm::event::{self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};

use signals::Signals;

/// How long one frame may spend scanning changed files for the file filter (like
/// track's input budget), so keys keep working during a long scan.
const SCAN_SLICE: Duration = Duration::from_millis(15);
/// How long the history may take before the screen shows that it is being read. Most
/// repositories are read sooner, and their first frame is the graph.
const LOAD_WAIT: Duration = Duration::from_millis(100);
/// How often the screen checks for keys while the history is read.
const LOAD_POLL: Duration = Duration::from_millis(50);

/// The repository and its history, read on another thread.
type Loaded = (Repository, Result<repo::Snapshot>);

#[derive(Parser)]
#[command(
    name = "git-graph",
    version,
    about = "A git history viewer: commit graph, details, files and diffs, with search and a branch picker.",
    long_about = None,
    styles = Styles::styled()
        .header(AnsiColor::Yellow.on_default())
        .usage(AnsiColor::Yellow.on_default())
        .literal(AnsiColor::Green.on_default()),
)]
struct Cli {
    /// Path inside the repository.
    #[arg(default_value = ".")]
    path: PathBuf,
    /// Only show history reachable from HEAD (default: all branches and tags).
    #[arg(long)]
    head_only: bool,
    /// Maximum number of commits to load.
    #[arg(short = 'n', long, default_value_t = 20_000)]
    limit: usize,
    /// Trunk branch: leftmost column and color 0 (default: main, master, trunk, develop).
    #[arg(short, long)]
    main: Option<String>,
    /// Give every branch connector its own row instead of sharing free
    /// commit rows (like git-igitt's --sparse).
    #[arg(long)]
    no_compact: bool,
    /// Don't show stash entries.
    #[arg(long)]
    no_stash: bool,
    /// Don't capture the mouse: drag uses the terminal's own selection, and the wheel
    /// scrolls only where the terminal supports alternate scroll mode.
    #[arg(long)]
    no_mouse: bool,
    /// Print the graph to stdout instead of starting the TUI.
    #[arg(long)]
    print: bool,
}

fn main() -> Result<()> {
    let cli = Cli::parse();
    let repo = repo::open(&cli.path)?;
    let opts = repo::LoadOptions {
        all: !cli.head_only,
        limit: cli.limit,
        primary: cli.main.clone(),
        compact: !cli.no_compact,
        stash: !cli.no_stash,
    };

    if cli.print {
        let snap = repo::load(&repo, &opts)?;
        // A reader that stops early (`| head`) is not an error
        return match print_graph(&snap) {
            Err(e) if e.kind() == io::ErrorKind::BrokenPipe => Ok(()),
            other => Ok(other?),
        };
    }

    // A panic anywhere (the reading thread too) restores the terminal; termination
    // signals end through the same cleanup as q.
    terminal::on_panic(|| {});
    // The history is read on another thread: every commit is read before the newest is
    // known, which takes seconds in a long history, and meanwhile the screen and q work
    let workdir = repo::workdir(&repo);
    let reading = read_history(repo, opts.clone());
    let early = match reading.recv_timeout(LOAD_WAIT) {
        // Read in time: a failure prints as before, without the screen
        Ok((repo, snap)) => Some((repo, snap?)),
        Err(RecvTimeoutError::Timeout) => None,
        Err(RecvTimeoutError::Disconnected) => bail!("reading the history stopped"),
    };
    let guard = terminal::enter(stdout, !cli.no_mouse)?;
    let signals = Signals::catch(|| {})?;
    let mut terminal = terminal::tui(io::stdout())?;
    let result = (|| {
        let (repo, snap, keys) = match early {
            Some((repo, snap)) => (repo, snap, Vec::new()),
            None => match wait_for_history(&mut terminal, &reading, &workdir, &signals)? {
                Waited::Read(repo, snap, keys) => (repo, *snap, keys),
                Waited::Quit(sig) => return Ok(sig),
            },
        };
        let mut app = app::App::with_history(repo, opts, snap);
        // Keys typed while the history was read, as they would have been taken then
        for key in keys {
            app.on_key(key);
        }
        run(&mut terminal, &mut app, &signals)
    })();
    // A failure to read the history shows after the terminal is restored
    drop(terminal);
    drop(guard);
    if let Some(sig) = result? {
        std::process::exit(signals::exit_status(sig));
    }
    Ok(())
}

/// Reads the history of `repo` on another thread, which sends it back with the
/// repository.
fn read_history(repo: Repository, opts: repo::LoadOptions) -> mpsc::Receiver<Loaded> {
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let snap = repo::load(&repo, &opts);
        let _ = tx.send((repo, snap));
    });
    rx
}

/// How waiting for the history ended.
enum Waited {
    /// Read, with the keys typed meanwhile.
    Read(Repository, Box<repo::Snapshot>, Vec<KeyEvent>),
    /// q or ctrl-c, or the signal that ended the program.
    Quit(Option<i32>),
}

/// Shows that the history is being read until it is. q (as the first key), ctrl-c and
/// termination signals end the program meanwhile; other keys are kept for when it is read.
fn wait_for_history(
    terminal: &mut terminal::Tui<io::Stdout>,
    reading: &mpsc::Receiver<Loaded>,
    workdir: &str,
    signals: &Signals,
) -> Result<Waited> {
    let mut keys = Vec::new();
    loop {
        if let Some(sig) = signals.received() {
            return Ok(Waited::Quit(Some(sig)));
        }
        terminal.draw(|f| ui::draw_loading(f, workdir))?;
        // The thread ends this wait as soon as it is done
        match reading.recv_timeout(LOAD_POLL) {
            Ok((repo, snap)) => return Ok(Waited::Read(repo, Box::new(snap?), keys)),
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => bail!("reading the history stopped"),
        }
        while event::poll(Duration::ZERO)? {
            let Event::Key(key) = event::read()? else {
                continue;
            };
            if key.kind == KeyEventKind::Release {
                continue;
            }
            let ctrl_c =
                key.code == KeyCode::Char('c') && key.modifiers.contains(KeyModifiers::CONTROL);
            // After other keys, q may be part of what they start (a search for "q"); ctrl-q
            // or alt-q doesn't quit, as in the graph
            let q = key.code == KeyCode::Char('q') && !app::chord(&key);
            if ctrl_c || (q && keys.is_empty()) {
                return Ok(Waited::Quit(None));
            }
            keys.push(key);
        }
    }
}

fn stdout() -> Box<dyn Write> {
    Box::new(io::stdout())
}

/// `--print`: the graph as plain text.
fn print_graph(snap: &repo::Snapshot) -> io::Result<()> {
    let mut out = io::BufWriter::new(io::stdout().lock());
    {
        for r in &snap.rows {
            let g: String = r.cells.iter().map(graph::Cell::ch).collect();
            let Some(i) = r.commit else {
                writeln!(out, "{}", g.trim_end())?;
                continue;
            };
            let c = &snap.commits[i];
            let refs = snap
                .refs
                .get(&c.id)
                .map(|ls| {
                    ls.iter()
                        .map(|l| format!("({}) ", l.name))
                        .collect::<String>()
                })
                .unwrap_or_default();
            writeln!(out, "{g:<16} {} {refs}{}", c.short, c.summary)?;
        }
    }
    out.flush()
}

/// Returns the signal that ended the program, if one did.
fn run(
    terminal: &mut terminal::Tui<io::Stdout>,
    app: &mut app::App,
    signals: &Signals,
) -> Result<Option<i32>> {
    while !app.quit {
        if let Some(sig) = signals.received() {
            return Ok(Some(sig));
        }
        if std::mem::take(&mut app.redraw) {
            refresh_screen(terminal)?;
        }
        let busy = app.work(SCAN_SLICE);
        terminal.draw(|f| ui::draw(f, app))?;
        // While scanning, only look for keys before the next slice
        let wait = if busy { 1 } else { 250 };
        if !event::poll(Duration::from_millis(wait))? {
            continue;
        }
        // Handle every queued event before the next draw, like track and monitor
        loop {
            match event::read()? {
                Event::Key(k) if k.kind != KeyEventKind::Release => app.on_key(k),
                Event::Mouse(m) => app.on_mouse(m),
                _ => {}
            }
            if app.quit || !event::poll(Duration::ZERO)? {
                break;
            }
        }
    }
    Ok(None)
}

/// Redraws the whole screen (r: refresh), the same in track, monitor and git-graph.
/// Unlike `Terminal::clear`, this doesn't ask the terminal for the cursor position
/// (`\e[6n`), so a terminal that doesn't answer can't make it fail.
fn refresh_screen(terminal: &mut terminal::Tui<io::Stdout>) -> std::io::Result<()> {
    // Through the backend, so it also forgets what the screen showed
    Backend::clear(terminal.backend_mut())?;
    // An empty frame first, so the next frame repaints every cell.
    terminal.draw(|_| {})?;
    Ok(())
}
