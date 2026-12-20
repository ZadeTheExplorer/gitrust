//! Background execution. The UI thread never touches git directly: it sends
//! a [`Job`], a worker thread runs it, and the result comes back as an
//! [`Event`] while the UI keeps painting.

use std::path::PathBuf;
use std::thread;

use crossbeam_channel::{Receiver, Sender, unbounded};

use crate::git_ops::{self, FileDiff, Snapshot};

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
    Commit {
        repo: PathBuf,
        include: Vec<String>,
        message: String,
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
    Progress(String),
    OpDone {
        op: Op,
        result: git_ops::Result<String>,
    },
    RepoAdded(git_ops::Result<PathBuf>),
}

pub struct Worker {
    tx: Sender<Event>,
    pub rx: Receiver<Event>,
    ctx: egui::Context,
}

impl Worker {
    pub fn new(ctx: egui::Context) -> Self {
        let (tx, rx) = unbounded();
        Self { tx, rx, ctx }
    }

    /// Runs a job on its own thread. Snapshot and diff jobs carry a
    /// generation number so the UI can drop stale results.
    pub fn run(&self, job: Job) {
        let tx = self.tx.clone();
        let ctx = self.ctx.clone();
        thread::Builder::new()
            .name("gitrust-job".into())
            .spawn(move || {
                let send = |e: Event| {
                    let _ = tx.send(e);
                    ctx.request_repaint();
                };
                let progress = |msg: String| send(Event::Progress(msg));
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
                    Job::Commit {
                        repo,
                        include,
                        message,
                    } => send(Event::OpDone {
                        op: Op::Commit,
                        result: git_ops::commit(&repo, &include, &message),
                    }),
                    Job::Discard { repo, paths } => send(Event::OpDone {
                        op: Op::Discard,
                        result: git_ops::discard(&repo, &paths),
                    }),
                    Job::Checkout {
                        repo,
                        name,
                        is_remote,
                    } => send(Event::OpDone {
                        op: Op::Checkout,
                        result: git_ops::checkout_branch(&repo, &name, is_remote),
                    }),
                    Job::CreateBranch { repo, name } => send(Event::OpDone {
                        op: Op::CreateBranch,
                        result: git_ops::create_branch(&repo, &name, true),
                    }),
                    Job::Fetch { repo } => send(Event::OpDone {
                        op: Op::Fetch,
                        result: git_ops::fetch(&repo, &progress),
                    }),
                    Job::Pull { repo } => send(Event::OpDone {
                        op: Op::Pull,
                        result: git_ops::pull(&repo, &progress),
                    }),
                    Job::Push { repo } => send(Event::OpDone {
                        op: Op::Push,
                        result: git_ops::push(&repo, &progress),
                    }),
                    Job::AddRepo { path, init } => {
                        let r = if init {
                            git_ops::init(&path)
                        } else {
                            git_ops::discover(&path)
                        };
                        send(Event::RepoAdded(r));
                    }
                }
            })
            .expect("spawn worker thread");
    }
}
