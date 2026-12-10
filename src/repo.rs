use std::collections::{HashMap, HashSet};
use std::path::Path;

use anyhow::{Context, Result, anyhow};
use git2::{BranchType, Delta, DiffFindOptions, DiffOptions, Oid, Repository, Sort};

use crate::filter;
use crate::graph::{self, BranchSpec, Node, Row};

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum RefKind {
    Head,
    Local,
    Remote,
    Tag,
    Stash,
}

#[derive(Clone, Debug)]
pub struct RefLabel {
    pub name: String,
    pub kind: RefKind,
}

#[derive(Clone, Debug)]
pub struct CommitInfo {
    pub id: Oid,
    pub short: String,
    pub parents: Vec<Oid>,
    pub summary: String,
    /// The rest of the message (searched too).
    pub body: String,
    pub author: String,
    pub email: String,
    pub time: i64,
    pub offset_min: i32,
    /// Branch this commit is attributed to (from branch tips or merge messages).
    pub branch: Option<String>,
    /// Palette index of that branch.
    pub color: usize,
}

/// The status of a file a commit leaves as it was: the file list shows those too with
/// `a` (all the files).
pub const UNCHANGED: char = ' ';

#[derive(Clone, Debug)]
pub struct FileChange {
    /// What the commit does to the file: `A`, `D`, `M`, `R`, `C`, `T`, or `UNCHANGED`.
    pub status: char,
    /// For display (invalid UTF-8 replaced).
    pub path: String,
    pub old_path: Option<String>,
    /// The paths as stored, to find the file's diff even when they aren't UTF-8.
    pub raw_path: Vec<u8>,
    pub raw_old_path: Option<Vec<u8>>,
    pub added: usize,
    pub removed: usize,
}

#[derive(Clone, Debug)]
pub struct CommitDetail {
    pub id: Oid,
    /// The commit's own parents (a filtered history links it to the nearest ones shown).
    pub parents: Vec<Oid>,
    pub message: String,
    pub committer: String,
    pub commit_time: i64,
    pub commit_offset: i32,
    pub files: Vec<FileChange>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DiffKind {
    Header,
    Hunk,
    Add,
    Del,
    Context,
}

#[derive(Clone, Debug)]
pub struct DiffLine {
    pub kind: DiffKind,
    pub text: String,
    /// The line's number in the file after and before the commit (context lines have
    /// both, added lines only the first, removed lines only the second).
    pub new_no: Option<u32>,
    pub old_no: Option<u32>,
}

/// What a commit did to a line of a file, for the whole-file view (`d` shows it).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Mark {
    #[default]
    None,
    /// Added or changed.
    Added,
    /// Removed: a line of a file the commit deletes, or one it removed from the file.
    Removed,
}

/// What the whole-file view shows of a file.
#[derive(Debug, PartialEq, Eq)]
pub enum FileContent {
    Text(String),
    /// Not shown as text (a binary file, a submodule, a very large file): says why.
    Note(String),
}

/// A file as of a commit, for the whole-file view.
#[derive(Debug)]
pub struct FileAt {
    pub content: FileContent,
    /// The commit deletes the file, so this is the file before it.
    pub before: bool,
    /// What the commit did to each line of the text.
    pub marks: Vec<Mark>,
    /// The lines the commit removed from the text, in order, each with the index of the
    /// line it came before (the number of lines when it was at the end).
    pub removed: Vec<(usize, String)>,
}

/// Larger files aren't shown whole.
pub const MAX_FILE: usize = 16 << 20;

#[derive(Clone)]
pub struct BranchEntry {
    pub label: RefLabel,
    pub target: Oid,
}

#[derive(Default)]
pub struct Snapshot {
    pub workdir: String,
    pub head_name: String,
    pub head: Option<Oid>,
    pub primary: Option<String>,
    pub commits: Vec<CommitInfo>,
    /// Graph rows: one per commit plus connector-only rows.
    pub rows: Vec<Row>,
    /// Row index of each commit.
    pub commit_row: Vec<usize>,
    /// Graph width in cells.
    pub graph_width: usize,
    pub refs: HashMap<Oid, Vec<RefLabel>>,
    pub branches: Vec<BranchEntry>,
    pub index: HashMap<Oid, usize>,
    pub truncated: bool,
    remotes: Vec<String>,
    /// What laying out a filtered history again needs: branch tips (in git's ref
    /// order), stash commits, and `--no-compact`.
    tips: Vec<(String, Oid)>,
    stashes: Vec<Oid>,
    compact: bool,
}

impl Snapshot {
    /// Palette index for a ref label, matching the color of its branch in the
    /// graph. `None` for tags and a detached HEAD.
    pub fn label_color(&self, label: &RefLabel) -> Option<usize> {
        match label.kind {
            RefKind::Tag => None,
            RefKind::Stash => Some(name_color("stash", self.primary_norm().as_deref())),
            RefKind::Head if label.name == "HEAD" => None,
            _ => Some(name_color(
                &normalize(&label.name, &self.remotes),
                self.primary_norm().as_deref(),
            )),
        }
    }

    fn primary_norm(&self) -> Option<String> {
        self.primary.as_deref().map(|p| normalize(p, &self.remotes))
    }
}

#[derive(Clone)]
pub struct LoadOptions {
    pub all: bool,
    pub limit: usize,
    pub primary: Option<String>,
    pub compact: bool,
    /// Show stash entries in the graph.
    pub stash: bool,
}

pub fn open(path: &Path) -> Result<Repository> {
    Repository::discover(path).with_context(|| format!("not a git repository: {}", path.display()))
}

/// The repository's working directory (its git directory when it has none), as the
/// header shows it.
pub fn workdir(repo: &Repository) -> String {
    repo.workdir()
        .unwrap_or_else(|| repo.path())
        .display()
        .to_string()
        .trim_end_matches('/')
        .to_string()
}

/// Text that may not be UTF-8 (old commits in another encoding): shown with
/// replacement characters rather than dropped.
fn lossy(bytes: Option<&[u8]>) -> String {
    bytes
        .map(|b| String::from_utf8_lossy(b).into_owned())
        .unwrap_or_default()
}

pub fn load(repo: &Repository, opts: &LoadOptions) -> Result<Snapshot> {
    let mut refs: HashMap<Oid, Vec<RefLabel>> = HashMap::new();
    let mut branches = Vec::new();
    // Branch tips in git's ref order, for tracing the graph.
    let mut tips: Vec<(String, Oid)> = Vec::new();
    let mut walk = repo.revwalk()?;
    walk.set_sorting(Sort::TOPOLOGICAL | Sort::TIME)?;

    let head = repo
        .head()
        .ok()
        .and_then(|h| h.peel_to_commit().ok())
        .map(|c| c.id());
    let head_name = match repo.head() {
        Ok(h) if h.is_branch() => h.shorthand().unwrap_or("HEAD").to_string(),
        Ok(_) => "HEAD (detached)".to_string(),
        Err(_) => "(no commits)".to_string(),
    };
    if let Some(h) = head {
        walk.push(h)?;
        if repo.head_detached().unwrap_or(false) {
            refs.entry(h).or_default().push(RefLabel {
                name: "HEAD".into(),
                kind: RefKind::Head,
            });
        }
    }

    for b in repo.branches(None)? {
        let (b, bt) = b?;
        let Some(name) = b.name()?.map(str::to_string) else {
            continue;
        };
        let Ok(commit) = b.get().peel_to_commit() else {
            continue;
        };
        if bt == BranchType::Remote && name.ends_with("/HEAD") {
            continue;
        }
        let kind = if bt == BranchType::Local {
            RefKind::Local
        } else {
            RefKind::Remote
        };
        let is_head = bt == BranchType::Local && b.is_head();
        let label = RefLabel {
            name,
            kind: if is_head { RefKind::Head } else { kind },
        };
        refs.entry(commit.id()).or_default().push(label.clone());
        tips.push((label.name.clone(), commit.id()));
        branches.push(BranchEntry {
            label,
            target: commit.id(),
        });
        if opts.all {
            walk.push(commit.id())?;
        }
    }

    repo.tag_foreach(|oid, name| {
        let name = String::from_utf8_lossy(name);
        let name = name.trim_start_matches("refs/tags/").to_string();
        if let Ok(commit) = repo.find_object(oid, None).and_then(|o| o.peel_to_commit()) {
            let label = RefLabel {
                name,
                kind: RefKind::Tag,
            };
            refs.entry(commit.id()).or_default().push(label.clone());
            // Tags are in the picker too (b: branch, tag & stash picker)
            branches.push(BranchEntry {
                label,
                target: commit.id(),
            });
            if opts.all {
                let _ = walk.push(commit.id());
            }
        }
        true
    })?;
    // The commits stashes were made on, which a deleted branch leaves to them alone: the
    // stashes hang off them rather than off nothing
    if opts.all && opts.stash {
        for base in stash_bases(repo) {
            let _ = walk.push(base);
        }
    }
    for labels in refs.values_mut() {
        labels.sort_by(|a, b| a.kind.cmp(&b.kind).then_with(|| a.name.cmp(&b.name)));
    }
    branches.sort_by(|a, b| {
        a.label
            .kind
            .cmp(&b.label.kind)
            .then_with(|| a.label.name.cmp(&b.label.name))
    });

    let mut commits = Vec::new();
    let mut truncated = false;
    for oid in walk {
        if commits.len() >= opts.limit {
            truncated = true;
            break;
        }
        let commit = repo.find_commit(oid?)?;
        let author = commit.author();
        commits.push(CommitInfo {
            id: commit.id(),
            // For every commit at once, below
            short: String::new(),
            parents: commit.parent_ids().collect(),
            summary: lossy(commit.summary_bytes()),
            body: lossy(commit.body_bytes()),
            author: lossy(Some(author.name_bytes())),
            email: lossy(Some(author.email_bytes())),
            time: author.when().seconds(),
            offset_min: author.when().offset_minutes(),
            branch: None,
            color: 0,
        });
    }
    // With --head-only, only the stashes made on HEAD's history: made on a commit HEAD
    // has, read or not (-n)
    let on_head = |base: Option<Oid>| {
        opts.all
            || head
                .zip(base)
                .is_some_and(|(h, b)| h == b || repo.graph_descendant_of(h, b).unwrap_or(false))
    };
    let stashes = if opts.stash {
        add_stashes(repo, &mut commits, on_head)?
    } else {
        Vec::new()
    };
    // At least as long as core.abbrev asks, as libgit2's are ("auto" is 7)
    let abbrev = repo
        .config()
        .and_then(|c| c.get_i32("core.abbrev"))
        .ok()
        .filter(|n| (4..=40).contains(n))
        .map_or(7, |n| n as usize);
    let ids: Vec<Oid> = commits.iter().map(|c| c.id).collect();
    for (c, short) in commits.iter_mut().zip(short_ids(&ids, abbrev)) {
        c.short = short;
    }
    let index: HashMap<Oid, usize> = commits.iter().enumerate().map(|(i, c)| (c.id, i)).collect();
    // Numbered as git numbers them, the ones not shown too
    for (n, &id) in stashes.iter().enumerate() {
        if !index.contains_key(&id) {
            continue;
        }
        let label = RefLabel {
            name: format!("stash@{{{n}}}"),
            kind: RefKind::Stash,
        };
        refs.entry(id).or_default().push(label.clone());
        branches.push(BranchEntry { label, target: id });
    }

    let primary_name = primary_branch(repo, opts.primary.as_deref())?;
    let remotes: Vec<String> = repo
        .remotes()?
        .iter()
        .flatten()
        .flatten()
        .map(str::to_string)
        .collect();
    let primary_norm = primary_name.as_deref().map(|p| normalize(p, &remotes));
    let g = lay_out(
        &mut commits,
        &tips,
        &stashes,
        None,
        primary_norm.as_deref(),
        &remotes,
        opts.compact,
    );

    Ok(Snapshot {
        workdir: workdir(repo),
        head_name,
        head,
        primary: primary_name,
        commits,
        rows: g.rows,
        commit_row: g.commit_row,
        graph_width: g.width,
        refs,
        branches,
        index,
        truncated,
        remotes,
        tips,
        stashes,
        compact: opts.compact,
    })
}

/// Traces the branches through `commits` and lays out the graph, setting each commit's
/// branch and color. Branches are traced as git-igitt does: from branch `tips`, from
/// the branches merge messages name (one per merged parent), and from `stashes`. Colors
/// hash the branch name, so a branch keeps its color across merges, rebases and
/// restarts. `origins[i][k]` is the position among commit i's own parents of the one
/// its k-th parent came through (in a filtered history), to name merged branches from
/// merge messages; without it, the k-th itself. `primary` is the normalized trunk name.
fn lay_out(
    commits: &mut [CommitInfo],
    tips: &[(String, Oid)],
    stashes: &[Oid],
    origins: Option<&[Vec<usize>]>,
    primary: Option<&str>,
    remotes: &[String],
    compact: bool,
) -> graph::Graph {
    let spec = |name: Option<String>, start: Oid, merge: Option<usize>| {
        let norm = name.as_deref().map(|n| normalize(n, remotes));
        let (persistence, group, color) = match norm.as_deref() {
            Some(n) => (
                persistence(n, primary),
                column_group(n, primary),
                name_color(n, primary),
            ),
            None => (
                graph::PERS_OTHER,
                GROUPS,
                name_color(&start.to_string(), primary),
            ),
        };
        let fork_color = name_color(&format!("fork/{}", norm.as_deref().unwrap_or("")), primary);
        BranchSpec {
            name: norm,
            start,
            merge,
            persistence,
            group,
            color,
            fork_color,
        }
    };
    let mut specs: Vec<BranchSpec> = tips
        .iter()
        .map(|(n, id)| spec(Some(n.clone()), *id, None))
        .collect();
    for (i, c) in commits.iter().enumerate() {
        if c.parents.len() > 1 {
            let (_, names) = parse_merge(&c.summary);
            for (k, &p) in c.parents.iter().enumerate().skip(1) {
                let origin = origins.map_or(k, |o| o[i][k]);
                let name = origin.checked_sub(1).and_then(|o| names.get(o).cloned());
                specs.push(spec(name, p, Some(i)));
            }
        }
    }
    // Stashes go last so real branches claim shared commits first. They share
    // one color.
    let stash_color = name_color("stash", primary);
    for (n, &id) in stashes.iter().enumerate() {
        specs.push(BranchSpec {
            name: Some(format!("stash@{{{n}}}")),
            start: id,
            merge: None,
            persistence: graph::PERS_OTHER,
            // A group after all branches: stashes hang off to the right.
            group: GROUPS + 1,
            color: stash_color,
            fork_color: stash_color,
        });
    }
    let g = {
        let nodes: Vec<Node> = commits
            .iter()
            .map(|c| Node {
                id: c.id,
                parents: &c.parents,
            })
            .collect();
        graph::layout(&nodes, specs, GROUPS, compact)
    };
    for (i, c) in commits.iter_mut().enumerate() {
        c.branch = g.commit_branch[i].clone();
        c.color = g.commit_color[i];
    }
    g
}

impl Snapshot {
    /// The history over just the commits `keep` marks (see `filter`): their parents
    /// rewritten to the nearest kept commits, branch tips moved down to theirs, and the
    /// graph laid out again. Also returns, for each commit of this snapshot, the nearest
    /// kept commit at or below it along its first-parent line, as an index into the new
    /// snapshot.
    pub fn filtered(&self, keep: &[bool]) -> (Snapshot, Vec<Option<usize>>) {
        let n = self.commits.len();
        // Loaded parents of each commit, with their positions among all its parents
        let parents: Vec<Vec<(usize, usize)>> = self
            .commits
            .iter()
            .map(|c| {
                c.parents
                    .iter()
                    .enumerate()
                    .filter_map(|(pos, p)| Some((*self.index.get(p)?, pos)))
                    .collect()
            })
            .collect();
        let first_parent: Vec<Option<usize>> = parents
            .iter()
            .map(|ps| ps.first().filter(|&&(_, pos)| pos == 0).map(|&(p, _)| p))
            .collect();
        let nearest = filter::nearest_kept(&first_parent, keep);

        let mut new_index = vec![usize::MAX; n];
        let mut commits = Vec::new();
        let mut origins = Vec::new();
        for i in (0..n).filter(|&i| keep[i]) {
            new_index[i] = commits.len();
            let rewritten = filter::rewritten_parents(&parents[i], &first_parent, &nearest);
            // In the commit's own parent order: each loaded one rewritten (or dropped),
            // and any beyond what is loaded kept, as in the whole history
            let mut c = self.commits[i].clone();
            let mut ids = Vec::new();
            let mut origin = Vec::new();
            for (pos, p) in self.commits[i].parents.iter().enumerate() {
                let id = if self.index.contains_key(p) {
                    match rewritten.iter().find(|&&(_, o)| o == pos) {
                        Some(&(k, _)) => self.commits[k].id,
                        None => continue,
                    }
                } else {
                    *p
                };
                ids.push(id);
                origin.push(pos);
            }
            c.parents = ids;
            origins.push(origin);
            commits.push(c);
        }
        // A branch whose tip is hidden starts at the nearest commit shown below it
        let tips: Vec<(String, Oid)> = self
            .tips
            .iter()
            .filter_map(|(name, id)| {
                let k = nearest[*self.index.get(id)?]?;
                Some((name.clone(), self.commits[k].id))
            })
            .collect();
        // Hidden stashes aren't among the commits, so they trace nothing
        let primary = self.primary_norm();
        let g = lay_out(
            &mut commits,
            &tips,
            &self.stashes,
            Some(&origins),
            primary.as_deref(),
            &self.remotes,
            self.compact,
        );
        let index = commits.iter().enumerate().map(|(i, c)| (c.id, i)).collect();
        let nearest = nearest
            .into_iter()
            .map(|k| k.map(|k| new_index[k]))
            .collect();
        let view = Snapshot {
            workdir: self.workdir.clone(),
            head_name: self.head_name.clone(),
            head: self.head,
            primary: self.primary.clone(),
            commits,
            rows: g.rows,
            commit_row: g.commit_row,
            graph_width: g.width,
            refs: self.refs.clone(),
            branches: self.branches.clone(),
            index,
            truncated: self.truncated,
            remotes: self.remotes.clone(),
            tips: self.tips.clone(),
            stashes: self.stashes.clone(),
            compact: self.compact,
        };
        (view, nearest)
    }
}

/// The paths commit `id` changes, for the file filter: compared with its first parent,
/// as its Files pane lists them, but without rename detection (much slower), so a
/// renamed file gives both its names.
pub fn changed_paths(repo: &Repository, id: Oid) -> Result<Vec<String>> {
    let commit = repo.find_commit(id)?;
    let diff = diff_with_parent(repo, &commit, &mut DiffOptions::new())?;
    let mut paths: Vec<String> = Vec::new();
    for delta in diff.deltas() {
        for file in [delta.old_file(), delta.new_file()] {
            if let Some(p) = file.path_bytes() {
                let p = String::from_utf8_lossy(p).into_owned();
                // A delta's two sides usually have the same path
                if paths.last() != Some(&p) {
                    paths.push(p);
                }
            }
        }
    }
    Ok(paths)
}

/// Strip a remote prefix: `origin/feature` -> `feature`.
fn normalize(name: &str, remotes: &[String]) -> String {
    let name = name.strip_prefix("refs/heads/").unwrap_or(name);
    if let Some((first, rest)) = name.split_once('/')
        && remotes.iter().any(|r| r == first)
        && !rest.is_empty()
    {
        return rest.to_string();
    }
    name.to_string()
}

/// Stable palette index for a branch name; the primary branch is always 0.
pub fn name_color(name: &str, primary: Option<&str>) -> usize {
    if primary == Some(name) {
        return 0;
    }
    // FNV-1a: deterministic across runs and Rust versions.
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in name.bytes() {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    1 + (h % (graph::PALETTE_SIZE as u64 - 1)) as usize
}

/// Branch names a merge commit's message mentions:
/// (`into` = branch merged into, `merged` = names for parents 2..).
fn parse_merge(summary: &str) -> (Option<String>, Vec<String>) {
    // GitHub: "Merge pull request #12 from owner/branch"
    if let Some(rest) = summary.strip_prefix("Merge pull request #")
        && let Some((_, from)) = rest.split_once(" from ")
    {
        let src = from.split_whitespace().next().unwrap_or("");
        let branch = src.split_once('/').map_or(src, |(_, b)| b);
        return (
            None,
            if branch.is_empty() {
                vec![]
            } else {
                vec![branch.to_string()]
            },
        );
    }
    // Bitbucket: "Merged in feature/x (pull request #3)"
    if let Some(rest) = summary.strip_prefix("Merged in ") {
        let branch = rest.split_whitespace().next().unwrap_or("");
        return (
            None,
            if branch.is_empty() {
                vec![]
            } else {
                vec![branch.to_string()]
            },
        );
    }
    // git / GitLab: "Merge branch 'a'", "Merge branches 'a', 'b' and 'c'",
    // "Merge remote-tracking branch 'origin/a'", optional " into 'b'" / " into b".
    let Some(rest) = summary
        .strip_prefix("Merge branches ")
        .or_else(|| summary.strip_prefix("Merge branch "))
        .or_else(|| summary.strip_prefix("Merge remote-tracking branches "))
        .or_else(|| summary.strip_prefix("Merge remote-tracking branch "))
    else {
        return (None, vec![]);
    };
    let (head, into) = match rest.rsplit_once(" into ") {
        Some((h, i)) => (
            h,
            Some(i.trim().trim_matches('\'').to_string()).filter(|s| !s.is_empty()),
        ),
        None => (rest, None),
    };
    let merged = head
        .split('\'')
        .skip(1)
        .step_by(2)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .collect();
    (into, merged)
}

/// The commits the stash entries were made on (their first parents).
fn stash_bases(repo: &Repository) -> Vec<Oid> {
    let Ok(reflog) = repo.reflog("refs/stash") else {
        return Vec::new();
    };
    reflog
        .iter()
        .filter_map(|e| repo.find_commit(e.id_new()).ok()?.parent_id(0).ok())
        .collect()
}

/// Insert the stash entries (newest first: stash@{0}, stash@{1}, ...) into
/// `commits`, those `show` keeps given the commit they were made on. A stash
/// commit's extra parents (the index and untracked-file snapshots) are left out,
/// so each stash shows as one commit on top of the commit it was made on. Each is
/// placed above that commit, at its place in time order. Returns the ids of all
/// the entries, shown or not, so that the n-th is stash@{n}.
fn add_stashes(
    repo: &Repository,
    commits: &mut Vec<CommitInfo>,
    show: impl Fn(Option<Oid>) -> bool,
) -> Result<Vec<Oid>> {
    let Ok(reflog) = repo.reflog("refs/stash") else {
        return Ok(Vec::new());
    };
    let mut ids = Vec::new();
    for entry in reflog.iter() {
        let id = entry.id_new();
        // Every entry keeps its number, shown or not
        ids.push(id);
        let Ok(commit) = repo.find_commit(id) else {
            continue;
        };
        if commits.iter().any(|c| c.id == id) {
            continue;
        }
        let base = commit.parent_id(0).ok();
        if !show(base) {
            continue;
        }
        let author = commit.author();
        let time = author.when().seconds();
        let base_pos = base.and_then(|b| commits.iter().position(|c| c.id == b));
        let by_time = commits
            .iter()
            .position(|c| c.time <= time)
            .unwrap_or(commits.len());
        let at = base_pos.map_or(by_time, |b| by_time.min(b));
        commits.insert(
            at,
            CommitInfo {
                id,
                // With the other commits' short hashes
                short: String::new(),
                parents: base.into_iter().collect(),
                summary: lossy(commit.summary_bytes()),
                body: lossy(commit.body_bytes()),
                author: lossy(Some(author.name_bytes())),
                email: lossy(Some(author.email_bytes())),
                time,
                offset_min: author.when().offset_minutes(),
                branch: None,
                color: 0,
            },
        );
    }
    Ok(ids)
}

/// Number of named column groups (main | hotfix, release | develop); other
/// branches use the next group. Matches git-igitt's default git-flow model.
const GROUPS: usize = 3;

fn is_main(name: &str, primary: Option<&str>) -> bool {
    primary == Some(name) || matches!(name, "master" | "main" | "trunk")
}

/// Claim priority: which branch owns commits shared with another.
fn persistence(name: &str, primary: Option<&str>) -> u8 {
    if is_main(name, primary) {
        0
    } else if matches!(name, "develop" | "dev") {
        1
    } else if name.starts_with("feature") {
        2
    } else if name.starts_with("release") {
        3
    } else if name.starts_with("hotfix") {
        4
    } else if name.starts_with("bugfix") {
        5
    } else {
        graph::PERS_OTHER
    }
}

/// Column group, left to right.
fn column_group(name: &str, primary: Option<&str>) -> usize {
    if is_main(name, primary) {
        0
    } else if name.starts_with("hotfix") || name.starts_with("release") {
        1
    } else if matches!(name, "develop" | "dev") {
        2
    } else {
        GROUPS
    }
}

/// The trunk branch: shown first and always colored 0.
fn primary_branch(repo: &Repository, explicit: Option<&str>) -> Result<Option<String>> {
    let candidates: &[&str] = match explicit {
        Some(name) => &[name],
        None => &[
            "main",
            "master",
            "trunk",
            "develop",
            "origin/main",
            "origin/master",
        ],
    };
    for name in candidates {
        if repo
            .revparse_single(name)
            .and_then(|o| o.peel_to_commit())
            .is_ok()
        {
            return Ok(Some(name.to_string()));
        }
    }
    match explicit {
        Some(name) => Err(anyhow!("primary branch '{name}' not found")),
        None => Ok(None),
    }
}

/// The commit with the untracked files a stash saved (`git stash -u` or `-a`): its third
/// parent, a commit of their own without parents.
fn stash_untracked<'r>(commit: &git2::Commit<'r>) -> Option<git2::Commit<'r>> {
    let untracked = commit.parent(2).ok()?;
    (commit.parent_count() == 3
        && untracked.parent_count() == 0
        && untracked
            .summary_bytes()
            .is_some_and(|s| s.starts_with(b"untracked files on ")))
    .then_some(untracked)
}

/// The files of `commit` in an index in memory, so nothing is written to the
/// repository: its tree, and for a stash the untracked files it saved, which
/// `git stash show -u` counts among its files.
fn files_of(commit: &git2::Commit) -> Result<git2::Index> {
    let mut files = git2::Index::new()?;
    files.read_tree(&commit.tree()?)?;
    if let Some(untracked) = stash_untracked(commit) {
        let mut saved = git2::Index::new()?;
        saved.read_tree(&untracked.tree()?)?;
        for entry in saved.iter() {
            files.add(&entry)?;
        }
    }
    Ok(files)
}

/// What `commit` changes against its first parent, with `opts`. The untracked files a
/// stash saved are added files, as `git stash show -u` shows them.
fn diff_with_parent<'r>(
    repo: &'r Repository,
    commit: &git2::Commit<'r>,
    opts: &mut DiffOptions,
) -> Result<git2::Diff<'r>> {
    let parent_tree = commit.parent(0).ok().map(|p| p.tree()).transpose()?;
    if stash_untracked(commit).is_none() {
        let tree = commit.tree()?;
        return Ok(repo.diff_tree_to_tree(parent_tree.as_ref(), Some(&tree), Some(opts))?);
    }
    let files = files_of(commit)?;
    Ok(repo.diff_tree_to_index(parent_tree.as_ref(), Some(&files), Some(opts))?)
}

/// Every file of commit `id`, for the file list's `a`: `changed`, the files it changes,
/// among the ones it leaves as they were (`UNCHANGED`), in path order. A file it deletes
/// is listed too, where it was, and so are the untracked files a stash saved.
pub fn all_files(repo: &Repository, id: Oid, changed: &[FileChange]) -> Result<Vec<FileChange>> {
    let commit = repo.find_commit(id)?;
    let listed: HashSet<&[u8]> = changed.iter().map(|f| f.raw_path.as_slice()).collect();
    let mut files = changed.to_vec();
    for entry in files_of(&commit)?.iter() {
        if listed.contains(entry.path.as_slice()) {
            continue;
        }
        files.push(FileChange {
            status: UNCHANGED,
            path: String::from_utf8_lossy(&entry.path).into_owned(),
            old_path: None,
            raw_path: entry.path,
            raw_old_path: None,
            added: 0,
            removed: 0,
        });
    }
    files.sort_by(|a, b| a.raw_path.cmp(&b.raw_path));
    Ok(files)
}

/// The entry at `path` (`/` between folders) in `tree`.
fn tree_entry(
    repo: &Repository,
    tree: &git2::Tree,
    path: &[u8],
) -> Option<git2::TreeEntry<'static>> {
    let mut names = path.split(|&b| b == b'/');
    let mut entry = tree.get_name_bytes(names.next()?)?.to_owned();
    for name in names {
        let folder = repo.find_tree(entry.id()).ok()?;
        entry = folder.get_name_bytes(name)?.to_owned();
    }
    Some(entry)
}

fn diff_for<'r>(repo: &'r Repository, id: Oid, pathspec: Option<&str>) -> Result<git2::Diff<'r>> {
    let commit = repo.find_commit(id)?;
    let mut opts = DiffOptions::new();
    if let Some(p) = pathspec {
        opts.pathspec(p).disable_pathspec_match(true);
    }
    let mut diff = diff_with_parent(repo, &commit, &mut opts)?;
    if pathspec.is_none() {
        diff.find_similar(Some(DiffFindOptions::new().renames(true)))?;
    }
    Ok(diff)
}

pub fn detail(repo: &Repository, id: Oid) -> Result<CommitDetail> {
    let commit = repo.find_commit(id)?;
    let diff = diff_for(repo, id, None)?;
    let mut files = Vec::new();
    for (i, delta) in diff.deltas().enumerate() {
        let status = match delta.status() {
            Delta::Added => 'A',
            Delta::Deleted => 'D',
            Delta::Modified => 'M',
            Delta::Renamed => 'R',
            Delta::Copied => 'C',
            Delta::Typechange => 'T',
            _ => '?',
        };
        let raw_path = delta
            .new_file()
            .path_bytes()
            .or(delta.old_file().path_bytes())
            .unwrap_or_default()
            .to_vec();
        let raw_old_path = (status == 'R' || status == 'C')
            .then(|| delta.old_file().path_bytes().map(<[u8]>::to_vec))
            .flatten();
        let path = String::from_utf8_lossy(&raw_path).into_owned();
        let old_path = raw_old_path
            .as_deref()
            .map(|p| String::from_utf8_lossy(p).into_owned());
        let (added, removed) = match git2::Patch::from_diff(&diff, i) {
            Ok(Some(p)) => p.line_stats().map(|(_, a, d)| (a, d)).unwrap_or((0, 0)),
            _ => (0, 0),
        };
        files.push(FileChange {
            status,
            path,
            old_path,
            raw_path,
            raw_old_path,
            added,
            removed,
        });
    }
    let committer = commit.committer();
    Ok(CommitDetail {
        id,
        parents: commit.parent_ids().collect(),
        message: lossy(Some(commit.message_bytes())).trim_end().to_string(),
        committer: format!(
            "{} <{}>",
            lossy(Some(committer.name_bytes())),
            lossy(Some(committer.email_bytes()))
        ),
        commit_time: committer.when().seconds(),
        commit_offset: committer.when().offset_minutes(),
        files,
    })
}

/// A diff header line with its quoted paths made readable. git (and libgit2) quote a
/// path that has non-ASCII bytes, so `檔案.txt` shows as `"a/\346\252\224\346\241\210.txt"`;
/// like `git -c core.quotePath=false`, such a path is shown as UTF-8 without quotes. A path
/// that needs its quotes (a space, a quote, a control character) keeps them.
fn unquote_paths(line: &str) -> String {
    let mut out = String::with_capacity(line.len());
    let mut rest = line;
    while let Some(start) = rest.find('"') {
        out.push_str(&rest[..start]);
        let after = &rest[start + 1..];
        let mut bytes = Vec::new();
        let mut chars = after.char_indices();
        let mut end = None;
        while let Some((i, c)) = chars.next() {
            match c {
                '"' => {
                    end = Some(i);
                    break;
                }
                '\\' => match chars.next() {
                    Some((_, d @ '0'..='7')) => {
                        let mut v = d.to_digit(8).unwrap_or(0);
                        for _ in 0..2 {
                            match chars.clone().next() {
                                Some((_, o @ '0'..='7')) => {
                                    v = v * 8 + o.to_digit(8).unwrap_or(0);
                                    chars.next();
                                }
                                _ => break,
                            }
                        }
                        bytes.push(v as u8);
                    }
                    Some((_, e)) => bytes.push(match e {
                        'n' => b'\n',
                        't' => b'\t',
                        'r' => b'\r',
                        'a' => 7,
                        'b' => 8,
                        'f' => 12,
                        'v' => 11,
                        other => other as u8,
                    }),
                    None => {}
                },
                c => {
                    let mut buf = [0; 4];
                    bytes.extend_from_slice(c.encode_utf8(&mut buf).as_bytes());
                }
            }
        }
        let Some(end) = end else {
            // Not a quoted path after all
            out.push_str(&rest[start..]);
            return out;
        };
        let path = String::from_utf8_lossy(&bytes);
        if path
            .chars()
            .any(|c| c.is_control() || c == '"' || c == '\\' || c == ' ')
        {
            out.push('"');
            out.push_str(&after[..end]);
            out.push('"');
        } else {
            out.push_str(&path);
        }
        rest = &after[end + 1..];
    }
    out.push_str(rest);
    out
}

/// The diff of one file of a commit against its first parent. Both sides are included so
/// that a rename shows its content diff.
fn single_file_diff<'r>(repo: &'r Repository, id: Oid, f: &FileChange) -> Result<git2::Diff<'r>> {
    let mut opts = DiffOptions::new();
    opts.pathspec(f.raw_path.as_slice())
        .disable_pathspec_match(true);
    if let Some(old) = &f.raw_old_path {
        opts.pathspec(old.as_slice());
    }
    let commit = repo.find_commit(id)?;
    let mut d = diff_with_parent(repo, &commit, &mut opts)?;
    d.find_similar(Some(DiffFindOptions::new().renames(true)))?;
    Ok(d)
}

/// Diff of a single file (or the whole commit when `path` is None).
pub fn file_diff(repo: &Repository, id: Oid, path: Option<&FileChange>) -> Result<Vec<DiffLine>> {
    let diff = match path {
        Some(f) => single_file_diff(repo, id, f)?,
        None => diff_for(repo, id, None)?,
    };
    let mut lines = Vec::new();
    let header = |text| DiffLine {
        kind: DiffKind::Header,
        text,
        new_no: None,
        old_no: None,
    };
    diff.print(git2::DiffFormat::Patch, |_, _, line| {
        let content = String::from_utf8_lossy(line.content())
            .trim_end_matches(['\n', '\r'])
            .replace('\t', "    ");
        let (kind, text) = match line.origin() {
            '+' => (DiffKind::Add, format!("+{content}")),
            '-' => (DiffKind::Del, format!("-{content}")),
            ' ' => (DiffKind::Context, format!(" {content}")),
            'H' => (DiffKind::Hunk, content),
            'F' => {
                lines.extend(content.lines().map(|l| header(unquote_paths(l))));
                return true;
            }
            'B' => (DiffKind::Header, content),
            _ => (DiffKind::Context, content),
        };
        lines.push(DiffLine {
            kind,
            text,
            new_no: line.new_lineno(),
            old_no: line.old_lineno(),
        });
        true
    })?;
    if lines.is_empty() {
        lines.push(header("(no textual changes)".into()));
    }
    Ok(lines)
}

/// A file as of a commit, for the whole-file view: its text at the commit (before it,
/// when the commit deletes the file), and what the commit did to each line. A file the
/// commit leaves as it was (`a` lists those too) is as it is in the commit.
pub fn file_at(repo: &Repository, id: Oid, f: &FileChange) -> Result<FileAt> {
    if f.status == UNCHANGED {
        let tree = repo.find_commit(id)?.tree()?;
        let entry = tree_entry(repo, &tree, &f.raw_path)
            .with_context(|| format!("the commit has no {}", f.path))?;
        let submodule = entry.filemode() == i32::from(git2::FileMode::Commit);
        return file_content(repo, entry.id(), submodule, false);
    }
    let diff = single_file_diff(repo, id, f)?;
    let is_file = |p: Option<&[u8]>| p == Some(f.raw_path.as_slice());
    let Some(idx) = diff
        .deltas()
        .position(|d| is_file(d.new_file().path_bytes()) || is_file(d.old_file().path_bytes()))
    else {
        anyhow::bail!("the commit doesn't change {}", f.path);
    };
    let delta = diff.get_delta(idx).expect("found above");
    let before = delta.status() == git2::Delta::Deleted;
    let side = if before {
        delta.old_file()
    } else {
        delta.new_file()
    };
    let submodule = side.mode() == git2::FileMode::Commit;
    let mut at = file_content(repo, side.id(), submodule, before)?;
    if !before && matches!(at.content, FileContent::Text(_)) {
        add_changes(&diff, idx, &mut at)?;
    }
    Ok(at)
}

/// The file whose content is blob `id` (a submodule's commit when `submodule`), its lines
/// all removed when it is the file `before` a commit that deletes it; a note instead when
/// it isn't shown as text.
fn file_content(repo: &Repository, id: Oid, submodule: bool, before: bool) -> Result<FileAt> {
    let note = |text: String| FileAt {
        content: FileContent::Note(text),
        before,
        marks: Vec::new(),
        removed: Vec::new(),
    };
    if submodule {
        return Ok(note(format!("(submodule at {})", &id.to_string()[..8])));
    }
    let blob = repo.find_blob(id)?;
    if blob.is_binary() {
        return Ok(note(format!("(binary file, {})", size_text(blob.size()))));
    }
    if blob.size() > MAX_FILE {
        return Ok(note(format!(
            "(too large to show: {})",
            size_text(blob.size())
        )));
    }
    let text = String::from_utf8_lossy(blob.content()).into_owned();
    let lines = crate::highlight::line_count(&text);
    Ok(FileAt {
        content: FileContent::Text(text),
        before,
        marks: vec![if before { Mark::Removed } else { Mark::None }; lines],
        removed: Vec::new(),
    })
}

/// What the commit did to the file after it, from its diff: the lines it added or
/// changed (marked), and the lines it removed, each with the index of the line it came
/// before (the number of lines at the end of the file).
fn add_changes(diff: &git2::Diff, idx: usize, at: &mut FileAt) -> Result<()> {
    let lines = at.marks.len();
    let Some(patch) = git2::Patch::from_diff(diff, idx)? else {
        return Ok(());
    };
    for h in 0..patch.num_hunks() {
        let (hunk, count) = patch.hunk(h)?;
        // The index of the line the next change comes before (a hunk without new lines
        // starts after the line it names)
        let start = hunk.new_start() as usize;
        let mut next = if hunk.new_lines() == 0 {
            start
        } else {
            start.saturating_sub(1)
        };
        for l in 0..count {
            let line = patch.line_in_hunk(h, l)?;
            match (line.origin(), line.new_lineno()) {
                ('+', Some(n)) => {
                    if let Some(m) = at.marks.get_mut(n as usize - 1) {
                        *m = Mark::Added;
                    }
                    next = n as usize;
                }
                (' ', Some(n)) => next = n as usize,
                ('-', _) => {
                    let text = String::from_utf8_lossy(line.content());
                    let text = text.strip_suffix('\n').unwrap_or(&text);
                    at.removed.push((next.min(lines), text.to_string()));
                }
                _ => {}
            }
        }
    }
    Ok(())
}

fn size_text(bytes: usize) -> String {
    match bytes {
        b if b >= 1 << 20 => format!("{:.1} MiB", b as f64 / (1 << 20) as f64),
        b if b >= 1 << 10 => format!("{:.1} KiB", b as f64 / 1024.0),
        b => format!("{b} bytes"),
    }
}

/// Short hashes for `ids`: each the shortest prefix, of `min` hex digits at least, that none
/// of the others shares. libgit2's short_id() looks every prefix up among all the objects
/// instead, which lists a folder of loose objects each time: on a network filesystem that
/// took most of the load (320 ms of 375 for a 1,900-commit repository, against 0.3 ms).
fn short_ids(ids: &[Oid], min: usize) -> Vec<String> {
    let hex: Vec<String> = ids.iter().map(Oid::to_string).collect();
    let mut order: Vec<usize> = (0..hex.len()).collect();
    order.sort_unstable_by(|&a, &b| hex[a].cmp(&hex[b]));
    // A prefix one digit longer than what a hash shares with its neighbors in that order
    let shared = |a: &str, b: &str| a.bytes().zip(b.bytes()).take_while(|(x, y)| x == y).count();
    let mut len = vec![min; hex.len()];
    for pair in order.windows(2) {
        let n = shared(&hex[pair[0]], &hex[pair[1]]) + 1;
        len[pair[0]] = len[pair[0]].max(n);
        len[pair[1]] = len[pair[1]].max(n);
    }
    hex.iter()
        .zip(len)
        .map(|(h, n)| h[..n.min(h.len())].to_string())
        .collect()
}

/// Building test repositories.
#[cfg(test)]
pub(crate) mod testing {
    use git2::{Oid, Repository};

    use super::{BranchEntry, Snapshot};

    /// A snapshot with just these refs in the picker.
    pub fn with_branches(branches: Vec<BranchEntry>) -> Snapshot {
        Snapshot {
            branches,
            ..Default::default()
        }
    }

    pub fn scratch_dir(name: &str) -> std::path::PathBuf {
        let dir =
            std::env::temp_dir().join(format!("git-graph-test-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        dir
    }

    /// Commits `changes` (path, new content; `None` deletes it) on top of the first of
    /// `parents`, at `minute` (so graph order doesn't depend on the clock), without
    /// touching the working tree.
    pub fn commit(
        repo: &Repository,
        parents: &[Oid],
        changes: &[(&str, Option<&str>)],
        minute: i64,
        msg: &str,
    ) -> Oid {
        let mut index = git2::Index::new().unwrap();
        if let Some(&p) = parents.first() {
            index
                .read_tree(&repo.find_commit(p).unwrap().tree().unwrap())
                .unwrap();
        }
        for &(path, content) in changes {
            let Some(content) = content else {
                index.remove_path(std::path::Path::new(path)).unwrap();
                continue;
            };
            index
                .add(&git2::IndexEntry {
                    ctime: git2::IndexTime::new(0, 0),
                    mtime: git2::IndexTime::new(0, 0),
                    dev: 0,
                    ino: 0,
                    mode: 0o100644,
                    uid: 0,
                    gid: 0,
                    file_size: content.len() as u32,
                    id: repo.blob(content.as_bytes()).unwrap(),
                    flags: 0,
                    flags_extended: 0,
                    path: path.as_bytes().to_vec(),
                })
                .unwrap();
        }
        let tree = repo.find_tree(index.write_tree_to(repo).unwrap()).unwrap();
        let sig =
            git2::Signature::new("t", "t@example.com", &git2::Time::new(minute * 60, 0)).unwrap();
        let parents: Vec<git2::Commit> = parents
            .iter()
            .map(|&p| repo.find_commit(p).unwrap())
            .collect();
        let parents: Vec<&git2::Commit> = parents.iter().collect();
        repo.commit(None, &sig, &sig, msg, &tree, &parents).unwrap()
    }

    /// A small git-flow history (oldest first), with `main` checked out:
    ///
    /// ```text
    /// c1  README.md, src/a.rs         main
    /// c2  src/a.rs                    main
    /// f1  src/b.rs                    feature (deleted after the merge)
    /// f2  README.md                   feature
    /// c3  src/a.rs                    main
    /// M   Merge branch 'feature'      main: brings in README.md and src/b.rs
    /// c4  src/a.rs                    main (tip)
    /// w1  notes.txt                   wip (tip), forked from c3
    /// ```
    pub fn flow_repo(name: &str) -> (std::path::PathBuf, Repository) {
        let dir = scratch_dir(name);
        let repo = Repository::init(&dir).unwrap();
        let c1 = commit(
            &repo,
            &[],
            &[("README.md", Some("v1")), ("src/a.rs", Some("a1"))],
            1,
            "c1",
        );
        let c2 = commit(&repo, &[c1], &[("src/a.rs", Some("a2"))], 2, "c2");
        let f1 = commit(&repo, &[c2], &[("src/b.rs", Some("b1"))], 3, "f1");
        let f2 = commit(&repo, &[f1], &[("README.md", Some("v2"))], 4, "f2");
        let c3 = commit(&repo, &[c2], &[("src/a.rs", Some("a3"))], 5, "c3");
        let m = commit(
            &repo,
            &[c3, f2],
            &[("README.md", Some("v2")), ("src/b.rs", Some("b1"))],
            6,
            "Merge branch 'feature'",
        );
        let c4 = commit(&repo, &[m], &[("src/a.rs", Some("a4"))], 7, "c4");
        let w1 = commit(&repo, &[c3], &[("notes.txt", Some("n"))], 8, "w1");
        for (name, id) in [("main", c4), ("wip", w1)] {
            repo.branch(name, &repo.find_commit(id).unwrap(), true)
                .unwrap();
        }
        repo.set_head("refs/heads/main").unwrap();
        (dir, repo)
    }
}

#[cfg(test)]
mod tests {
    use super::testing::{commit, flow_repo};
    use super::*;
    use crate::matcher::Matcher;

    fn v(xs: &[&str]) -> Vec<String> {
        xs.iter().map(|s| s.to_string()).collect()
    }

    fn opts() -> LoadOptions {
        LoadOptions {
            all: true,
            limit: 1000,
            primary: None,
            compact: true,
            stash: false,
        }
    }

    /// The commits `filters` keep, through the same path index the app uses.
    fn keep(repo: &Repository, snap: &Snapshot, filters: &[&str]) -> Vec<bool> {
        let mut paths = filter::PathIndex::default();
        for c in &snap.commits {
            paths.insert(c.id, changed_paths(repo, c.id).unwrap());
        }
        let filters: Vec<Matcher> = filters
            .iter()
            .map(|f| Matcher::new(f, true).unwrap())
            .collect();
        paths.keep(snap.commits.iter().map(|c| c.id), &filters)
    }

    fn summaries(snap: &Snapshot) -> Vec<&str> {
        snap.commits.iter().map(|c| c.summary.as_str()).collect()
    }

    /// The graph as `--print` draws it, without the trailing spaces.
    fn drawn(snap: &Snapshot) -> Vec<String> {
        snap.rows
            .iter()
            .map(|r| r.cells.iter().map(graph::Cell::ch).collect::<String>())
            .map(|s| s.trim_end().to_string())
            .collect()
    }

    /// Stashes `path` changed to `content` at `minute`, made on `branch` (created at `tip`
    /// when given) or without one on a detached HEAD at `tip`, then goes back to `main`.
    fn stash_on(
        repo: &mut Repository,
        branch: Option<&str>,
        tip: Option<Oid>,
        (path, content): (&str, &str),
        minute: i64,
    ) -> Oid {
        match (branch, tip) {
            (Some(b), tip) => {
                if let Some(t) = tip {
                    repo.branch(b, &repo.find_commit(t).unwrap(), true).unwrap();
                }
                repo.set_head(&format!("refs/heads/{b}")).unwrap();
            }
            (None, Some(t)) => repo.set_head_detached(t).unwrap(),
            (None, None) => unreachable!("a branch or a commit"),
        }
        repo.checkout_head(Some(git2::build::CheckoutBuilder::new().force()))
            .unwrap();
        std::fs::write(repo.workdir().unwrap().join(path), content).unwrap();
        let sig =
            git2::Signature::new("t", "t@example.com", &git2::Time::new(minute * 60, 0)).unwrap();
        let stash = repo.stash_save2(&sig, Some("wip"), None).unwrap();
        repo.set_head("refs/heads/main").unwrap();
        stash
    }

    #[test]
    fn a_stash_on_a_deleted_branch_brings_the_commit_it_was_made_on() {
        let (dir, mut repo) = flow_repo("stash-base");
        // e1 on tmp, which forks from main's tip c4, is stashed on and then deleted
        let c4 = repo.refname_to_id("refs/heads/main").unwrap();
        let e1 = commit(&repo, &[c4], &[("e.txt", Some("e\n"))], 9, "e1");
        let stash = stash_on(&mut repo, Some("tmp"), Some(e1), ("e.txt", "e2\n"), 10);
        repo.find_branch("tmp", BranchType::Local)
            .unwrap()
            .delete()
            .unwrap();

        let snap = load(
            &repo,
            &LoadOptions {
                stash: true,
                ..opts()
            },
        )
        .unwrap();
        assert_eq!(snap.commits[0].id, stash);
        assert_eq!(summaries(&snap)[..3], ["On tmp: wip", "e1", "w1"]);
        // The stash hangs off e1, which forks from c4 (across wip's line)
        assert_eq!(
            drawn(&snap)[..5],
            ["    ●", "    ●", "  ● │", "╭─┼─╯", "● │"]
        );
        // Without the stashes, nothing brings e1
        let snap = load(&repo, &opts()).unwrap();
        assert!(!snap.index.contains_key(&e1));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn head_only_shows_the_stashes_made_on_heads_history() {
        let (dir, mut repo) = flow_repo("stash-head-only");
        let id = |snap: &Snapshot, summary: &str| {
            snap.commits
                .iter()
                .find(|c| c.summary == summary)
                .unwrap()
                .id
        };
        let c2 = id(&load(&repo, &opts()).unwrap(), "c2");
        // stash@{2} on c2 (detached), stash@{1} on main's tip, stash@{0} on wip's
        let old = stash_on(&mut repo, None, Some(c2), ("src/a.rs", "old"), 9);
        let on_main = stash_on(&mut repo, Some("main"), None, ("src/a.rs", "m"), 10);
        let on_wip = stash_on(&mut repo, Some("wip"), None, ("notes.txt", "w"), 11);
        let head_only = LoadOptions {
            all: false,
            stash: true,
            ..opts()
        };

        let snap = load(&repo, &head_only).unwrap();
        assert!(!snap.index.contains_key(&on_wip));
        // The others keep their numbers, in the graph and in the picker
        let label = |id| {
            snap.refs[&id]
                .iter()
                .map(|l| l.name.as_str())
                .collect::<Vec<_>>()
        };
        assert_eq!(label(on_main), ["stash@{1}"]);
        assert_eq!(label(old), ["stash@{2}"]);
        let picked: Vec<&str> = snap
            .branches
            .iter()
            .filter(|b| b.label.kind == RefKind::Stash)
            .map(|b| b.label.name.as_str())
            .collect();
        assert_eq!(picked, ["stash@{1}", "stash@{2}"]);
        // and no column is kept for the hidden one
        assert_eq!(
            summaries(&snap),
            [
                "On main: wip",
                "On (no branch): wip",
                "c4",
                "Merge branch 'feature'",
                "c3",
                "f2",
                "f1",
                "c2",
                "c1"
            ]
        );
        assert_eq!(
            drawn(&snap),
            [
                "  ●",
                "╭─╯ ●",
                "●   │",
                "○<╮ │",
                "● │ │",
                "│ ● │",
                "│ ● │",
                "├─┴─╯",
                "●",
                "●"
            ]
        );
        // Made on HEAD's history, not on what was read: from 2 commits, the stash on c2
        // still shows
        let snap = load(
            &repo,
            &LoadOptions {
                limit: 2,
                ..head_only
            },
        )
        .unwrap();
        assert!(snap.index.contains_key(&old));
        assert!(!snap.index.contains_key(&c2));
        // Without --head-only, all three
        let snap = load(
            &repo,
            &LoadOptions {
                stash: true,
                ..opts()
            },
        )
        .unwrap();
        assert!(
            [old, on_main, on_wip]
                .iter()
                .all(|s| snap.index.contains_key(s))
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn short_hashes_are_the_shortest_prefixes_no_other_commit_shares() {
        let id = |s: &str| Oid::from_str(s).unwrap();
        let ids = [
            id("1234567aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"),
            id("ffffffffffffffffffffffffffffffffffffffff"),
            id("1234567bcccccccccccccccccccccccccccccccc"),
            id("1234567abbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"),
        ];
        let shorts = ["1234567aa", "fffffff", "1234567b", "1234567ab"];
        assert_eq!(short_ids(&ids, 7), shorts);
        // In a repository, the same as libgit2's, core.abbrev included
        let (dir, repo) = flow_repo("short-hashes");
        for abbrev in [None, Some("10"), Some("auto")] {
            if let Some(a) = abbrev {
                repo.config().unwrap().set_str("core.abbrev", a).unwrap();
            }
            let snap = load(&repo, &opts()).unwrap();
            assert!(!snap.commits.is_empty());
            for c in &snap.commits {
                let commit = repo.find_commit(c.id).unwrap();
                let libgit2 = commit.as_object().short_id().unwrap();
                assert_eq!(c.short, libgit2.as_str().unwrap(), "{abbrev:?}");
            }
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn keeping_every_commit_draws_the_same_graph() {
        let (dir, repo) = flow_repo("keep-all");
        // The whole history, and one cut short by -n (parents beyond it stay)
        for limit in [1000, 5] {
            let full = load(&repo, &LoadOptions { limit, ..opts() }).unwrap();
            let (view, nearest) = full.filtered(&vec![true; full.commits.len()]);
            let rows = |s: &Snapshot| -> Vec<String> {
                let row = |r: &Row| r.cells.iter().map(graph::Cell::ch).collect();
                s.rows.iter().map(row).collect()
            };
            assert_eq!(rows(&view), rows(&full), "limit {limit}");
            let commits = |s: &Snapshot| -> Vec<(Oid, Vec<Oid>, Option<String>, usize)> {
                let c = |c: &CommitInfo| (c.id, c.parents.clone(), c.branch.clone(), c.color);
                s.commits.iter().map(c).collect()
            };
            assert_eq!(commits(&view), commits(&full), "limit {limit}");
            let all: Vec<Option<usize>> = (0..full.commits.len()).map(Some).collect();
            assert_eq!(nearest, all);
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn file_filter_keeps_commits_that_change_matching_files() {
        let (dir, repo) = flow_repo("filter");
        let full = load(&repo, &opts()).unwrap();
        assert_eq!(
            summaries(&full),
            [
                "w1",
                "c4",
                "Merge branch 'feature'",
                "c3",
                "f2",
                "f1",
                "c2",
                "c1"
            ]
        );

        // The merge counts too: compared with its first parent it brings in README.md
        let (view, nearest) = full.filtered(&keep(&repo, &full, &["readme"]));
        assert_eq!(summaries(&view), ["Merge branch 'feature'", "f2", "c1"]);
        let id = |s: &str| full.commits.iter().find(|c| c.summary == s).unwrap().id;
        // Parents skip the hidden commits: the merge's trunk side ends at c1
        assert_eq!(view.commits[0].parents, [id("c1"), id("f2")]);
        assert_eq!(view.commits[1].parents, [id("c1")]);
        // The merged branch is still named from the merge message
        let branches: Vec<_> = view.commits.iter().map(|c| c.branch.as_deref()).collect();
        assert_eq!(branches, [Some("main"), Some("feature"), Some("main")]);
        // Hidden commits lead to the nearest one shown on their first-parent line
        assert_eq!(nearest[0], Some(2)); // w1 -> c3 -> c2 -> c1
        assert_eq!(nearest[1], Some(0)); // c4 -> the merge
        let rows: Vec<String> = view
            .rows
            .iter()
            .map(|r| r.cells.iter().map(graph::Cell::ch).collect::<String>())
            .map(|s| s.trim_end().to_string())
            .collect();
        assert_eq!(rows, ["○<╮", "│ ●", "├─╯", "●"]);

        // `!`: commits that change something other than Rust files
        let (view, _) = full.filtered(&keep(&repo, &full, &[r"!\.rs$"]));
        assert_eq!(
            summaries(&view),
            ["w1", "Merge branch 'feature'", "f2", "c1"]
        );
        // Nothing matches: an empty history
        let (view, nearest) = full.filtered(&keep(&repo, &full, &["nothing"]));
        assert!(view.commits.is_empty() && view.rows.is_empty());
        assert!(nearest.iter().all(Option::is_none));

        // A rename gives both names (the filter doesn't detect renames)
        let c4 = id("c4");
        let renamed = commit(
            &repo,
            &[c4],
            &[("src/a.rs", None), ("src/z.rs", Some("a4"))],
            9,
            "rename",
        );
        assert_eq!(
            changed_paths(&repo, renamed).unwrap(),
            ["src/a.rs", "src/z.rs"]
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn quoted_paths_become_readable() {
        assert_eq!(
            unquote_paths(
                r#"diff --git "a/\346\252\224\346\241\210.txt" "b/\346\252\224\346\241\210.txt""#
            ),
            "diff --git a/檔案.txt b/檔案.txt"
        );
        assert_eq!(
            unquote_paths(r#"--- "a/\346\252\224 x.txt""#),
            r#"--- "a/\346\252\224 x.txt""#
        );
        assert_eq!(unquote_paths("+++ b/plain.txt"), "+++ b/plain.txt");
        assert_eq!(
            unquote_paths(r#"rename from "\344\270\255""#),
            "rename from 中"
        );
    }

    #[test]
    fn parses_merge_messages() {
        assert_eq!(
            parse_merge("Merge branch 'feature/x'"),
            (None, v(&["feature/x"]))
        );
        assert_eq!(
            parse_merge("Merge branch 'fix' into develop"),
            (Some("develop".into()), v(&["fix"]))
        );
        assert_eq!(
            parse_merge("Merge branch 'a' into 'main'"),
            (Some("main".into()), v(&["a"]))
        );
        assert_eq!(
            parse_merge("Merge branches 'a', 'b' and 'c'"),
            (None, v(&["a", "b", "c"]))
        );
        assert_eq!(
            parse_merge("Merge remote-tracking branch 'origin/dev'"),
            (None, v(&["origin/dev"]))
        );
        assert_eq!(
            parse_merge("Merge branch 'x' of github.com:o/r"),
            (None, v(&["x"]))
        );
        assert_eq!(
            parse_merge("Merge pull request #81 from git-bahn/bugfix/cargo-install"),
            (None, v(&["bugfix/cargo-install"]))
        );
        assert_eq!(
            parse_merge("Merged in feature/y (pull request #3)"),
            (None, v(&["feature/y"]))
        );
        assert_eq!(parse_merge("Merge tag 'v1.0'"), (None, vec![]));
        assert_eq!(parse_merge("Fix merge bug"), (None, vec![]));
    }

    #[test]
    fn normalizes_remote_names() {
        let remotes = v(&["origin", "upstream"]);
        assert_eq!(normalize("origin/feature/x", &remotes), "feature/x");
        assert_eq!(normalize("feature/x", &remotes), "feature/x");
        assert_eq!(normalize("upstream/main", &remotes), "main");
    }

    #[test]
    fn name_color_is_stable_and_reserves_primary() {
        assert_eq!(name_color("main", Some("main")), 0);
        let c = name_color("feature/x", Some("main"));
        assert_eq!(c, name_color("feature/x", None));
        assert!((1..graph::PALETTE_SIZE).contains(&c));
    }
}

#[cfg(test)]
mod file_tests {
    use super::testing::{commit, scratch_dir};
    use super::*;

    /// The commit's changed files by path.
    fn file<'a>(detail: &'a CommitDetail, path: &str) -> &'a FileChange {
        detail.files.iter().find(|f| f.path == path).unwrap()
    }

    #[test]
    fn whole_file_knows_what_the_commit_added_and_removed() {
        let dir = scratch_dir("file-at");
        let repo = Repository::init(&dir).unwrap();
        let c1 = commit(
            &repo,
            &[],
            &[
                ("f.txt", Some("a\nb\nc\nd\ne\nf\ng\n")),
                ("gone.txt", Some("x\ny\n")),
                ("bin", Some("\0\u{1}")),
                ("head.txt", Some("a\nb\nc\n")),
                ("emptied.txt", Some("x\ny\n")),
            ],
            1,
            "c1",
        );
        // b changed, d removed, "new" added, g removed at the end
        let c2 = commit(
            &repo,
            &[c1],
            &[
                ("f.txt", Some("a\nB\nc\ne\nnew\nf\n")),
                ("gone.txt", None),
                ("bin", Some("\0\u{2}")),
                ("head.txt", Some("c\n")),
                ("emptied.txt", Some("")),
            ],
            2,
            "c2",
        );
        let detail = detail(&repo, c2).unwrap();

        let at = file_at(&repo, c2, file(&detail, "f.txt")).unwrap();
        assert_eq!(at.content, FileContent::Text("a\nB\nc\ne\nnew\nf\n".into()));
        assert!(!at.before);
        use Mark::{Added, Removed};
        let none = Mark::None;
        assert_eq!(at.marks, [none, Added, none, none, Added, none]);
        // Each removed line with the line it came before: b (changed to B) before B, d
        // before e, and g after the last line
        let removed: Vec<(usize, &str)> =
            at.removed.iter().map(|(i, s)| (*i, s.as_str())).collect();
        assert_eq!(removed, [(1, "b"), (3, "d"), (6, "g")]);
        // Lines removed at the top come before the first line; a file left empty has
        // only removed lines
        for (path, want) in [
            ("head.txt", [(0, "a"), (0, "b")]),
            ("emptied.txt", [(0, "x"), (0, "y")]),
        ] {
            let at = file_at(&repo, c2, file(&detail, path)).unwrap();
            let removed: Vec<(usize, &str)> =
                at.removed.iter().map(|(i, s)| (*i, s.as_str())).collect();
            assert_eq!(removed, want, "{path}");
            assert!(at.marks.iter().all(|&m| m == none));
        }

        // A deleted file as it was, every line removed
        let at = file_at(&repo, c2, file(&detail, "gone.txt")).unwrap();
        assert_eq!(at.content, FileContent::Text("x\ny\n".into()));
        assert!(at.before);
        assert_eq!(at.marks, [Removed, Removed]);
        assert!(at.removed.is_empty());

        // A binary file is a note
        let at = file_at(&repo, c2, file(&detail, "bin")).unwrap();
        assert_eq!(
            at.content,
            FileContent::Note("(binary file, 2 bytes)".into())
        );

        // The diff lines know their line numbers on both sides
        let lines = file_diff(&repo, c2, Some(file(&detail, "f.txt"))).unwrap();
        let numbered: Vec<(Option<u32>, Option<u32>, &str)> = lines
            .iter()
            .filter(|l| l.kind != DiffKind::Header && l.kind != DiffKind::Hunk)
            .map(|l| (l.old_no, l.new_no, l.text.as_str()))
            .collect();
        assert_eq!(
            numbered[..3],
            [
                (Some(1), Some(1), " a"),
                (Some(2), None, "-b"),
                (None, Some(2), "+B"),
            ]
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Each file's status and path.
    fn statuses(files: &[FileChange]) -> Vec<(char, &str)> {
        files.iter().map(|f| (f.status, f.path.as_str())).collect()
    }

    #[test]
    fn all_files_are_the_commits_files_with_what_it_changes() {
        let dir = scratch_dir("all-files");
        let repo = Repository::init(&dir).unwrap();
        let c1 = commit(
            &repo,
            &[],
            &[
                ("a.txt", Some("a\n")),
                ("b.txt", Some("b\n")),
                ("dir/c.txt", Some("c\n")),
            ],
            1,
            "c1",
        );
        let c2 = commit(
            &repo,
            &[c1],
            &[
                ("a.txt", None),
                ("b.txt", Some("b2\n")),
                ("dir/d.txt", Some("d\n")),
            ],
            2,
            "c2",
        );
        let all = |id| all_files(&repo, id, &detail(&repo, id).unwrap().files).unwrap();
        // A first commit adds them all
        assert_eq!(
            statuses(&all(c1)),
            [('A', "a.txt"), ('A', "b.txt"), ('A', "dir/c.txt")]
        );
        // The commit's files in path order, the ones it changes marked, the one it
        // deletes where it was
        let files = all(c2);
        assert_eq!(
            statuses(&files),
            [
                ('D', "a.txt"),
                ('M', "b.txt"),
                (' ', "dir/c.txt"),
                ('A', "dir/d.txt")
            ]
        );
        // The others are the commit's tree, as git ls-tree -r lists it
        let mut tree = Vec::new();
        repo.find_commit(c2)
            .unwrap()
            .tree()
            .unwrap()
            .walk(git2::TreeWalkMode::PreOrder, |folder, e| {
                if e.kind() == Some(git2::ObjectType::Blob) {
                    tree.push(format!("{folder}{}", e.name().unwrap()));
                }
                git2::TreeWalkResult::Ok
            })
            .unwrap();
        let listed: Vec<&str> = files
            .iter()
            .filter(|f| f.status != 'D')
            .map(|f| f.path.as_str())
            .collect();
        assert_eq!(listed, tree);
        // A file the commit leaves as it was is shown whole as it is, in a folder too
        let at = file_at(&repo, c2, file_in(&files, "dir/c.txt")).unwrap();
        assert_eq!(at.content, FileContent::Text("c\n".into()));
        assert_eq!(at.marks, [Mark::None]);
        assert!(!at.before && at.removed.is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn file_in<'a>(files: &'a [FileChange], path: &str) -> &'a FileChange {
        files.iter().find(|f| f.path == path).unwrap()
    }

    /// How many files there are under `dir`, folders included.
    fn files_under(dir: &std::path::Path) -> usize {
        std::fs::read_dir(dir).map_or(0, |entries| {
            entries.flatten().map(|e| 1 + files_under(&e.path())).sum()
        })
    }

    #[test]
    fn a_stash_lists_the_untracked_files_it_saved() {
        let dir = scratch_dir("stash-untracked");
        let mut repo = Repository::init(&dir).unwrap();
        let c1 = commit(
            &repo,
            &[],
            &[("a.txt", Some("a\n")), ("b.txt", Some("b\n"))],
            1,
            "c1",
        );
        repo.branch("main", &repo.find_commit(c1).unwrap(), true)
            .unwrap();
        repo.set_head("refs/heads/main").unwrap();
        repo.checkout_head(Some(git2::build::CheckoutBuilder::new().force()))
            .unwrap();
        // A change to a.txt, and two files git doesn't track yet
        std::fs::write(dir.join("a.txt"), "a2\n").unwrap();
        std::fs::create_dir(dir.join("new")).unwrap();
        std::fs::write(dir.join("new/x.txt"), "x\n").unwrap();
        std::fs::write(dir.join("u.txt"), "u\n").unwrap();
        let sig = git2::Signature::new("t", "t@example.com", &git2::Time::new(120, 0)).unwrap();
        let stash = repo
            .stash_save2(&sig, Some("wip"), Some(git2::StashFlags::INCLUDE_UNTRACKED))
            .unwrap();
        let objects = files_under(&dir.join(".git/objects"));

        // Listed as git stash show -u lists them
        let d = detail(&repo, stash).unwrap();
        let files: Vec<(char, &str, usize)> = d
            .files
            .iter()
            .map(|f| (f.status, f.path.as_str(), f.added))
            .collect();
        assert_eq!(
            files,
            [('M', "a.txt", 1), ('A', "new/x.txt", 1), ('A', "u.txt", 1)]
        );
        assert_eq!(
            changed_paths(&repo, stash).unwrap(),
            ["a.txt", "new/x.txt", "u.txt"]
        );
        // with their diffs, one by one and in the whole diff, and shown whole
        let u = file(&d, "u.txt");
        assert!(
            file_diff(&repo, stash, Some(u))
                .unwrap()
                .iter()
                .any(|l| l.text == "+u")
        );
        assert!(
            file_diff(&repo, stash, None)
                .unwrap()
                .iter()
                .any(|l| l.text == "+x")
        );
        let at = file_at(&repo, stash, u).unwrap();
        assert_eq!(at.content, FileContent::Text("u\n".into()));
        assert_eq!(at.marks, [Mark::Added]);
        // With all the stash's files (a), the untracked ones among them
        assert_eq!(
            statuses(&all_files(&repo, stash, &d.files).unwrap()),
            [
                ('M', "a.txt"),
                (' ', "b.txt"),
                ('A', "new/x.txt"),
                ('A', "u.txt")
            ]
        );
        // Nothing was written to the repository to put them together
        assert_eq!(files_under(&dir.join(".git/objects")), objects);

        // A merge of three that only looks like a stash keeps its own files
        let root = commit(&repo, &[], &[("r.txt", Some("r\n"))], 3, "untracked: no");
        let b = commit(&repo, &[c1], &[("b.txt", Some("b2\n"))], 4, "b");
        let m = commit(
            &repo,
            &[c1, b, root],
            &[("b.txt", Some("b2\n"))],
            5,
            "Merge",
        );
        let d = detail(&repo, m).unwrap();
        assert_eq!(statuses(&d.files), [('M', "b.txt")]);
        assert_eq!(
            statuses(&all_files(&repo, m, &d.files).unwrap()),
            [(' ', "a.txt"), ('M', "b.txt")]
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
