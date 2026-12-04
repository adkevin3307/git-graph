//! The file filter (`&`): which commits change a file whose path matches, and the
//! history over just those commits.
//!
//! A commit's changed files are the ones its Files pane lists: compared with its first
//! parent, so a merge lists what it brought in (but without rename detection, so a
//! renamed file gives both its names). A commit is shown when at least one of its files
//! passes every filter; a filter starting with `!` passes the files it doesn't match.
//!
//! Hidden commits leave the graph the way `git log -- <path>` simplifies history: each
//! parent of a shown commit becomes the nearest shown commit along that parent's
//! first-parent line. A hidden merge changes no matching file compared with its first
//! parent, so that line is the one that explains the files' history.

use std::collections::HashMap;

use git2::Oid;

use crate::matcher::Matcher;

/// The changed paths of the commits scanned so far, each path stored once.
#[derive(Default)]
pub struct PathIndex {
    paths: Vec<String>,
    ids: HashMap<String, u32>,
    commits: HashMap<Oid, Box<[u32]>>,
}

impl PathIndex {
    pub fn contains(&self, id: &Oid) -> bool {
        self.commits.contains_key(id)
    }

    pub fn insert(&mut self, id: Oid, paths: Vec<String>) {
        let list = paths.into_iter().map(|p| self.intern(p)).collect();
        self.commits.insert(id, list);
    }

    fn intern(&mut self, path: String) -> u32 {
        if let Some(&i) = self.ids.get(&path) {
            return i;
        }
        let i = self.paths.len() as u32;
        self.paths.push(path.clone());
        self.ids.insert(path, i);
        i
    }

    /// For each of `ids`: whether one of its changed files passes every filter. Each
    /// path is matched once, however many commits change it.
    pub fn keep(&self, ids: impl Iterator<Item = Oid>, filters: &[Matcher]) -> Vec<bool> {
        let passes: Vec<bool> = self
            .paths
            .iter()
            .map(|p| filters.iter().all(|f| f.is_match(p)))
            .collect();
        ids.map(|id| {
            self.commits
                .get(&id)
                .is_some_and(|ps| ps.iter().any(|&p| passes[p as usize]))
        })
        .collect()
    }
}

/// For each commit (in graph order: children before parents), the nearest kept commit at
/// or below it along its first-parent line, if there is one. `first_parent[i]` is commit
/// i's first parent among the loaded commits.
pub fn nearest_kept(first_parent: &[Option<usize>], keep: &[bool]) -> Vec<Option<usize>> {
    let mut nearest = vec![None; keep.len()];
    // Parents come after their children, so each one is done before it is needed
    for i in (0..keep.len()).rev() {
        nearest[i] = if keep[i] {
            Some(i)
        } else {
            first_parent[i].and_then(|p| nearest.get(p).copied().flatten())
        };
    }
    nearest
}

/// The parents of a kept commit in the filtered history. `parents` are its parents
/// among the loaded commits, with each one's position among all its parents; each
/// becomes the nearest kept commit along its first-parent line. A parent reached twice
/// is kept once, and a rewritten later parent that the first one already leads to is
/// dropped (it would draw a merge from a commit already below on the same line).
/// Returns (kept commit, position of the parent it came through).
pub fn rewritten_parents(
    parents: &[(usize, usize)],
    first_parent: &[Option<usize>],
    nearest: &[Option<usize>],
) -> Vec<(usize, usize)> {
    let mut out: Vec<(usize, usize)> = Vec::new();
    for &(p, pos) in parents {
        let Some(k) = nearest[p] else { continue };
        if out.iter().any(|&(o, _)| o == k) {
            continue;
        }
        if k != p
            && let Some(&(first, _)) = out.first()
            && reaches(first, k, first_parent, nearest)
        {
            continue;
        }
        out.push((k, pos));
    }
    out
}

/// Whether kept commit `to` is on the kept first-parent line below kept commit `from`.
fn reaches(
    from: usize,
    to: usize,
    first_parent: &[Option<usize>],
    nearest: &[Option<usize>],
) -> bool {
    let mut cur = from;
    // Ancestors come later in graph order, so the walk stops once it passes `to`
    while cur < to {
        match first_parent[cur].and_then(|p| nearest[p]) {
            Some(next) => cur = next,
            None => return false,
        }
    }
    cur == to
}

#[cfg(test)]
mod tests {
    use super::*;

    fn id(n: u8) -> Oid {
        Oid::from_bytes(&[n; 20]).unwrap()
    }

    fn index(commits: &[(u8, &[&str])]) -> PathIndex {
        let mut ix = PathIndex::default();
        for &(c, paths) in commits {
            ix.insert(id(c), paths.iter().map(|p| p.to_string()).collect());
        }
        ix
    }

    fn keep(ix: &PathIndex, filters: &[&str]) -> Vec<bool> {
        let filters: Vec<Matcher> = filters
            .iter()
            .map(|f| Matcher::new(f, true).unwrap())
            .collect();
        ix.keep((1..=4).map(id), &filters)
    }

    #[test]
    fn commits_with_a_file_passing_every_filter_are_kept() {
        let ix = index(&[
            (1, &["README.md", "src/app.rs"]),
            (2, &["Cargo.lock"]),
            (3, &["src/ui.rs", "Cargo.lock"]),
            // 4 was never scanned (or changes nothing): never kept
        ]);
        assert_eq!(keep(&ix, &["src/"]), [true, false, true, false]);
        // Smart case, and a regex
        assert_eq!(keep(&ix, &[r"readme\.md$"]), [true, false, false, false]);
        // `!`: commits that change something other than the lock file
        assert_eq!(keep(&ix, &[r"!\.lock$"]), [true, false, true, false]);
        // Stacked: one file must pass both (src/app.rs; not just README + src)
        assert_eq!(keep(&ix, &["src/", "!ui"]), [true, false, false, false]);
    }

    #[test]
    fn paths_are_stored_once() {
        let ix = index(&[(1, &["a", "b"]), (2, &["b", "c"]), (3, &["a"])]);
        assert_eq!(ix.paths, ["a", "b", "c"]);
        assert!(ix.contains(&id(2)) && !ix.contains(&id(4)));
    }

    /// Graph order (children first) as (parents by index): rewritten parents of the kept.
    fn rewrite(parents: &[&[usize]], keep: &[bool]) -> Vec<Vec<usize>> {
        let first: Vec<Option<usize>> = parents.iter().map(|ps| ps.first().copied()).collect();
        let nearest = nearest_kept(&first, keep);
        parents
            .iter()
            .enumerate()
            .map(|(i, ps)| {
                if !keep[i] {
                    return Vec::new();
                }
                let with_pos: Vec<(usize, usize)> =
                    ps.iter().enumerate().map(|(pos, &p)| (p, pos)).collect();
                rewritten_parents(&with_pos, &first, &nearest)
                    .into_iter()
                    .map(|(k, _)| k)
                    .collect()
            })
            .collect()
    }

    #[test]
    fn hidden_commits_are_skipped_along_first_parents() {
        // 0 -> 1 -> 2 -> 3, only 0 and 3 kept
        let r = rewrite(&[&[1], &[2], &[3], &[]], &[true, false, false, true]);
        assert_eq!(r, vec![vec![3], vec![], vec![], vec![]]);
        let first = [Some(1), Some(2), Some(3), None];
        assert_eq!(
            nearest_kept(&first, &[true, false, false, true]),
            [Some(0), Some(3), Some(3), Some(3)]
        );
    }

    #[test]
    fn a_hidden_merge_is_followed_through_its_first_parent() {
        // 0 (kept) -> merge 1 (hidden) of 2 (trunk) and 3 (side, kept); 2 -> 4 (kept)
        // The side branch's merge changed no matching file, so its commit 3 is left
        // without a child, like a branch that ends.
        let r = rewrite(
            &[&[1], &[2, 3], &[4], &[4], &[]],
            &[true, false, false, true, true],
        );
        assert_eq!(r[0], vec![4]);
        assert_eq!(r[3], vec![4]);
    }

    #[test]
    fn a_kept_merge_keeps_both_lines_but_not_a_redundant_one() {
        // Merge 0 of 1 (trunk) and 2 (side): 1 -> 3 -> 5, 2 -> 4 -> 5.
        // Side commit 2 kept: the merge keeps both parents.
        let parents: &[&[usize]] = &[&[1, 2], &[3], &[4], &[5], &[5], &[]];
        let r = rewrite(parents, &[true, true, true, false, false, true]);
        assert_eq!(r[0], vec![1, 2]);
        // Nothing on the side kept: its line ends at 5, which trunk commit 1 already
        // leads to, so the merge has one parent left.
        let r = rewrite(parents, &[true, true, false, false, false, true]);
        assert_eq!(r[0], vec![1]);
        // Both lines end at the same commit: kept once
        let r = rewrite(parents, &[true, false, false, false, false, true]);
        assert_eq!(r[0], vec![5]);
    }

    #[test]
    fn original_parents_stay_even_when_redundant() {
        // A merge whose second parent (2) is already an ancestor of its first (1), with
        // every commit kept: the history is drawn as it is.
        let r = rewrite(&[&[1, 2], &[2], &[]], &[true, true, true]);
        assert_eq!(r[0], vec![1, 2]);
    }
}
