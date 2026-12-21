//! Background execution. The UI thread never touches git directly: it sends
//! a [`Job`], a worker thread runs it, and the result comes back as an
//! [`Event`] while the UI keeps painting.

use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use crossbeam_channel::{Receiver, Sender, unbounded};

use crate::accounts::{self, Account, AccountStatus, Provider, RemoteRepo, TokenSource};
use crate::branch_ops::{self, DeleteOutcome};
use crate::compare::{self, Comparison};
use crate::conflicts;
use crate::git_ops::{self, CommitInfo, FileChange, FileDiff, Snapshot};
use crate::logging::{self, Ms};
use crate::partial::PartialFile;
use crate::rebase::{self, RebasePlan};
use crate::sync;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Op {
    Commit,
    Discard,
    Checkout,
    CreateBranch,
    Fetch,
    Pull,
    Push,
    /// Fetch, pull if behind, push if ahead (the main sync button).
    Sync,
    AddRepo,
    Undo,
    Stash,
    StashPop,
    StashDrop,
    Clone,
    RewriteCommits,
    ContinueOp,
    AbortOp,
    MarkResolved,
    Merge,
    Rebase,
    RenameBranch,
    DeleteBranch,
}

impl Op {
    pub fn label(self) -> &'static str {
        match self {
            Op::Commit => "Committing",
            Op::Discard => "Discarding",
            Op::Checkout => "Switching branch",
            Op::CreateBranch => "Creating branch",
            Op::Fetch => "Fetching",
            Op::Pull => "Pulling",
            Op::Push => "Pushing",
            Op::Sync => "Syncing",
            Op::AddRepo => "Opening repository",
            Op::Undo => "Undoing commit",
            Op::Stash => "Stashing",
            Op::StashPop => "Restoring stash",
            Op::StashDrop => "Discarding stash",
            Op::Clone => "Cloning",
            Op::RewriteCommits => "Rewriting commits",
            Op::ContinueOp => "Continuing",
            Op::AbortOp => "Aborting",
            Op::MarkResolved => "Marking resolved",
            Op::Merge => "Merging",
            Op::Rebase => "Rebasing",
            Op::RenameBranch => "Renaming branch",
            Op::DeleteBranch => "Deleting branch",
        }
    }

    /// Ops that touch the network or the work tree and must not overlap.
    pub fn exclusive(self) -> bool {
        !matches!(self, Op::AddRepo)
    }
}

pub enum Job {
    Snapshot {
        generation: u64,
        repo: PathBuf,
    },
    Diff {
        generation: u64,
        repo: PathBuf,
        file: String,
    },
    History {
        generation: u64,
        repo: PathBuf,
        limit: usize,
    },
    CommitFiles {
        generation: u64,
        repo: PathBuf,
        id: String,
    },
    CommitDiff {
        generation: u64,
        repo: PathBuf,
        id: String,
        file: String,
    },
    Commit {
        repo: PathBuf,
        include: Vec<String>,
        /// Files with only some lines picked.
        partial: Vec<PartialFile>,
        message: String,
        amend: bool,
    },
    Discard {
        repo: PathBuf,
        paths: Vec<String>,
    },
    Checkout {
        repo: PathBuf,
        name: String,
        is_remote: bool,
    },
    CreateBranch {
        repo: PathBuf,
        name: String,
    },
    Fetch {
        repo: PathBuf,
    },
    Pull {
        repo: PathBuf,
    },
    Push {
        repo: PathBuf,
    },
    /// See [`sync::sync`].
    Sync {
        repo: PathBuf,
    },
    /// Background fetch after opening a repo or switching branch. Not an
    /// [`Op`]: it never blocks the UI, reports through
    /// [`Event::AutoFetched`] and waits for (or holds) the repo lock so it
    /// can't overlap a checkout, commit or other ref-writing job.
    AutoFetch {
        repo: PathBuf,
    },
    AddRepo {
        path: PathBuf,
        init: bool,
    },
    /// Branch comparison (merge base of `base`..`head`).
    Compare {
        generation: u64,
        repo: PathBuf,
        base: String,
        head: String,
    },
    CompareDiff {
        generation: u64,
        repo: PathBuf,
        base: String,
        head: String,
        path: String,
        old_path: Option<String>,
    },
    Undo {
        repo: PathBuf,
    },
    Stash {
        repo: PathBuf,
    },
    StashPop {
        repo: PathBuf,
        index: usize,
    },
    StashDrop {
        repo: PathBuf,
        index: usize,
    },
    Clone {
        url: String,
        dest: PathBuf,
    },
    /// Saved accounts and where each one's token comes from.
    Accounts,
    /// `token: None` adopts an existing login (env var, gh/glab, keychain).
    SignIn {
        provider: Provider,
        host: String,
        token: Option<String>,
    },
    SignOut {
        account: Account,
    },
    RemoteRepos {
        account: Account,
    },
    /// Unpushed commits for the squash / reorder / edit list.
    LoadRebasePlan {
        generation: u64,
        repo: PathBuf,
    },
    RewriteCommits {
        repo: PathBuf,
        plan: RebasePlan,
    },
    /// Continue / abort whatever merge, rebase, cherry-pick or revert
    /// stopped on conflicts.
    ContinueOp {
        repo: PathBuf,
    },
    AbortOp {
        repo: PathBuf,
    },
    /// Stage one conflicted file as resolved (modify/delete conflicts).
    MarkResolved {
        repo: PathBuf,
        path: String,
    },
    /// Merge `branch` (local or remote-tracking) into the current branch.
    Merge {
        repo: PathBuf,
        branch: String,
    },
    /// Rebase the current branch onto `onto`.
    Rebase {
        repo: PathBuf,
        onto: String,
    },
    RenameBranch {
        repo: PathBuf,
        old: String,
        new: String,
    },
    /// Without `force`, an unmerged branch comes back as
    /// [`DeleteOutcome::Unmerged`] so the UI can ask first.
    DeleteBranch {
        repo: PathBuf,
        name: String,
        force: bool,
    },
}

pub enum Event {
    Snapshot {
        generation: u64,
        result: git_ops::Result<Snapshot>,
    },
    Diff {
        generation: u64,
        result: git_ops::Result<FileDiff>,
    },
    History {
        generation: u64,
        result: git_ops::Result<Vec<CommitInfo>>,
    },
    CommitFiles {
        generation: u64,
        result: git_ops::Result<Vec<FileChange>>,
    },
    CommitDiff {
        generation: u64,
        result: git_ops::Result<FileDiff>,
    },
    Progress(String),
    OpDone {
        op: Op,
        result: git_ops::Result<String>,
    },
    /// Undo returns the undone commit's message to refill the commit box.
    Undone(git_ops::Result<String>),
    RepoAdded(git_ops::Result<PathBuf>),
    Compare {
        generation: u64,
        result: git_ops::Result<Comparison>,
    },
    CompareDiff {
        generation: u64,
        result: git_ops::Result<FileDiff>,
    },
    Cloned(git_ops::Result<PathBuf>),
    Accounts(Vec<AccountStatus>),
    SignedIn(accounts::Result<(Account, TokenSource)>),
    SignedOut(accounts::Result<Account>),
    RemoteRepos {
        account: Account,
        result: accounts::Result<Vec<RemoteRepo>>,
    },
    RebasePlan {
        generation: u64,
        result: git_ops::Result<RebasePlan>,
    },
    BranchDeleted(git_ops::Result<DeleteOutcome>),
    AutoFetched {
        repo: PathBuf,
        result: git_ops::Result<String>,
    },
}

/// Appends how long a heavier operation took to its success message, so
/// slowdowns are visible in the status bar.
fn timed(f: impl FnOnce() -> git_ops::Result<String>) -> git_ops::Result<String> {
    let start = Instant::now();
    f().map(|msg| format!("{msg} ({})", format_elapsed(start.elapsed().as_millis())))
}

pub fn format_elapsed(ms: u128) -> String {
    if ms < 1000 {
        format!("{ms} ms")
    } else {
        format!("{:.1} s", ms as f64 / 1000.0)
    }
}

impl Job {
    /// Short name for the performance log.
    pub fn name(&self) -> &'static str {
        match self {
            Job::Snapshot { .. } => "snapshot",
            Job::Diff { .. } => "diff",
            Job::History { .. } => "history",
            Job::CommitFiles { .. } => "commit_files",
            Job::CommitDiff { .. } => "commit_diff",
            Job::Commit { .. } => "commit",
            Job::Discard { .. } => "discard",
            Job::Checkout { .. } => "checkout",
            Job::CreateBranch { .. } => "create_branch",
            Job::Fetch { .. } => "fetch",
            Job::Pull { .. } => "pull",
            Job::Push { .. } => "push",
            Job::Sync { .. } => "sync",
            Job::AutoFetch { .. } => "auto_fetch",
            Job::AddRepo { .. } => "add_repo",
            Job::Compare { .. } => "compare",
            Job::CompareDiff { .. } => "compare_diff",
            Job::Undo { .. } => "undo",
            Job::Stash { .. } => "stash",
            Job::StashPop { .. } => "stash_pop",
            Job::StashDrop { .. } => "stash_drop",
            Job::Clone { .. } => "clone",
            Job::Accounts => "accounts",
            Job::SignIn { .. } => "sign_in",
            Job::SignOut { .. } => "sign_out",
            Job::RemoteRepos { .. } => "remote_repos",
            Job::LoadRebasePlan { .. } => "load_rebase_plan",
            Job::RewriteCommits { .. } => "rewrite_commits",
            Job::ContinueOp { .. } => "continue_op",
            Job::AbortOp { .. } => "abort_op",
            Job::MarkResolved { .. } => "mark_resolved",
            Job::Merge { .. } => "merge",
            Job::Rebase { .. } => "rebase",
            Job::RenameBranch { .. } => "rename_branch",
            Job::DeleteBranch { .. } => "delete_branch",
        }
    }

    /// The repository whose refs, index or work tree this job writes.
    /// Such jobs take that repo's lock, so a background auto fetch never
    /// runs at the same time as a checkout, commit or pull (libgit2's
    /// reftable backend has no ref locking of its own).
    fn writes_repo(&self) -> Option<&Path> {
        match self {
            Job::Commit { repo, .. }
            | Job::Discard { repo, .. }
            | Job::Checkout { repo, .. }
            | Job::CreateBranch { repo, .. }
            | Job::Fetch { repo }
            | Job::Pull { repo }
            | Job::Push { repo }
            | Job::Sync { repo }
            | Job::AutoFetch { repo }
            | Job::Undo { repo }
            | Job::Stash { repo }
            | Job::StashPop { repo, .. }
            | Job::StashDrop { repo, .. }
            | Job::RewriteCommits { repo, .. }
            | Job::ContinueOp { repo }
            | Job::AbortOp { repo }
            | Job::MarkResolved { repo, .. }
            | Job::Merge { repo, .. }
            | Job::Rebase { repo, .. }
            | Job::RenameBranch { repo, .. }
            | Job::DeleteBranch { repo, .. } => Some(repo),
            _ => None,
        }
    }

    /// Inputs worth logging (repo folder name, sizes). No tokens or messages.
    fn log_details(&self) -> String {
        fn repo_name(p: &Path) -> String {
            p.file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_else(|| p.display().to_string())
        }
        let mut d = String::new();
        let repo = match self {
            Job::Snapshot { repo, .. }
            | Job::Diff { repo, .. }
            | Job::History { repo, .. }
            | Job::CommitFiles { repo, .. }
            | Job::CommitDiff { repo, .. }
            | Job::Commit { repo, .. }
            | Job::Discard { repo, .. }
            | Job::Checkout { repo, .. }
            | Job::CreateBranch { repo, .. }
            | Job::Fetch { repo }
            | Job::Pull { repo }
            | Job::Push { repo }
            | Job::Sync { repo }
            | Job::AutoFetch { repo }
            | Job::Compare { repo, .. }
            | Job::CompareDiff { repo, .. }
            | Job::Undo { repo }
            | Job::Stash { repo }
            | Job::StashPop { repo, .. }
            | Job::StashDrop { repo, .. }
            | Job::LoadRebasePlan { repo, .. }
            | Job::RewriteCommits { repo, .. }
            | Job::ContinueOp { repo }
            | Job::AbortOp { repo }
            | Job::MarkResolved { repo, .. }
            | Job::Merge { repo, .. }
            | Job::Rebase { repo, .. }
            | Job::RenameBranch { repo, .. }
            | Job::DeleteBranch { repo, .. } => Some(repo.as_path()),
            Job::AddRepo { path, .. } => Some(path.as_path()),
            Job::Clone { dest, .. } => Some(dest.as_path()),
            Job::Accounts | Job::SignIn { .. } | Job::SignOut { .. } | Job::RemoteRepos { .. } => {
                None
            }
        };
        if let Some(r) = repo {
            let _ = write!(d, "repo={}", repo_name(r));
        }
        match self {
            Job::History { limit, .. } => {
                let _ = write!(d, " limit={limit}");
            }
            Job::Commit {
                include,
                partial,
                amend,
                ..
            } => {
                let _ = write!(
                    d,
                    " files={} partial={} amend={amend}",
                    include.len(),
                    partial.len()
                );
            }
            Job::Discard { paths, .. } => {
                let _ = write!(d, " files={}", paths.len());
            }
            Job::RewriteCommits { plan, .. } => {
                let _ = write!(d, " commits={}", plan.items.len());
            }
            Job::SignIn { host, .. } => {
                let _ = write!(d, "host={host}");
            }
            _ => {}
        }
        d
    }
}

impl Event {
    /// `ok`/`err` plus result sizes, for the performance log.
    fn log_outcome(&self) -> String {
        fn res<T>(r: &Result<T, String>, size: impl FnOnce(&T) -> String) -> String {
            match r {
                Ok(v) => {
                    let s = size(v);
                    if s.is_empty() {
                        "ok".into()
                    } else {
                        format!("ok {s}")
                    }
                }
                Err(_) => "err".into(),
            }
        }
        let none = |_: &_| String::new();
        match self {
            Event::Snapshot { result, .. } => res(result, |s: &Snapshot| {
                format!("files={} branches={}", s.changes.len(), s.branches.len())
            }),
            Event::Diff { result, .. }
            | Event::CommitDiff { result, .. }
            | Event::CompareDiff { result, .. } => res(result, |d: &FileDiff| {
                format!("lines={} truncated={}", d.lines.len(), d.truncated)
            }),
            Event::History { result, .. } => {
                res(result, |h: &Vec<_>| format!("commits={}", h.len()))
            }
            Event::CommitFiles { result, .. } => {
                res(result, |f: &Vec<_>| format!("files={}", f.len()))
            }
            Event::Compare { result, .. } => res(result, |c: &Comparison| {
                format!(
                    "ahead={} behind={} files={}",
                    c.ahead.len(),
                    c.behind.len(),
                    c.files.len()
                )
            }),
            Event::RebasePlan { result, .. } => res(result, |p: &RebasePlan| {
                format!("commits={}", p.items.len())
            }),
            Event::OpDone { result, .. } | Event::Undone(result) => res(result, none),
            Event::RepoAdded(r) | Event::Cloned(r) => res(r, |_| String::new()),
            Event::Accounts(a) => format!("ok accounts={}", a.len()),
            Event::SignedIn(r) => res(r, |_| String::new()),
            Event::SignedOut(r) => res(r, |_| String::new()),
            Event::RemoteRepos { result, .. } => {
                res(result, |r: &Vec<_>| format!("repos={}", r.len()))
            }
            Event::BranchDeleted(r) => res(r, |_| String::new()),
            Event::AutoFetched { result, .. } => res(result, none),
            Event::Progress(_) => String::new(),
        }
    }
}

/// One mutex per repository path, shared by every job thread.
fn repo_lock(repo: &Path) -> Arc<std::sync::Mutex<()>> {
    use std::collections::HashMap;
    use std::sync::{Mutex, OnceLock};
    static LOCKS: OnceLock<Mutex<HashMap<PathBuf, Arc<Mutex<()>>>>> = OnceLock::new();
    let mut map = LOCKS
        .get_or_init(Default::default)
        .lock()
        .unwrap_or_else(|p| p.into_inner());
    map.entry(repo.to_path_buf()).or_default().clone()
}

/// Timing carried alongside a finished job's event, logged when the UI is
/// done handling it (see [`Received`]).
struct JobTiming {
    name: &'static str,
    details: String,
    outcome: String,
    queued: Instant,
    started: Instant,
    finished: Instant,
}

/// Returned with each event by [`Worker::try_recv`]. When dropped, after
/// the UI has handled the event, it writes one `job` line to the log:
/// total time from `Worker::run` to handled, split into run (git work),
/// wait (event sitting in the channel until the UI picked it up) and
/// handle (UI processing).
pub struct Received {
    timing: Option<JobTiming>,
    picked: Instant,
}

impl Drop for Received {
    fn drop(&mut self) {
        let Some(t) = self.timing.take() else { return };
        let now = Instant::now();
        logging::record(
            "job",
            t.name,
            Some(now - t.queued),
            format_args!(
                "run={} spawn={} wait={} handle={} {} {}",
                Ms(t.finished - t.started),
                Ms(t.started - t.queued),
                Ms(self.picked - t.finished),
                Ms(now - self.picked),
                t.outcome,
                t.details
            ),
        );
    }
}

pub struct Worker {
    tx: Sender<(Event, Option<JobTiming>)>,
    rx: Receiver<(Event, Option<JobTiming>)>,
    wake: Arc<dyn Fn() + Send + Sync>,
    /// Jobs whose thread has not finished yet.
    running: Arc<AtomicUsize>,
}

/// Decrements the running count when a job thread ends, even by panic.
struct RunningGuard(Arc<AtomicUsize>);

impl Drop for RunningGuard {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

impl Worker {
    /// `wake` is called after every event is sent, so the UI can redraw
    /// (egui: `request_repaint`; a TUI can ignore it and poll).
    pub fn new(wake: impl Fn() + Send + Sync + 'static) -> Self {
        let (tx, rx) = unbounded();
        Self {
            tx,
            rx,
            wake: Arc::new(wake),
            running: Arc::new(AtomicUsize::new(0)),
        }
    }

    /// True while a job is running or a finished event has not been picked
    /// up yet. A UI loop that blocks waiting for input (the TUI) should
    /// only block briefly while this is true, or results sit unseen.
    pub fn is_active(&self) -> bool {
        self.running.load(Ordering::Acquire) > 0 || !self.rx.is_empty()
    }

    /// Next finished event, if any. Keep the [`Received`] alive until the
    /// event is handled so the log can include the UI's handling time:
    /// `while let Some((ev, _t)) = worker.try_recv() { … }`.
    pub fn try_recv(&self) -> Option<(Event, Received)> {
        let (ev, timing) = self.rx.try_recv().ok()?;
        Some((
            ev,
            Received {
                timing,
                picked: Instant::now(),
            },
        ))
    }

    /// Waits up to `timeout` for the next event (tests).
    pub fn recv_timeout(&self, timeout: Duration) -> Option<(Event, Received)> {
        let (ev, timing) = self.rx.recv_timeout(timeout).ok()?;
        Some((
            ev,
            Received {
                timing,
                picked: Instant::now(),
            },
        ))
    }

    /// Runs a job on its own thread. Read-only jobs carry a generation
    /// number so the UI can drop stale results.
    pub fn run(&self, job: Job) {
        let tx = self.tx.clone();
        let wake = self.wake.clone();
        let queued = Instant::now();
        let log = logging::enabled().then(|| (job.name(), job.log_details()));
        self.running.fetch_add(1, Ordering::AcqRel);
        let running = RunningGuard(self.running.clone());
        thread::Builder::new()
            .name("gitrust-job".into())
            .spawn(move || {
                let _running = running;
                let lock = job.writes_repo().map(repo_lock);
                let _guard = lock
                    .as_ref()
                    .map(|l| l.lock().unwrap_or_else(|p| p.into_inner()));
                let started = Instant::now();
                let send = |e: Event| {
                    let timing = match (&log, &e) {
                        (_, Event::Progress(_)) | (None, _) => None,
                        (Some((name, details)), _) => Some(JobTiming {
                            name,
                            details: details.clone(),
                            outcome: e.log_outcome(),
                            queued,
                            started,
                            finished: Instant::now(),
                        }),
                    };
                    let _ = tx.send((e, timing));
                    wake();
                };
                let progress = |msg: String| send(Event::Progress(msg));
                let done =
                    |op: Op, result: git_ops::Result<String>| send(Event::OpDone { op, result });
                match job {
                    Job::Snapshot { generation, repo } => send(Event::Snapshot {
                        generation,
                        result: git_ops::snapshot(&repo),
                    }),
                    Job::Diff {
                        generation,
                        repo,
                        file,
                    } => send(Event::Diff {
                        generation,
                        result: git_ops::file_diff(&repo, &file),
                    }),
                    Job::History {
                        generation,
                        repo,
                        limit,
                    } => send(Event::History {
                        generation,
                        result: git_ops::history(&repo, limit),
                    }),
                    Job::CommitFiles {
                        generation,
                        repo,
                        id,
                    } => send(Event::CommitFiles {
                        generation,
                        result: git_ops::commit_files(&repo, &id),
                    }),
                    Job::CommitDiff {
                        generation,
                        repo,
                        id,
                        file,
                    } => send(Event::CommitDiff {
                        generation,
                        result: git_ops::commit_file_diff(&repo, &id, &file),
                    }),
                    Job::Commit {
                        repo,
                        include,
                        partial,
                        message,
                        amend,
                    } => done(
                        Op::Commit,
                        git_ops::commit_partial(&repo, &include, &partial, &message, amend),
                    ),
                    Job::Discard { repo, paths } => {
                        done(Op::Discard, git_ops::discard(&repo, &paths))
                    }
                    Job::Checkout {
                        repo,
                        name,
                        is_remote,
                    } => done(
                        Op::Checkout,
                        git_ops::checkout_branch(&repo, &name, is_remote),
                    ),
                    Job::CreateBranch { repo, name } => {
                        done(Op::CreateBranch, git_ops::create_branch(&repo, &name, true))
                    }
                    Job::Fetch { repo } => done(Op::Fetch, git_ops::fetch(&repo, &progress)),
                    Job::Pull { repo } => done(Op::Pull, git_ops::pull(&repo, &progress)),
                    Job::Push { repo } => done(Op::Push, git_ops::push(&repo, &progress)),
                    Job::Sync { repo } => done(Op::Sync, timed(|| sync::sync(&repo, &progress))),
                    Job::AutoFetch { repo } => {
                        // Quiet: no progress lines over a user op's status.
                        let result = git_ops::fetch(&repo, &|_| {});
                        send(Event::AutoFetched { repo, result })
                    }
                    Job::AddRepo { path, init } => {
                        let r = if init {
                            git_ops::init(&path)
                        } else {
                            git_ops::discover(&path)
                        };
                        send(Event::RepoAdded(r));
                    }
                    Job::Compare {
                        generation,
                        repo,
                        base,
                        head,
                    } => send(Event::Compare {
                        generation,
                        result: compare::compare(&repo, &base, &head),
                    }),
                    Job::CompareDiff {
                        generation,
                        repo,
                        base,
                        head,
                        path,
                        old_path,
                    } => send(Event::CompareDiff {
                        generation,
                        result: compare::compare_file_diff(
                            &repo,
                            &base,
                            &head,
                            &path,
                            old_path.as_deref(),
                        ),
                    }),
                    Job::Undo { repo } => send(Event::Undone(git_ops::undo_last_commit(&repo))),
                    Job::Stash { repo } => done(Op::Stash, git_ops::stash_save(&repo)),
                    Job::StashPop { repo, index } => {
                        done(Op::StashPop, git_ops::stash_pop(&repo, index))
                    }
                    Job::StashDrop { repo, index } => {
                        done(Op::StashDrop, git_ops::stash_drop(&repo, index))
                    }
                    Job::Clone { url, dest } => {
                        send(Event::Cloned(git_ops::clone(&url, &dest, &progress)))
                    }
                    Job::Accounts => send(Event::Accounts(accounts::account_statuses())),
                    Job::SignIn {
                        provider,
                        host,
                        token,
                    } => send(Event::SignedIn(accounts::sign_in(
                        provider,
                        &host,
                        token.as_deref(),
                    ))),
                    Job::SignOut { account } => send(Event::SignedOut(
                        accounts::sign_out(&account).map(|()| account),
                    )),
                    Job::RemoteRepos { account } => {
                        let result = accounts::list_repos(&account);
                        send(Event::RemoteRepos { account, result })
                    }
                    Job::LoadRebasePlan { generation, repo } => send(Event::RebasePlan {
                        generation,
                        result: rebase::load_plan(&repo),
                    }),
                    Job::RewriteCommits { repo, plan } => {
                        progress(format!("Rewriting {} commit(s)…", plan.items.len()));
                        done(Op::RewriteCommits, rebase::run_plan(&repo, &plan))
                    }
                    Job::ContinueOp { repo } => done(Op::ContinueOp, conflicts::continue_op(&repo)),
                    Job::AbortOp { repo } => done(Op::AbortOp, conflicts::abort_op(&repo)),
                    Job::MarkResolved { repo, path } => {
                        done(Op::MarkResolved, conflicts::mark_resolved(&repo, &path))
                    }
                    Job::Merge { repo, branch } => done(
                        Op::Merge,
                        timed(|| branch_ops::merge_branch(&repo, &branch)),
                    ),
                    Job::Rebase { repo, onto } => {
                        done(Op::Rebase, timed(|| branch_ops::rebase_onto(&repo, &onto)))
                    }
                    Job::RenameBranch { repo, old, new } => done(
                        Op::RenameBranch,
                        branch_ops::rename_branch(&repo, &old, &new),
                    ),
                    Job::DeleteBranch { repo, name, force } => send(Event::BranchDeleted(
                        branch_ops::delete_branch(&repo, &name, force),
                    )),
                }
            })
            .expect("spawn worker thread");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn active_until_result_is_picked_up() {
        let dir = tempfile::tempdir().unwrap();
        let w = Worker::new(|| {});
        assert!(!w.is_active());
        w.run(Job::Snapshot {
            generation: 1,
            repo: dir.path().to_path_buf(), // not a repo: an error is fine
        });
        assert!(w.is_active());
        // Finished but not picked up: still active, so the UI keeps polling.
        let deadline = Instant::now() + Duration::from_secs(5);
        while w.running.load(Ordering::Acquire) > 0 && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(1));
        }
        assert!(w.is_active());
        let (ev, _t) = w.try_recv().expect("snapshot event");
        assert!(matches!(ev, Event::Snapshot { generation: 1, .. }));
        assert!(!w.is_active());
    }
}
