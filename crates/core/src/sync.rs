//! The one sync button: what it should do for the current branch, the
//! combined fetch → pull → push run behind it, and the auto fetch that
//! keeps the ahead/behind counts honest after switching repo or branch.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use git2::{BranchType, Repository};

use crate::git_ops::{self, Progress, Result, Snapshot, err};
use crate::worker::Op;

/// What the main sync button does right now. Both UIs show the same label.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SyncAction {
    /// No remote configured: nothing to sync with.
    NoRemote,
    /// The branch has no upstream yet: push it and set the upstream.
    Publish,
    /// Remote has commits we don't: fetch, then pull.
    Pull { behind: usize },
    /// We have commits the remote doesn't: fetch, pull if the remote moved
    /// meanwhile, then push.
    Push { ahead: usize },
    /// Both sides moved: fetch, pull, then push, in one go.
    PullPush { behind: usize, ahead: usize },
    /// Nothing known to move: check the remote.
    Fetch,
}

impl SyncAction {
    pub fn for_snapshot(snap: &Snapshot) -> Self {
        if !snap.has_remote {
            return Self::NoRemote;
        }
        if snap.head_branch.is_none() {
            // Detached HEAD: nothing to pull into or push from.
            return Self::Fetch;
        }
        if snap.upstream.is_none() {
            return Self::Publish;
        }
        match (snap.behind, snap.ahead) {
            (0, 0) => Self::Fetch,
            (behind, 0) => Self::Pull { behind },
            (0, ahead) => Self::Push { ahead },
            (behind, ahead) => Self::PullPush { behind, ahead },
        }
    }

    /// Button text, e.g. "Push ↑2" or "Pull ↓3 · Push ↑2".
    pub fn label(self) -> String {
        match self {
            Self::NoRemote => "No remote".into(),
            Self::Publish => "Publish branch".into(),
            Self::Pull { behind } => format!("Pull ↓{behind}"),
            Self::Push { ahead } => format!("Push ↑{ahead}"),
            Self::PullPush { behind, ahead } => format!("Pull ↓{behind} · Push ↑{ahead}"),
            Self::Fetch => "Fetch".into(),
        }
    }

    /// One line for a tooltip / status bar.
    pub fn caption(self) -> &'static str {
        match self {
            Self::NoRemote => "No remote, local only",
            Self::Publish => "Not on the remote yet: push it and track it",
            Self::Pull { .. } => "Fetch, then pull the new commits",
            Self::Push { .. } => "Fetch, pull if the remote moved, then push",
            Self::PullPush { .. } => "Fetch, pull the new commits, then push yours",
            Self::Fetch => "Up to date as of the last fetch. Check the remote again",
        }
    }

    /// Whether the button shares local work (styled as the accent button).
    pub fn shares(self) -> bool {
        matches!(
            self,
            Self::Publish | Self::Push { .. } | Self::PullPush { .. }
        )
    }

    /// The op the button starts. Plain fetch stays a fetch: it never pulls
    /// on its own. Everything else is the combined sync.
    pub fn op(self) -> Option<Op> {
        match self {
            Self::NoRemote => None,
            Self::Fetch => Some(Op::Fetch),
            _ => Some(Op::Sync),
        }
    }
}

/// Commits ahead/behind the upstream, as the refs are now.
fn ahead_behind(repo: &Repository, branch: &str) -> Option<(usize, usize)> {
    let b = repo.find_branch(branch, BranchType::Local).ok()?;
    let local = b.get().target()?;
    let up = b.upstream().ok()?.get().target()?;
    repo.graph_ahead_behind(local, up).ok()
}

/// Fetch, then pull if the remote has new commits, then push if we have
/// commits it lacks. A branch with no upstream is published. Stops at the
/// first failure (merge conflicts, dirty files in the way, rejected push)
/// and says which steps already happened.
pub fn sync(repo_path: &Path, progress: Progress) -> Result<String> {
    let repo = Repository::open(repo_path).map_err(err)?;
    let head = repo.head().map_err(err)?;
    if !head.is_branch() {
        return git_ops::fetch(repo_path, progress);
    }
    let branch = head.shorthand().unwrap_or_default().to_string();
    drop(head);
    let has_upstream = repo
        .find_branch(&branch, BranchType::Local)
        .and_then(|b| b.upstream().map(|_| ()))
        .is_ok();
    if !has_upstream {
        return git_ops::push(repo_path, progress);
    }

    git_ops::fetch(repo_path, progress)?;
    let (_, behind) = ahead_behind(&repo, &branch).unwrap_or((0, 0));
    let mut done = Vec::new();
    if behind > 0 {
        progress(format!(
            "Pulling {} into {branch}…",
            crate::text::plural(behind, "commit")
        ));
        git_ops::merge_upstream(&repo, &branch, progress)
            .map_err(|e| format!("Fetched, but pull stopped: {e}"))?;
        done.push(format!("pulled {behind}"));
    }
    let (ahead, _) = ahead_behind(&repo, &branch).unwrap_or((0, 0));
    if ahead > 0 {
        git_ops::push(repo_path, progress).map_err(|e| {
            if done.is_empty() {
                e
            } else {
                format!("Pulled {behind}, but push failed: {e}")
            }
        })?;
        done.push(format!("pushed {ahead}"));
    }
    Ok(match done.as_slice() {
        [] => format!("{branch} is up to date"),
        steps => {
            let mut s = steps.join(", ");
            if let Some(c) = s.get_mut(..1) {
                c.make_ascii_uppercase();
            }
            format!("{s} on {branch}")
        }
    })
}

/// Minimum time between two automatic fetches of the same repository.
/// Switching back and forth between repos or branches inside this window
/// reuses the last fetch (it fetched every branch of the remote anyway).
pub const AUTO_FETCH_INTERVAL: Duration = Duration::from_secs(30);

/// When each repository was last fetched automatically, so the UIs can ask
/// "fetch now?" on every repo switch or checkout without hammering the
/// remote. Lives on the UI thread; the fetch itself runs on the worker.
#[derive(Default)]
pub struct AutoFetch {
    last: HashMap<PathBuf, Instant>,
    in_flight: Option<PathBuf>,
    /// Repo and branch of the last snapshot seen.
    seen: Option<(PathBuf, Option<String>)>,
}

impl AutoFetch {
    /// Call with every fresh snapshot. Returns `true` when the repository
    /// or the checked-out branch changed since the last one (opened another
    /// repo, checked out a branch, here or in another tool) and a fetch is
    /// due. The first snapshot after launch counts as a change.
    pub fn on_snapshot(&mut self, repo: &Path, snap: &Snapshot) -> bool {
        let key = (repo.to_path_buf(), snap.head_branch.clone());
        if self.seen.as_ref() == Some(&key) {
            return false;
        }
        self.seen = Some(key);
        self.start(repo, snap.has_remote)
    }

    /// Records and returns `true` if `repo` should be fetched now.
    /// `has_remote: false` never fetches.
    pub fn start(&mut self, repo: &Path, has_remote: bool) -> bool {
        self.start_at(repo, has_remote, Instant::now())
    }

    fn start_at(&mut self, repo: &Path, has_remote: bool, now: Instant) -> bool {
        if !has_remote || self.in_flight.as_deref() == Some(repo) {
            return false;
        }
        if let Some(t) = self.last.get(repo)
            && now.duration_since(*t) < AUTO_FETCH_INTERVAL
        {
            return false;
        }
        self.last.insert(repo.to_path_buf(), now);
        self.in_flight = Some(repo.to_path_buf());
        true
    }

    /// The fetch for `repo` came back.
    pub fn finished(&mut self, repo: &Path) {
        if self.in_flight.as_deref() == Some(repo) {
            self.in_flight = None;
        }
    }

    /// A manual fetch / pull / sync also counts as fresh.
    pub fn fetched_now(&mut self, repo: &Path) {
        self.last.insert(repo.to_path_buf(), Instant::now());
    }

    /// The repository being fetched in the background, if any.
    pub fn running(&self) -> Option<&Path> {
        self.in_flight.as_deref()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn snap(remote: bool, branch: bool, upstream: bool, behind: usize, ahead: usize) -> Snapshot {
        Snapshot {
            has_remote: remote,
            head_branch: branch.then(|| "main".to_string()),
            upstream: upstream.then(|| "origin/main".to_string()),
            behind,
            ahead,
            ..Default::default()
        }
    }

    #[test]
    fn action_picks_push_when_local_commits_exist() {
        use SyncAction::*;
        assert_eq!(
            SyncAction::for_snapshot(&snap(false, true, true, 1, 1)),
            NoRemote
        );
        assert_eq!(
            SyncAction::for_snapshot(&snap(true, true, false, 0, 0)),
            Publish
        );
        assert_eq!(
            SyncAction::for_snapshot(&snap(true, false, false, 0, 0)),
            Fetch
        );
        assert_eq!(
            SyncAction::for_snapshot(&snap(true, true, true, 0, 0)),
            Fetch
        );
        assert_eq!(
            SyncAction::for_snapshot(&snap(true, true, true, 3, 0)),
            Pull { behind: 3 }
        );
        assert_eq!(
            SyncAction::for_snapshot(&snap(true, true, true, 0, 2)),
            Push { ahead: 2 }
        );
        assert_eq!(
            SyncAction::for_snapshot(&snap(true, true, true, 3, 2)),
            PullPush {
                behind: 3,
                ahead: 2
            }
        );
        assert_eq!(
            PullPush {
                behind: 3,
                ahead: 2
            }
            .label(),
            "Pull ↓3 · Push ↑2"
        );
        assert_eq!(Fetch.op(), Some(Op::Fetch));
        assert_eq!(Push { ahead: 1 }.op(), Some(Op::Sync));
    }

    #[test]
    fn auto_fetch_is_throttled_per_repo() {
        let mut a = AutoFetch::default();
        let (r1, r2) = (Path::new("/r1"), Path::new("/r2"));
        let t0 = Instant::now();
        assert!(!a.start_at(r1, false, t0), "no remote, no fetch");
        assert!(a.start_at(r1, true, t0));
        assert!(!a.start_at(r1, true, t0), "already running");
        a.finished(r1);
        assert!(
            !a.start_at(r1, true, t0 + Duration::from_secs(5)),
            "too soon"
        );
        assert!(
            a.start_at(r2, true, t0 + Duration::from_secs(5)),
            "other repo"
        );
        a.finished(r2);
        assert!(a.start_at(r1, true, t0 + AUTO_FETCH_INTERVAL));
    }

    #[test]
    fn auto_fetch_follows_repo_and_branch_changes() {
        let mut a = AutoFetch::default();
        let mut s = snap(true, true, true, 0, 0);
        assert!(a.on_snapshot(Path::new("/r1"), &s), "first snapshot");
        a.finished(Path::new("/r1"));
        assert!(
            !a.on_snapshot(Path::new("/r1"), &s),
            "same branch: no fetch"
        );
        assert!(a.on_snapshot(Path::new("/r2"), &s), "switched repo");
        a.finished(Path::new("/r2"));
        s.head_branch = Some("feature".into());
        a.last.clear();
        assert!(a.on_snapshot(Path::new("/r2"), &s), "checked out a branch");
    }
}
