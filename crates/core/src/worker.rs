//! Background execution. The UI thread never touches git directly: it sends
//! a [`Job`], a worker thread runs it, and the result comes back as an
//! [`Event`] while the UI keeps painting.

use std::path::PathBuf;
use std::sync::Arc;
use std::thread;
use std::time::Instant;

use crossbeam_channel::{Receiver, Sender, unbounded};

use crate::accounts::{self, Account, AccountStatus, Provider, RemoteRepo, TokenSource};
use crate::branch_ops::{self, DeleteOutcome};
use crate::compare::{self, Comparison};
use crate::conflicts;
use crate::git_ops::{self, CommitInfo, FileChange, FileDiff, Snapshot};
use crate::partial::PartialFile;
use crate::rebase::{self, RebasePlan};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Op {
    Commit,
    Discard,
    Checkout,
    CreateBranch,
    Fetch,
    Pull,
    Push,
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

pub struct Worker {
    tx: Sender<Event>,
    pub rx: Receiver<Event>,
    wake: Arc<dyn Fn() + Send + Sync>,
}

impl Worker {
    /// `wake` is called after every event is sent, so the UI can redraw
    /// (egui: `request_repaint`; a TUI can ignore it and poll `rx`).
    pub fn new(wake: impl Fn() + Send + Sync + 'static) -> Self {
        let (tx, rx) = unbounded();
        Self {
            tx,
            rx,
            wake: Arc::new(wake),
        }
    }

    /// Runs a job on its own thread. Read-only jobs carry a generation
    /// number so the UI can drop stale results.
    pub fn run(&self, job: Job) {
        let tx = self.tx.clone();
        let wake = self.wake.clone();
        thread::Builder::new()
            .name("gitrust-job".into())
            .spawn(move || {
                let send = |e: Event| {
                    let _ = tx.send(e);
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
