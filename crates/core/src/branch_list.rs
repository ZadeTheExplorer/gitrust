//! How both UIs lay out the branch list: Recent, Other and Remote sections,
//! newest first, narrowed by a search box.
//!
//! The data comes from [`crate::git_ops::snapshot`] (commit time and the last
//! checkout time from the HEAD reflog); this module only orders and filters,
//! so it is cheap enough to run every frame.

use std::collections::HashMap;
use std::sync::{LazyLock, Mutex};

use git2::{Oid, Repository};

use crate::git_ops::BranchInfo;

/// Local branches shown under "Recent", counting the checked-out one.
pub const RECENT_MAX: usize = 5;

/// HEAD reflog entries read to find recent checkouts. A busy repo keeps
/// thousands; the recent ones are at the front, so the tail is never needed.
const REFLOG_SCAN: usize = 1_000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Section {
    Recent,
    Other,
    Remote,
}

impl Section {
    pub fn label(self) -> &'static str {
        match self {
            Section::Recent => "Recent",
            Section::Other => "Other branches",
            Section::Remote => "Remote branches",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BranchRow {
    /// Section title; `count` is the number of branches under it.
    Header { section: Section, count: usize },
    /// Index into the snapshot's `branches`.
    Branch(usize),
}

impl BranchRow {
    pub fn branch(self) -> Option<usize> {
        match self {
            BranchRow::Branch(i) => Some(i),
            BranchRow::Header { .. } => None,
        }
    }
}

/// Every whitespace-separated word of `query` appears in `name`, ignoring
/// case. An empty query matches everything.
pub fn matches(name: &str, query: &str) -> bool {
    let name = name.to_lowercase();
    query
        .split_whitespace()
        .all(|w| name.contains(&w.to_lowercase()))
}

/// Rows for the branch list: a header, then its branches, for each
/// non-empty section. Recent is ordered by last checkout (the current
/// branch first); Other and Remote by last commit, newest first, then name.
pub fn branch_rows(branches: &[BranchInfo], query: &str) -> Vec<BranchRow> {
    // Recent is picked before filtering, so typing never promotes a branch
    // into Recent that isn't one.
    let mut recent: Vec<usize> = branches
        .iter()
        .enumerate()
        .filter(|(_, b)| !b.is_remote && (b.is_head || b.checkout_rank.is_some()))
        .map(|(i, _)| i)
        .collect();
    recent.sort_by_key(|&i| {
        let b = &branches[i];
        (!b.is_head, b.checkout_rank.unwrap_or(usize::MAX))
    });
    recent.truncate(RECENT_MAX);

    let newest_first = |v: &mut Vec<usize>| {
        v.sort_by(|&a, &b| {
            let (a, b) = (&branches[a], &branches[b]);
            b.commit_time
                .cmp(&a.commit_time)
                .then_with(|| a.name.cmp(&b.name))
        })
    };
    let mut other: Vec<usize> = (0..branches.len())
        .filter(|i| !branches[*i].is_remote && !recent.contains(i))
        .collect();
    newest_first(&mut other);
    let mut remote: Vec<usize> = (0..branches.len())
        .filter(|i| branches[*i].is_remote)
        .collect();
    newest_first(&mut remote);

    let mut rows = Vec::with_capacity(branches.len() + 3);
    for (section, items) in [
        (Section::Recent, recent),
        (Section::Other, other),
        (Section::Remote, remote),
    ] {
        let hits: Vec<usize> = items
            .into_iter()
            .filter(|&i| matches(&branches[i].name, query))
            .collect();
        if hits.is_empty() {
            continue;
        }
        rows.push(BranchRow::Header {
            section,
            count: hits.len(),
        });
        rows.extend(hits.into_iter().map(BranchRow::Branch));
    }
    rows
}

/// The first branch row at or after `from` going in `dir` (+1 / -1),
/// skipping headers. Falls back to the other direction at either end.
pub fn nearest_branch_row(rows: &[BranchRow], from: usize, dir: isize) -> Option<usize> {
    if rows.is_empty() {
        return None;
    }
    let from = from.min(rows.len() - 1) as isize;
    let scan = |d: isize| {
        let mut i = from;
        while (0..rows.len() as isize).contains(&i) {
            if rows[i as usize].branch().is_some() {
                return Some(i as usize);
            }
            i += d;
        }
        None
    };
    let dir = if dir < 0 { -1 } else { 1 };
    scan(dir).or_else(|| scan(-dir))
}

/// Commit times already read, by commit id. A commit's time never changes,
/// and reading thousands of tips from the pack on every refresh costs
/// ~25 ms on a 5,000-branch repo, so the snapshot keeps them here.
static COMMIT_TIMES: LazyLock<Mutex<HashMap<Oid, i64>>> = LazyLock::new(Default::default);
const COMMIT_TIMES_MAX: usize = 200_000;

/// Time of commit `oid` (peeling a tag), seconds since the Unix epoch.
pub(crate) fn commit_time(repo: &Repository, oid: Oid) -> Option<i64> {
    if let Some(&t) = COMMIT_TIMES.lock().ok()?.get(&oid) {
        return Some(t);
    }
    let t = repo
        .find_object(oid, None)
        .and_then(|o| o.peel_to_commit())
        .ok()?
        .time()
        .seconds();
    let mut cache = COMMIT_TIMES.lock().ok()?;
    if cache.len() >= COMMIT_TIMES_MAX {
        cache.clear();
    }
    cache.insert(oid, t);
    Some(t)
}

/// When each local branch was last checked out, from the HEAD reflog
/// ("checkout: moving from A to B"): seconds since the Unix epoch, and its
/// rank (0 = most recent).
pub fn last_checkouts(repo: &Repository) -> HashMap<String, (i64, usize)> {
    let mut out = HashMap::new();
    let Ok(log) = repo.reflog("HEAD") else {
        return out;
    };
    // Entry 0 is the newest.
    for entry in log.iter().take(REFLOG_SCAN) {
        let Ok(Some(msg)) = entry.message() else {
            continue;
        };
        let Some(rest) = msg.strip_prefix("checkout: moving from ") else {
            continue;
        };
        let Some((_, to)) = rest.rsplit_once(" to ") else {
            continue;
        };
        let rank = out.len();
        out.entry(to.to_string())
            .or_insert_with(|| (entry.committer().when().seconds(), rank));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn b(name: &str, remote: bool, head: bool, time: i64, checkout: Option<i64>) -> BranchInfo {
        BranchInfo {
            name: name.into(),
            is_head: head,
            is_remote: remote,
            upstream: None,
            commit_time: Some(time),
            last_checkout: checkout,
            // Tests pass checkout times; newer time = lower rank.
            checkout_rank: checkout.map(|t| (1_000 - t) as usize),
        }
    }

    fn names(branches: &[BranchInfo], rows: &[BranchRow]) -> Vec<String> {
        rows.iter()
            .map(|r| match r {
                BranchRow::Header { section, count } => format!("# {} {count}", section.label()),
                BranchRow::Branch(i) => branches[*i].name.clone(),
            })
            .collect()
    }

    #[test]
    fn sections_and_order() {
        let mut list = vec![
            b("main", false, true, 100, Some(10)),
            b("old", false, false, 50, None),
            b("new", false, false, 300, None),
            b("visited", false, false, 10, Some(90)),
            b("origin/main", true, false, 100, None),
            b("origin/fresh", true, false, 500, None),
        ];
        // Six recently visited branches: only RECENT_MAX make Recent.
        for i in 0..6 {
            list.push(b(&format!("r{i}"), false, false, 1, Some(20 + i)));
        }
        let rows = branch_rows(&list, "");
        assert_eq!(
            names(&list, &rows),
            [
                "# Recent 5",
                "main",
                "visited",
                "r5",
                "r4",
                "r3",
                "# Other branches 5",
                "new",
                "old",
                "r0",
                "r1",
                "r2",
                "# Remote branches 2",
                "origin/fresh",
                "origin/main",
            ]
        );
    }

    #[test]
    fn search_filters_every_section() {
        let list = vec![
            b("main", false, true, 100, None),
            b("feature/login", false, false, 50, Some(5)),
            b("feature/logout", false, false, 60, None),
            b("origin/feature/login", true, false, 50, None),
        ];
        let rows = branch_rows(&list, "LOG in");
        assert_eq!(
            names(&list, &rows),
            [
                "# Recent 1",
                "feature/login",
                "# Remote branches 1",
                "origin/feature/login",
            ]
        );
        assert!(branch_rows(&list, "nope").is_empty());
    }

    #[test]
    fn nearest_skips_headers() {
        let list = vec![b("a", false, true, 1, None), b("o/a", true, false, 1, None)];
        let rows = branch_rows(&list, "");
        // [H, a, H, o/a]
        assert_eq!(nearest_branch_row(&rows, 0, 1), Some(1));
        assert_eq!(nearest_branch_row(&rows, 2, 1), Some(3));
        assert_eq!(nearest_branch_row(&rows, 2, -1), Some(1));
        assert_eq!(nearest_branch_row(&rows, 9, 1), Some(3));
        assert_eq!(nearest_branch_row(&[], 0, 1), None);
    }
}
