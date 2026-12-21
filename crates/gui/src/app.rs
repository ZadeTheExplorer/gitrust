use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use egui::{
    Align, Align2, Color32, FontId, Key, Layout, Panel, RichText, ScrollArea, Sense, Stroke, Ui,
    vec2,
};
use serde::{Deserialize, Serialize};

use crate::theme;
use gitrust_core::accounts::{Account, AccountStatus, Provider, RemoteRepo};
use gitrust_core::branch_list::{self, BranchRow};
use gitrust_core::branch_ops::DeleteOutcome;
use gitrust_core::conflicts::{ConflictKind, ConflictState};
use gitrust_core::filter::{ChangeFilter, FilteredChanges, KindFilter, PickFilter};
use gitrust_core::git_ops::{
    self, ChangeKind, CommitInfo, FileChange, FileDiff, LineKind, Snapshot,
};
use gitrust_core::ide;
use gitrust_core::logging::FrameStats;
use gitrust_core::partial::{Check, Reload, Selection};
use gitrust_core::rebase::{Action as PlanAction, RebasePlan};
use gitrust_core::sync::{AutoFetch, SyncAction};
use gitrust_core::text::{ago, plural, split_path};
use gitrust_core::worker::{Event, Job, Op, Worker};

const STORAGE_KEY: &str = "gitrust-state";
const AUTO_REFRESH: Duration = Duration::from_secs(10);
/// Loading indicators wait this long before they show. Most loads finish
/// sooner, and a spinner or "Loading…" that shows for one or two frames
/// reads as the window flashing (worst at launch and on every auto refresh).
const LOADING_DELAY: Duration = Duration::from_millis(300);

/// Whether a load that began at `started` has run long enough to show an
/// indicator. If not, asks for a repaint for when it will have.
fn loading_shown(ctx: &egui::Context, started: Instant) -> bool {
    let elapsed = started.elapsed();
    if elapsed >= LOADING_DELAY {
        true
    } else {
        ctx.request_repaint_after(LOADING_DELAY - elapsed);
        false
    }
}

#[derive(Serialize, Deserialize, Default)]
struct Persisted {
    repos: Vec<PathBuf>,
    current: Option<usize>,
}

#[derive(PartialEq, Eq, Clone, Copy)]
enum Popup {
    None,
    Repos,
    Branches,
}

#[derive(PartialEq, Eq, Clone, Copy, Default)]
enum Tab {
    #[default]
    Changes,
    History,
    Compare,
}

const HISTORY_PAGE: usize = 500;

#[derive(Default)]
struct HistoryState {
    commits: Vec<CommitInfo>,
    generation: u64,
    limit: usize,
    loading: bool,
    /// HEAD the list was loaded for; reload when it moves.
    loaded_head: Option<String>,
    selected: Option<String>,
    files: Vec<FileChange>,
    files_gen: u64,
    selected_file: Option<String>,
    diff: Option<FileDiff>,
    diff_gen: u64,
    /// When the diff in flight was requested.
    diff_loading: Option<Instant>,
}

mod accounts;
mod compare;
/// The "Edit unpushed commits" window: reorder, squash, reword, drop.
#[derive(Default)]
struct RewriteState {
    open: bool,
    loading: bool,
    generation: u64,
    /// Plan as loaded, for Reset and to tell whether anything changed.
    original: Option<RebasePlan>,
    plan: Option<RebasePlan>,
    /// Row whose message is being edited.
    editing: Option<usize>,
    error: Option<String>,
}

#[derive(Default)]
struct CloneDialog {
    open: bool,
    url: String,
    parent: String,
    /// "From account" tab instead of "URL".
    from_account: bool,
}

/// Sign-in window and the clone dialog's "From account" tab.
#[derive(Default)]
struct AccountsUi {
    window_open: bool,
    /// `None` until loaded.
    list: Option<Vec<AccountStatus>>,
    loading: bool,
    gitlab: bool,
    host: String,
    token: String,
    signing_in: bool,
    error: Option<String>,
    // Clone from account
    current: usize,
    repos_for: Option<Account>,
    repos: Option<Result<Vec<RemoteRepo>, String>>,
    filter: String,
    ssh: bool,
    selected: Option<String>,
}

enum Confirm {
    DiscardFiles(Vec<String>),
    DropStash(usize, String),
    AbortOp(String),
    /// Rebase the current branch onto this one.
    Rebase {
        onto: String,
        current: String,
        pushed: bool,
    },
    DeleteBranch(String),
    /// Second ask: the branch has commits found nowhere else.
    ForceDeleteBranch(String, usize),
}

/// A branch action picked from the branch list's context menu.
enum BranchAction {
    Checkout(String, bool),
    Merge(String),
    Rebase(String),
    Rename(String),
    Delete(String),
    Compare(String),
}

#[derive(Default)]
struct RenameDialog {
    old: Option<String>,
    new: String,
}

struct Toast {
    text: String,
    error: bool,
    at: Instant,
}

/// Command-line inputs for [`GitrustApp::new`].
pub struct Launch {
    /// `gitrust <path>` opens/adds this repository.
    pub repo: Option<String>,
    /// Performance log folder (`None` = logging off).
    pub log_dir: Option<PathBuf>,
    pub log_error: Option<String>,
}

pub struct GitrustApp {
    persisted: Persisted,
    worker: Worker,
    log_dir: Option<PathBuf>,
    frames: FrameStats,

    snapshot: Option<Snapshot>,
    snap_gen: u64,
    snap_inflight: bool,
    snap_error: Option<String>,
    last_refresh: Instant,
    was_focused: bool,
    /// A repository passed on the command line is still being opened, so
    /// show the loading shell rather than flashing the welcome screen.
    opening_arg: bool,
    /// The repository view is about to be laid out for the first time.
    /// Its bottom-pinned commit box has no size yet, so that pass is
    /// redone before painting instead of showing a half-placed frame.
    first_layout: bool,

    /// Files and lines picked for the next commit.
    sel: Selection,
    selected_file: Option<String>,
    change_filter: ChangeFilter,
    files_view: FilteredChanges,
    diff: Option<FileDiff>,
    diff_gen: u64,
    /// When the diff in flight was requested.
    diff_loading: Option<Instant>,

    summary: String,
    description: String,

    busy: Option<Op>,
    auto_fetch: AutoFetch,
    progress: Option<String>,
    toast: Option<Toast>,

    popup: Popup,
    /// Left edge of the repository and branch crumbs in the header, so
    /// their lists open right under them.
    crumb_x: [f32; 2],
    branch_filter: String,
    new_branch: String,
    add_path: String,
    confirm: Option<Confirm>,

    tab: Tab,
    hist: HistoryState,
    amend: bool,
    clone: CloneDialog,
    acct: AccountsUi,
    rewrite: RewriteState,
    rename: RenameDialog,
    cmp: compare::CompareState,
}

impl GitrustApp {
    pub fn new(cc: &eframe::CreationContext<'_>, launch: Launch) -> Self {
        theme::apply(&cc.egui_ctx);
        let persisted: Persisted = cc
            .storage
            .and_then(|s| eframe::get_value(s, STORAGE_KEY))
            .unwrap_or_default();
        let mut app = Self {
            persisted,
            worker: {
                let ctx = cc.egui_ctx.clone();
                Worker::new(move || ctx.request_repaint())
            },
            log_dir: launch.log_dir,
            // Slow = over one 60 Hz frame; summary once a minute.
            frames: FrameStats::new(Duration::from_millis(16), Duration::from_secs(60)),
            snapshot: None,
            snap_gen: 0,
            snap_inflight: false,
            snap_error: None,
            last_refresh: Instant::now(),
            was_focused: true,
            opening_arg: false,
            first_layout: false,
            sel: Selection::default(),
            change_filter: ChangeFilter::default(),
            files_view: FilteredChanges::default(),
            selected_file: None,
            diff: None,
            diff_gen: 0,
            diff_loading: None,
            summary: String::new(),
            description: String::new(),
            busy: None,
            auto_fetch: AutoFetch::default(),
            progress: None,
            toast: None,
            popup: Popup::None,
            crumb_x: [8.0, 200.0],
            branch_filter: String::new(),
            new_branch: String::new(),
            add_path: String::new(),
            confirm: None,
            tab: Tab::Changes,
            hist: HistoryState::default(),
            amend: false,
            rewrite: RewriteState::default(),
            clone: CloneDialog {
                parent: std::env::var("HOME")
                    .or_else(|_| std::env::var("USERPROFILE"))
                    .unwrap_or_default(),
                ..Default::default()
            },
            acct: AccountsUi::default(),
            rename: RenameDialog::default(),
            cmp: compare::CompareState::default(),
        };
        // Allow `gitrust <path>` to open/add a repository directly.
        // Skip loading the last repository then: it would show for a moment
        // before the requested one replaces it.
        if let Some(arg) = launch.repo {
            app.opening_arg = true;
            app.worker.run(Job::AddRepo {
                path: PathBuf::from(arg),
                init: false,
            });
        } else {
            app.refresh();
        }
        if let Some(e) = launch.log_error {
            app.notify(format!("Logging off: {e}"), true);
        }
        app
    }

    fn current_repo(&self) -> Option<&Path> {
        self.persisted
            .current
            .and_then(|i| self.persisted.repos.get(i))
            .map(PathBuf::as_path)
    }

    fn repo_name(p: &Path) -> String {
        p.file_name()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_else(|| p.display().to_string())
    }

    // ---------------------------------------------------------------- jobs

    fn refresh(&mut self) {
        let Some(repo) = self.current_repo().map(Path::to_path_buf) else {
            return;
        };
        self.snap_gen += 1;
        self.snap_inflight = true;
        self.last_refresh = Instant::now();
        self.worker.run(Job::Snapshot {
            generation: self.snap_gen,
            repo,
        });
    }

    fn request_diff(&mut self) {
        let (Some(repo), Some(file)) = (
            self.current_repo().map(Path::to_path_buf),
            self.selected_file.clone(),
        ) else {
            return;
        };
        self.diff_gen += 1;
        self.diff_loading = Some(Instant::now());
        self.worker.run(Job::Diff {
            generation: self.diff_gen,
            repo,
            file,
        });
    }

    fn start_op(&mut self, op: Op, job: Job) {
        if op.exclusive() && self.busy.is_some() {
            return;
        }
        if op.exclusive() {
            self.busy = Some(op);
            self.progress = Some(format!("{}…", op.label()));
        }
        self.worker.run(job);
    }

    fn load_history(&mut self) {
        let Some(repo) = self.current_repo().map(Path::to_path_buf) else {
            return;
        };
        if self.hist.limit == 0 {
            self.hist.limit = HISTORY_PAGE;
        }
        self.hist.generation += 1;
        self.hist.loading = true;
        self.worker.run(Job::History {
            generation: self.hist.generation,
            repo,
            limit: self.hist.limit,
        });
    }

    fn history_stale(&self) -> bool {
        let head = self.snapshot.as_ref().and_then(|s| s.head_oid.clone());
        !self.hist.loading && (self.hist.loaded_head != head || self.hist.limit == 0)
    }

    fn select_commit(&mut self, id: String) {
        let Some(repo) = self.current_repo().map(Path::to_path_buf) else {
            return;
        };
        self.hist.selected = Some(id.clone());
        self.hist.files.clear();
        self.hist.selected_file = None;
        self.hist.diff = None;
        self.hist.files_gen += 1;
        self.worker.run(Job::CommitFiles {
            generation: self.hist.files_gen,
            repo,
            id,
        });
    }

    fn select_commit_file(&mut self, file: String) {
        let (Some(repo), Some(id)) = (
            self.current_repo().map(Path::to_path_buf),
            self.hist.selected.clone(),
        ) else {
            return;
        };
        self.hist.selected_file = Some(file.clone());
        self.hist.diff_gen += 1;
        self.hist.diff_loading = Some(Instant::now());
        self.worker.run(Job::CommitDiff {
            generation: self.hist.diff_gen,
            repo,
            id,
            file,
        });
    }

    fn switch_repo(&mut self, idx: usize) {
        self.persisted.current = Some(idx);
        self.snapshot = None;
        self.snap_error = None;
        self.selected_file = None;
        self.diff = None;
        self.sel.clear();
        self.change_filter.clear();
        self.files_view.invalidate();
        self.summary.clear();
        self.description.clear();
        self.popup = Popup::None;
        self.hist = HistoryState::default();
        self.rewrite = RewriteState::default();
        self.cmp = compare::CompareState::default();
        self.amend = false;
        self.refresh();
    }

    fn add_repo(&mut self, path: PathBuf) {
        if let Some(i) = self.persisted.repos.iter().position(|p| *p == path) {
            self.switch_repo(i);
        } else {
            self.persisted.repos.push(path);
            self.switch_repo(self.persisted.repos.len() - 1);
        }
    }

    /// Opens the repository's page on GitHub / GitLab in the browser.
    fn open_web(&mut self) {
        let Some(snap) = &self.snapshot else { return };
        let result = match &snap.web_url {
            Some(url) => gitrust_core::web::open_in_browser(url),
            None if !snap.has_remote => Err("This repository has no remote".into()),
            None => Err("The remote is not on a web host (local path or unknown URL)".into()),
        };
        match result {
            Ok(m) => self.notify(m, false),
            Err(e) => self.notify(e, true),
        }
    }

    fn notify(&mut self, text: impl Into<String>, error: bool) {
        self.toast = Some(Toast {
            text: text.into(),
            error,
            at: Instant::now(),
        });
    }

    fn handle_events(&mut self) {
        while let Some((ev, _timing)) = self.worker.try_recv() {
            match ev {
                Event::Snapshot { generation, result } => {
                    if generation != self.snap_gen {
                        continue; // stale
                    }
                    self.snap_inflight = false;
                    match result {
                        Ok(snap) => {
                            let paths: HashSet<&str> =
                                snap.changes.iter().map(|c| c.path.as_str()).collect();
                            self.sel.retain(&snap.changes);
                            match &self.selected_file {
                                Some(sel) if !paths.contains(sel.as_str()) => {
                                    self.selected_file = None;
                                    self.diff = None;
                                }
                                _ => {}
                            }
                            if self.selected_file.is_none() {
                                self.selected_file = snap.changes.first().map(|c| c.path.clone());
                            }
                            self.first_layout |= self.snapshot.is_none();
                            if let Some(repo) = self.current_repo().map(Path::to_path_buf)
                                && self.auto_fetch.on_snapshot(&repo, &snap)
                            {
                                self.worker.run(Job::AutoFetch { repo });
                            }
                            self.snapshot = Some(snap);
                            self.snap_error = None;
                            self.files_view.invalidate();
                            self.request_diff();
                            if self.tab == Tab::History && self.history_stale() {
                                self.load_history();
                            }
                        }
                        Err(e) => self.snap_error = Some(e),
                    }
                }
                Event::Diff { generation, result } => {
                    if generation != self.diff_gen {
                        continue;
                    }
                    self.diff_loading = None;
                    match result {
                        Ok(d) => {
                            if self.sel.diff_loaded(&d) == Reload::Reset {
                                self.notify(
                                    format!("{} changed on disk, so its line picks were cleared and it was unchecked", d.path),
                                    true,
                                );
                            }
                            self.diff = Some(d);
                        }
                        Err(e) => {
                            self.diff = None;
                            self.notify(format!("Diff failed: {e}"), true);
                        }
                    }
                }
                Event::Progress(p) => self.progress = Some(p),
                Event::AutoFetched { repo, result } => {
                    self.auto_fetch.finished(&repo);
                    if self.current_repo() == Some(repo.as_path()) {
                        match result {
                            // New remote commits show up as ↓N on the button.
                            Ok(_) => self.refresh(),
                            Err(e) => self.notify(format!("Auto fetch failed: {e}"), false),
                        }
                    }
                }
                Event::OpDone { op, result } => {
                    if op.exclusive() {
                        self.busy = None;
                        self.progress = None;
                    }
                    if matches!(op, Op::Fetch | Op::Pull | Op::Sync)
                        && result.is_ok()
                        && let Some(repo) = self.current_repo().map(Path::to_path_buf)
                    {
                        self.auto_fetch.fetched_now(&repo);
                    }
                    match result {
                        Ok(msg) => {
                            if op == Op::Commit {
                                self.sel.clear_partials();
                                self.summary.clear();
                                self.description.clear();
                                self.amend = false;
                            }
                            if op == Op::RewriteCommits {
                                self.rewrite = RewriteState::default();
                            }
                            self.notify(msg, false);
                        }
                        Err(e) => self.notify(e, true),
                    }
                    self.compare_invalidate();
                    self.refresh();
                }
                Event::History { generation, result } => {
                    if generation != self.hist.generation {
                        continue;
                    }
                    self.hist.loading = false;
                    match result {
                        Ok(commits) => {
                            self.hist.commits = commits;
                            self.hist.loaded_head =
                                self.snapshot.as_ref().and_then(|s| s.head_oid.clone());
                            let still_there =
                                self.hist.selected.as_ref().is_some_and(|id| {
                                    self.hist.commits.iter().any(|c| &c.id == id)
                                });
                            if !still_there {
                                match self.hist.commits.first().map(|c| c.id.clone()) {
                                    Some(id) => self.select_commit(id),
                                    None => {
                                        self.hist.selected = None;
                                        self.hist.files.clear();
                                        self.hist.diff = None;
                                    }
                                }
                            }
                        }
                        Err(e) => self.notify(format!("History failed: {e}"), true),
                    }
                }
                Event::CommitFiles { generation, result } => {
                    if generation != self.hist.files_gen {
                        continue;
                    }
                    match result {
                        Ok(files) => {
                            let first = files.first().map(|f| f.path.clone());
                            self.hist.files = files;
                            if let Some(f) = first {
                                self.select_commit_file(f);
                            }
                        }
                        Err(e) => self.notify(format!("Could not read commit: {e}"), true),
                    }
                }
                Event::CommitDiff { generation, result } => {
                    if generation != self.hist.diff_gen {
                        continue;
                    }
                    self.hist.diff_loading = None;
                    match result {
                        Ok(d) => self.hist.diff = Some(d),
                        Err(e) => {
                            self.hist.diff = None;
                            self.notify(format!("Diff failed: {e}"), true);
                        }
                    }
                }
                Event::Undone(result) => {
                    self.busy = None;
                    self.progress = None;
                    match result {
                        Ok(message) => {
                            let (summary, desc) =
                                message.split_once('\n').unwrap_or((&message, ""));
                            self.summary = summary.trim().to_string();
                            self.description = desc.trim().to_string();
                            self.tab = Tab::Changes;
                            self.notify(
                                "Undid last commit. Its changes are back in your working tree.",
                                false,
                            );
                        }
                        Err(e) => self.notify(e, true),
                    }
                    self.refresh();
                }
                Event::Cloned(result) => {
                    self.busy = None;
                    self.progress = None;
                    match result {
                        Ok(path) => {
                            self.clone.open = false;
                            self.acct.selected = None;
                            self.clone.url.clear();
                            self.notify("Cloned repository", false);
                            self.add_repo(path);
                        }
                        Err(e) => self.notify(format!("Clone failed: {e}"), true),
                    }
                }
                Event::RebasePlan { generation, result } => {
                    if generation != self.rewrite.generation {
                        continue;
                    }
                    self.rewrite.loading = false;
                    match result {
                        Ok(plan) => {
                            self.rewrite.original = Some(plan.clone());
                            self.rewrite.plan = Some(plan);
                            self.rewrite.error = None;
                        }
                        Err(e) => self.rewrite.error = Some(e),
                    }
                }
                Event::BranchDeleted(result) => {
                    self.busy = None;
                    self.progress = None;
                    match result {
                        Ok(DeleteOutcome::Deleted(msg)) => self.notify(msg, false),
                        Ok(DeleteOutcome::Unmerged { name, commits }) => {
                            self.confirm = Some(Confirm::ForceDeleteBranch(name, commits));
                        }
                        Err(e) => self.notify(e, true),
                    }
                    self.refresh();
                }
                Event::RepoAdded(result) => {
                    if std::mem::take(&mut self.opening_arg) && result.is_err() {
                        // Fall back to the last repository after all.
                        self.refresh();
                    }
                    match result {
                        Ok(path) => self.add_repo(path),
                        Err(e) => self.notify(format!("Not a git repository: {e}"), true),
                    }
                }
                Event::Accounts(list) => self.on_accounts(list),
                Event::SignedIn(result) => self.on_signed_in(result),
                Event::SignedOut(result) => self.on_signed_out(result),
                Event::RemoteRepos { account, result }
                    if self.acct.repos_for.as_ref() == Some(&account) =>
                {
                    self.acct.repos = Some(result);
                }
                Event::Compare { generation, result } => self.on_compare(generation, result),
                Event::CompareDiff { generation, result } => {
                    self.on_compare_diff(generation, result)
                }
                _ => {}
            }
        }
    }

    // ------------------------------------------------------------------ UI

    /// Header strip: `repository / branch` as a breadcrumb on the left,
    /// sync actions on the right. The main sync button is filled violet
    /// only when it sends local work out (Push, Publish).
    fn toolbar(&mut self, ui: &mut Ui) {
        ui.horizontal_centered(|ui| {
            ui.spacing_mut().item_spacing.x = 2.0;
            let repo_label = self
                .current_repo()
                .map(Self::repo_name)
                .unwrap_or_else(|| "Choose a repository".into());
            let r = crumb(ui, None, &repo_label, self.popup == Popup::Repos)
                .on_hover_text("Switch repository");
            self.crumb_x[0] = r.rect.left();
            if r.clicked() {
                self.popup = if self.popup == Popup::Repos {
                    Popup::None
                } else {
                    Popup::Repos
                };
            }

            let Some(snap) = &self.snapshot else { return };
            ui.label(RichText::new("/").size(20.0).color(theme::SURFACE_HI));
            let branch_label = snap.head_desc.clone();
            let r = crumb(
                ui,
                Some("branch"),
                &branch_label,
                self.popup == Popup::Branches,
            )
            .on_hover_text("Switch, create, merge or rebase branches");
            self.crumb_x[1] = r.rect.left();
            if r.clicked() {
                self.popup = if self.popup == Popup::Branches {
                    Popup::None
                } else {
                    Popup::Branches
                };
                self.branch_filter.clear();
            }

            let mut open_web = false;
            if let Some(url) = &snap.web_url {
                let btn = egui::Button::new(RichText::new("View on web").color(theme::TEXT_DIM))
                    .frame(false)
                    .min_size(vec2(0.0, 30.0));
                open_web = ui
                    .add(btn)
                    .on_hover_text(format!("{url}  (Ctrl+Shift+G)"))
                    .clicked();
            }

            let action = SyncAction::for_snapshot(snap);
            let busy_net = matches!(self.busy, Some(Op::Fetch | Op::Pull | Op::Push | Op::Sync));
            let repo = self.current_repo().map(Path::to_path_buf);
            let auto_fetching = repo.is_some() && self.auto_fetch.running() == repo.as_deref();
            let idle = self.busy.is_none();
            let (ahead, behind, tracked) = (snap.ahead, snap.behind, snap.upstream.is_some());
            let mut start = None;
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                ui.spacing_mut().item_spacing.x = 8.0;
                ui.add_space(4.0);
                if busy_net {
                    let text = self
                        .progress
                        .clone()
                        .or_else(|| self.busy.map(|b| format!("{}…", b.label())))
                        .unwrap_or_default();
                    ui.label(RichText::new(clip(&text, 48)).color(theme::TEXT_DIM));
                    ui.spinner();
                    return;
                }
                let Some(op) = action.op() else {
                    ui.label(RichText::new(action.caption()).color(theme::TEXT_DIM))
                        .on_hover_text("Add a remote to this repository to push and pull");
                    return;
                };
                // Split button: the main action, and ▾ for the single steps.
                ui.spacing_mut().item_spacing.x = 1.0;
                let fill = if action.shares() {
                    theme::ACCENT
                } else {
                    theme::SURFACE_HI
                };
                let fg = if action.shares() {
                    theme::ON_ACCENT
                } else {
                    theme::TEXT
                };
                let more = egui::Button::new(RichText::new("▾").color(fg))
                    .fill(fill)
                    .corner_radius(egui::CornerRadius {
                        nw: 0,
                        sw: 0,
                        ne: 4,
                        se: 4,
                    })
                    .min_size(vec2(22.0, 30.0));
                ui.add_enabled_ui(idle, |ui| {
                    let (resp, _) =
                        egui::containers::menu::MenuButton::from_button(more).ui(ui, |ui| {
                            ui.set_min_width(190.0);
                            let item = |ui: &mut Ui, label: String, hint: &str, enabled: bool| {
                                ui.add_enabled(enabled, egui::Button::new(label).frame(false))
                                    .on_hover_text(hint)
                                    .on_disabled_hover_text(hint)
                                    .clicked()
                            };
                            if item(ui, "Fetch".into(), "Check the remote for new commits", true) {
                                start = Some(Op::Fetch);
                            }
                            let pull = if behind > 0 {
                                format!("Pull ↓{behind}")
                            } else {
                                "Pull".into()
                            };
                            let pull_hint = if tracked {
                                "Fetch, then bring the remote's commits into this branch"
                            } else {
                                "This branch is not on the remote yet"
                            };
                            if item(ui, pull, pull_hint, tracked) {
                                start = Some(Op::Pull);
                            }
                            let push = if !tracked {
                                "Publish branch".to_string()
                            } else if ahead > 0 {
                                format!("Push ↑{ahead}")
                            } else {
                                "Push".into()
                            };
                            if item(
                                ui,
                                push,
                                "Push only. Rejected if the remote has commits you don't",
                                true,
                            ) {
                                start = Some(Op::Push);
                            }
                            if tracked {
                                ui.separator();
                                if item(
                                    ui,
                                    "Sync (pull, then push)".into(),
                                    "Fetch, pull if behind, push if ahead",
                                    true,
                                ) {
                                    start = Some(Op::Sync);
                                }
                            }
                        });
                    resp.on_hover_text("Fetch, pull or push on its own");
                });
                let text = RichText::new(action.label())
                    .font(theme::semibold(theme::SIZE_BODY))
                    .color(fg);
                let main = egui::Button::new(text)
                    .fill(fill)
                    .corner_radius(egui::CornerRadius {
                        nw: 4,
                        sw: 4,
                        ne: 0,
                        se: 0,
                    })
                    .min_size(vec2(0.0, 30.0));
                if ui
                    .add_enabled(idle, main)
                    .on_hover_text(action.caption())
                    .clicked()
                {
                    start = Some(op);
                }
                if auto_fetching {
                    ui.add_space(8.0);
                    ui.spinner()
                        .on_hover_text("Checking the remote for new commits");
                }
            });
            if open_web {
                self.open_web();
            }
            if let (Some(op), Some(repo)) = (start, repo) {
                let job = match op {
                    Op::Pull => Job::Pull { repo },
                    Op::Push => Job::Push { repo },
                    Op::Sync => Job::Sync { repo },
                    _ => Job::Fetch { repo },
                };
                self.start_op(op, job);
            }
        });
    }

    fn repo_popup(&mut self, ctx: &egui::Context) {
        let mut open_idx = None;
        let mut remove_idx = None;
        let mut pick = None::<bool>;
        let mut open_clone = false;
        let mut open_accounts = false;
        let resp = egui::Window::new("repos")
            .title_bar(false)
            .resizable(false)
            .collapsible(false)
            .fixed_pos(egui::pos2(self.crumb_x[0], 52.0))
            .default_width(380.0)
            .show(ctx, |ui| {
                ui.set_width(380.0);
                ui.label(RichText::new("Repositories").strong());
                ui.separator();
                if self.persisted.repos.is_empty() {
                    ui.label(RichText::new("No repositories yet.").color(theme::TEXT_DIM));
                }
                ScrollArea::vertical().max_height(320.0).show(ui, |ui| {
                    for (i, p) in self.persisted.repos.iter().enumerate() {
                        ui.horizontal(|ui| {
                            let sel = self.persisted.current == Some(i);
                            let r = ui
                                .selectable_label(sel, Self::repo_name(p))
                                .on_hover_text(p.display().to_string());
                            if r.clicked() {
                                open_idx = Some(i);
                            }
                            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                if ui
                                    .small_button("✕")
                                    .on_hover_text("Remove from list")
                                    .clicked()
                                {
                                    remove_idx = Some(i);
                                }
                            });
                        });
                    }
                });
                ui.separator();
                ui.horizontal(|ui| {
                    if ui.button("Add existing…").clicked() {
                        pick = Some(false);
                    }
                    if ui.button("Create new…").clicked() {
                        pick = Some(true);
                    }
                    if ui.button("Clone…").clicked() {
                        open_clone = true;
                    }
                    if ui.button("Accounts…").clicked() {
                        open_accounts = true;
                    }
                });
                ui.horizontal(|ui| {
                    let r = ui.add(
                        egui::TextEdit::singleline(&mut self.add_path)
                            .hint_text("or paste a folder path")
                            .desired_width(290.0),
                    );
                    let enter = r.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter));
                    if (ui.button("Add").clicked() || enter) && !self.add_path.trim().is_empty() {
                        let path = PathBuf::from(self.add_path.trim());
                        self.add_path.clear();
                        self.start_op(Op::AddRepo, Job::AddRepo { path, init: false });
                    }
                });
            });

        if let Some(i) = open_idx {
            self.switch_repo(i);
        }
        if let Some(i) = remove_idx {
            self.persisted.repos.remove(i);
            match self.persisted.current {
                Some(c) if c == i => {
                    self.persisted.current = None;
                    self.snapshot = None;
                    self.diff = None;
                    self.selected_file = None;
                }
                Some(c) if c > i => self.persisted.current = Some(c - 1),
                _ => {}
            }
        }
        if open_clone {
            self.open_clone();
            self.popup = Popup::None;
        }
        if open_accounts {
            self.open_accounts_window();
            self.popup = Popup::None;
        }
        if let Some(init) = pick {
            // The native dialog is modal anyway; running it here is fine.
            if let Some(path) = rfd::FileDialog::new().pick_folder() {
                self.start_op(Op::AddRepo, Job::AddRepo { path, init });
            }
        }
        if let Some(r) = resp
            && r.response.clicked_elsewhere()
            && pointer_below_toolbar(ctx)
        {
            self.popup = Popup::None;
        }
    }

    fn branch_popup(&mut self, ctx: &egui::Context) {
        let Some(snap) = &self.snapshot else { return };
        let mut action: Option<BranchAction> = None;
        let mut create: Option<String> = None;
        let rows = branch_list::branch_rows(&snap.branches, &self.branch_filter);
        let enter_hint = !self.branch_filter.trim().is_empty();
        let current = snap.head_branch.clone();
        let current_label = current
            .clone()
            .unwrap_or_else(|| "the current branch".into());
        let idle = self.busy.is_none() && snap.state_note.is_none();
        let resp = egui::Window::new("branches")
            .title_bar(false)
            .resizable(false)
            .collapsible(false)
            .fixed_pos(egui::pos2(self.crumb_x[1], 52.0))
            .show(ctx, |ui| {
                ui.set_width(420.0);
                let filter_box = ui.add(
                    egui::TextEdit::singleline(&mut self.branch_filter)
                        .hint_text("Search branches")
                        .desired_width(f32::INFINITY),
                );
                // Keep focus in the filter unless a context menu is open.
                if !egui::Popup::is_any_open(ctx) {
                    filter_box.request_focus();
                }
                // Enter in the search box checks out the top match.
                let enter = !self.branch_filter.trim().is_empty()
                    && ui.input(|i| i.key_pressed(Key::Enter));
                let first = rows.iter().find_map(|r| r.branch());
                if enter
                    && let Some(b) = first.map(|i| &snap.branches[i])
                    && !b.is_head
                {
                    action = Some(BranchAction::Checkout(b.name.clone(), b.is_remote));
                }
                if rows.is_empty() {
                    ui.add_space(6.0);
                    ui.label(
                        RichText::new(format!("No branch matches “{}”", self.branch_filter.trim()))
                            .color(theme::TEXT_DIM),
                    );
                }
                let row_h = 24.0;
                ui.spacing_mut().item_spacing.y = 0.0;
                ScrollArea::vertical()
                    .id_salt("branch_list")
                    .max_height(420.0)
                    .auto_shrink([false, true])
                    .show_rows(ui, row_h, rows.len(), |ui, range| {
                    for row in &rows[range] {
                        let (rect, resp) = ui.allocate_exact_size(
                            vec2(ui.available_width(), row_h),
                            match row {
                                BranchRow::Header { .. } => Sense::hover(),
                                BranchRow::Branch(_) => Sense::click(),
                            },
                        );
                        let painter = ui.painter_at(rect);
                        let b = match *row {
                            BranchRow::Header { section, count } => {
                                let t = painter.text(
                                    egui::pos2(rect.left() + 4.0, rect.bottom() - 7.0),
                                    Align2::LEFT_CENTER,
                                    section.label().to_uppercase(),
                                    theme::semibold(theme::SIZE_META),
                                    theme::TEXT_DIM,
                                );
                                painter.text(
                                    egui::pos2(t.right() + 6.0, t.center().y),
                                    Align2::LEFT_CENTER,
                                    count.to_string(),
                                    FontId::proportional(theme::SIZE_META),
                                    theme::TEXT_DIM,
                                );
                                continue;
                            }
                            BranchRow::Branch(i) => &snap.branches[i],
                        };
                        let top_match = enter_hint && first == row.branch();
                        if resp.hovered() || top_match {
                            painter.rect_filled(rect, 3.0, theme::SURFACE_HI);
                        }
                        // Time first, so the name is clipped to what's left.
                        let when = b.commit_time.map(ago).unwrap_or_default();
                        let t = painter.text(
                            egui::pos2(rect.right() - 6.0, rect.center().y),
                            Align2::RIGHT_CENTER,
                            when,
                            FontId::proportional(theme::SIZE_META),
                            theme::TEXT_DIM,
                        );
                        let name_rect = egui::Rect::from_min_max(
                            rect.min,
                            egui::pos2(t.left() - 10.0, rect.max.y),
                        );
                        let (mark, color) = if b.is_head {
                            ("✔ ", theme::ACCENT)
                        } else {
                            ("", theme::TEXT)
                        };
                        painter.with_clip_rect(name_rect).text(
                            egui::pos2(rect.left() + 8.0, rect.center().y),
                            Align2::LEFT_CENTER,
                            format!("{mark}{}", b.name),
                            FontId::proportional(theme::SIZE_BODY),
                            color,
                        );
                        let mut tip = vec![b.name.clone()];
                        if let Some(up) = &b.upstream {
                            tip.push(format!("tracks {up}"));
                        }
                        if let Some(t) = b.commit_time {
                            tip.push(format!("last commit {}", ago(t)));
                        }
                        if let Some(t) = b.last_checkout.filter(|_| !b.is_head) {
                            tip.push(format!("checked out {}", ago(t)));
                        }
                        let r = resp.on_hover_text(tip.join("\n"));
                        if r.clicked() && !b.is_head {
                            action = Some(BranchAction::Checkout(b.name.clone(), b.is_remote));
                        }
                        r.context_menu(|ui| {
                            let other = !b.is_head && current.is_some();
                            if ui
                                .add_enabled(
                                    other && idle,
                                    egui::Button::new(format!("Merge into {current_label}")),
                                )
                                .clicked()
                            {
                                action = Some(BranchAction::Merge(b.name.clone()));
                                ui.close();
                            }
                            if ui
                                .add_enabled(
                                    other && idle,
                                    egui::Button::new(format!(
                                        "Rebase {current_label} onto this"
                                    )),
                                )
                                .clicked()
                            {
                                action = Some(BranchAction::Rebase(b.name.clone()));
                                ui.close();
                            }
                            if ui
                                .add_enabled(
                                    other,
                                    egui::Button::new(format!("Compare with {current_label}")),
                                )
                                .clicked()
                            {
                                action = Some(BranchAction::Compare(b.name.clone()));
                                ui.close();
                            }
                            if !b.is_remote {
                                ui.separator();
                                if ui
                                    .add_enabled(self.busy.is_none(), egui::Button::new("Rename…"))
                                    .clicked()
                                {
                                    action = Some(BranchAction::Rename(b.name.clone()));
                                    ui.close();
                                }
                                if ui
                                    .add_enabled(
                                        !b.is_head && self.busy.is_none(),
                                        egui::Button::new("Delete…"),
                                    )
                                    .clicked()
                                {
                                    action = Some(BranchAction::Delete(b.name.clone()));
                                    ui.close();
                                }
                            }
                        });
                    }
                });
                ui.separator();
                ui.horizontal(|ui| {
                    let r = ui.add(
                        egui::TextEdit::singleline(&mut self.new_branch)
                            .hint_text("new-branch-name")
                            .desired_width(240.0),
                    );
                    let enter = r.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter));
                    let valid = !self.new_branch.trim().is_empty();
                    if ui
                        .add_enabled(valid, egui::Button::new("Create branch"))
                        .clicked()
                        || (enter && valid)
                    {
                        create = Some(self.new_branch.trim().to_string());
                    }
                });
                ui.label(
                    RichText::new(format!(
                        "New branches start from {}. Right-click a branch to merge, rebase, compare, rename or delete it.",
                        snap.head_desc
                    ))
                    .small()
                    .color(theme::TEXT_DIM),
                );
            });

        let pushed = snap.head_pushed && snap.upstream.is_some();
        let repo = self.current_repo().map(Path::to_path_buf);
        if let (Some(action), Some(repo)) = (action, repo.clone()) {
            self.popup = Popup::None;
            match action {
                BranchAction::Checkout(name, is_remote) => self.start_op(
                    Op::Checkout,
                    Job::Checkout {
                        repo,
                        name,
                        is_remote,
                    },
                ),
                BranchAction::Merge(branch) => {
                    self.start_op(Op::Merge, Job::Merge { repo, branch })
                }
                BranchAction::Rebase(onto) => {
                    self.confirm = Some(Confirm::Rebase {
                        onto,
                        current: current_label,
                        pushed,
                    })
                }
                BranchAction::Rename(old) => {
                    self.rename = RenameDialog {
                        new: old.clone(),
                        old: Some(old),
                    }
                }
                BranchAction::Delete(name) => self.confirm = Some(Confirm::DeleteBranch(name)),
                BranchAction::Compare(name) => self.open_compare(name),
            }
            return;
        }
        if let (Some(name), Some(repo)) = (create, repo) {
            self.popup = Popup::None;
            self.new_branch.clear();
            self.start_op(Op::CreateBranch, Job::CreateBranch { repo, name });
        }
        if let Some(r) = resp
            && r.response.clicked_elsewhere()
            && pointer_below_toolbar(ctx)
            && !egui::Popup::is_any_open(ctx)
        {
            self.popup = Popup::None;
        }
    }

    fn rename_dialog(&mut self, ctx: &egui::Context) {
        let Some(old) = self.rename.old.clone() else {
            return;
        };
        let mut go = false;
        let mut close = false;
        egui::Window::new("Rename branch")
            .collapsible(false)
            .resizable(false)
            .anchor(Align2::CENTER_CENTER, vec2(0.0, 0.0))
            .show(ctx, |ui| {
                ui.label(format!("New name for {old}:"));
                let r =
                    ui.add(egui::TextEdit::singleline(&mut self.rename.new).desired_width(280.0));
                r.request_focus();
                let valid = !self.rename.new.trim().is_empty() && self.rename.new.trim() != old;
                if r.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter)) && valid {
                    go = true;
                }
                ui.add_space(8.0);
                ui.horizontal(|ui| {
                    if ui.add_enabled(valid, egui::Button::new("Rename")).clicked() {
                        go = true;
                    }
                    if ui.button("Cancel").clicked() {
                        close = true;
                    }
                });
            });
        if go && let Some(repo) = self.current_repo().map(Path::to_path_buf) {
            let new = self.rename.new.trim().to_string();
            self.rename = RenameDialog::default();
            self.start_op(Op::RenameBranch, Job::RenameBranch { repo, old, new });
        } else if close || ctx.input(|i| i.key_pressed(Key::Escape)) {
            self.rename = RenameDialog::default();
        }
    }

    fn changes_panel(&mut self, ui: &mut Ui) {
        let Some(snap) = &self.snapshot else { return };
        let branch = snap.head_branch.clone().unwrap_or_else(|| "HEAD".into());
        let total = snap.changes.len();
        let included = self.sel.included_count(&snap.changes);
        let all_state = self.sel.all_state(&snap.changes);
        let state_note = snap.state_note.clone();

        // Commit box pinned to the bottom of the sidebar.
        let can_amend = snap.head_oid.is_some() && !snap.head_pushed && snap.state_note.is_none();
        let head_message = snap.head_message.clone().unwrap_or_default();
        let head_summary = head_message.lines().next().unwrap_or("").to_string();
        let stashes = snap.stashes.clone();
        if !can_amend {
            self.amend = false;
        }
        Panel::bottom("commit_box")
            .resizable(false)
            .frame(egui::Frame::new().fill(theme::PANEL).inner_margin(10.0))
            .show(ui, |ui| {
                if !stashes.is_empty() {
                    egui::CollapsingHeader::new(
                        RichText::new(format!("Stashed changes ({})", stashes.len())).strong(),
                    )
                    .default_open(true)
                    .show(ui, |ui| {
                        for st in &stashes {
                            ui.horizontal(|ui| {
                                let label = st.message.trim_start_matches("On ").to_string();
                                ui.label(RichText::new(&label).small().color(theme::TEXT_DIM))
                                    .on_hover_text(&st.message);
                                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                    if ui.small_button("Discard").clicked() {
                                        self.confirm = Some(Confirm::DropStash(st.index, label.clone()));
                                    }
                                    if ui
                                        .add_enabled(self.busy.is_none(), egui::Button::new("Restore").small())
                                        .on_hover_text("Apply these changes to your working tree and remove the stash")
                                        .clicked()
                                        && let Some(repo) = self.current_repo().map(Path::to_path_buf)
                                    {
                                        self.start_op(Op::StashPop, Job::StashPop { repo, index: st.index });
                                    }
                                });
                            });
                        }
                    });
                    ui.separator();
                }
                if can_amend && !self.amend {
                    ui.horizontal(|ui| {
                        ui.label(RichText::new("Last commit").small().color(theme::TEXT_DIM));
                        ui.label(RichText::new(clip(&head_summary, 30)).small())
                            .on_hover_text(&head_summary);
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            if ui
                                .add_enabled(self.busy.is_none(), egui::Button::new("Undo").small())
                                .on_hover_text("Undo the last commit and keep its changes")
                                .clicked()
                                && let Some(repo) = self.current_repo().map(Path::to_path_buf)
                            {
                                self.start_op(Op::Undo, Job::Undo { repo });
                            }
                        });
                    });
                }
                if let Some(note) = &state_note {
                    ui.colored_label(theme::CONFLICT, note);
                }
                ui.add(
                    egui::TextEdit::singleline(&mut self.summary)
                        .hint_text("Summary (required)")
                        .desired_width(f32::INFINITY),
                );
                ui.add(
                    egui::TextEdit::multiline(&mut self.description)
                        .hint_text("Description")
                        .desired_rows(3)
                        .desired_width(f32::INFINITY),
                );
                if can_amend
                    && ui
                        .checkbox(&mut self.amend, "Amend last commit")
                        .on_hover_text("Replace the last (unpushed) commit with these changes and message")
                        .changed()
                    && self.amend
                    && self.summary.trim().is_empty()
                {
                    let (s, d) = head_message.split_once('\n').unwrap_or((&head_message, ""));
                    self.summary = s.trim().to_string();
                    self.description = d.trim().to_string();
                }
                let can_commit = !self.summary.trim().is_empty()
                    && (included > 0 || self.amend)
                    && self.busy.is_none();
                let text = if self.amend {
                    if included > 0 {
                        format!("Amend last commit (+{})", plural(included, "file"))
                    } else {
                        "Amend last commit".to_string()
                    }
                } else {
                    format!("Commit {} to {branch}", plural(included, "file"))
                };
                let label = RichText::new(text).strong().color(if can_commit {
                    theme::ON_ACCENT
                } else {
                    theme::TEXT_DIM
                });
                let btn = egui::Button::new(label)
                    .fill(if can_commit { theme::ACCENT } else { theme::SURFACE })
                    .min_size(vec2(ui.available_width(), 32.0));
                let shortcut =
                    ui.input(|i| i.modifiers.command && i.key_pressed(Key::Enter)) && can_commit;
                let why_not = if self.busy.is_some() {
                    "Wait for the current operation to finish"
                } else if self.summary.trim().is_empty() {
                    "Write a summary first"
                } else {
                    "Check at least one file to commit"
                };
                if ui
                    .add_enabled(can_commit, btn)
                    .on_hover_text("Ctrl/⌘ + Enter")
                    .on_disabled_hover_text(why_not)
                    .clicked()
                    || shortcut
                {
                    let (include, partial) = self.sel.commit_payload(
                        self.snapshot.as_ref().map(|s| s.changes.as_slice()).unwrap_or_default(),
                    );
                    let mut message = self.summary.trim().to_string();
                    if !self.description.trim().is_empty() {
                        message.push_str("\n\n");
                        message.push_str(self.description.trim());
                    }
                    if let Some(repo) = self.current_repo().map(Path::to_path_buf) {
                        self.start_op(
                            Op::Commit,
                            Job::Commit { repo, include, partial, message, amend: self.amend },
                        );
                    }
                }
            });

        // Header with select-all.
        let snap = self.snapshot.as_ref().unwrap();
        self.files_view
            .rows(&snap.changes, &self.sel, &self.change_filter);
        let filtered = self.change_filter.is_active();
        let shown = self.files_view.cached().len();
        let all_state = if filtered {
            let rows = self.files_view.cached();
            self.sel.files_state(rows.iter().map(|&i| &snap.changes[i]))
        } else {
            all_state
        };
        let mut stash_clicked = false;
        ui.add_space(6.0);
        ui.horizontal(|ui| {
            // Same painted tri-state box as the rows, lined up with them.
            let (cb, resp) = ui.allocate_exact_size(vec2(26.0, 20.0), Sense::click());
            paint_check(
                ui.painter(),
                egui::Rect::from_center_size(
                    egui::pos2(cb.left() + 16.0, cb.center().y),
                    vec2(14.0, 14.0),
                ),
                all_state,
            );
            if resp
                .on_hover_text(if filtered {
                    "Include or leave out every file the filter shows"
                } else {
                    "Include or leave out every file"
                })
                .on_hover_cursor(egui::CursorIcon::PointingHand)
                .clicked()
            {
                if filtered {
                    let rows = self.files_view.cached();
                    self.sel
                        .toggle_files(rows.iter().map(|&i| &snap.changes[i]));
                } else {
                    self.sel.toggle_all(&snap.changes);
                }
            }
            // Filtered: say what the list shows; the box shows what's in.
            let summary = if filtered {
                format!("{shown} of {total} shown")
            } else if included == total {
                plural(total, "changed file")
            } else {
                format!("{included} of {}", plural(total, "changed file"))
            };
            ui.label(RichText::new(summary).font(theme::semibold(theme::SIZE_BODY)));
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if total > 0
                    && ui
                        .add_enabled(self.busy.is_none(), egui::Button::new("Stash").small())
                        .on_hover_text("Stash all changes, including new files")
                        .clicked()
                {
                    stash_clicked = true;
                }
                if self.snap_inflight && loading_shown(ui.ctx(), self.last_refresh) {
                    ui.spinner();
                }
            });
        });
        if total > 0 || filtered {
            self.change_filter_bar(ui);
        }
        ui.separator();
        if stash_clicked && let Some(repo) = self.current_repo().map(Path::to_path_buf) {
            self.start_op(Op::Stash, Job::Stash { repo });
            return;
        }
        let snap = self.snapshot.as_ref().unwrap();
        // The bar may have changed the filter (or the header the picks).
        self.files_view
            .rows(&snap.changes, &self.sel, &self.change_filter);
        let rows = self.files_view.cached();

        if total == 0 {
            ui.add_space(20.0);
            ui.vertical_centered(|ui| {
                ui.label(RichText::new("No local changes").font(theme::semibold(theme::SIZE_BODY)));
                ui.label(
                    RichText::new("Edit files in this repository and they show up here.")
                        .small()
                        .color(theme::TEXT_DIM),
                );
            });
            return;
        }
        if rows.is_empty() {
            ui.add_space(20.0);
            let mut clear = false;
            ui.vertical_centered(|ui| {
                ui.label(RichText::new("No changes match the filter").color(theme::TEXT_DIM));
                clear = ui.button("Clear filter").clicked();
            });
            if clear {
                self.change_filter.clear();
            }
            return;
        }

        // Virtualised list: only visible rows are laid out, so 100k files is fine.
        let row_h = 24.0;
        let mut clicked: Option<String> = None;
        let mut toggled: Option<String> = None;
        let mut discard: Option<Vec<String>> = None;
        let mut copy: Option<String> = None;
        ui.spacing_mut().item_spacing.y = 0.0;
        ScrollArea::vertical()
            .auto_shrink([false, false])
            .show_rows(ui, row_h, rows.len(), |ui, range| {
                for change in rows[range].iter().map(|&i| &snap.changes[i]) {
                    let selected = self.selected_file.as_deref() == Some(change.path.as_str());
                    let (rect, resp) =
                        ui.allocate_exact_size(vec2(ui.available_width(), row_h), Sense::click());
                    paint_file_row(
                        &ui.painter_at(rect),
                        rect,
                        &change.path,
                        change.kind,
                        selected,
                        resp.hovered(),
                        Some(self.sel.file(&change.path)),
                    );

                    if resp.clicked() {
                        let pos = resp.interact_pointer_pos().unwrap_or_default();
                        if pos.x < rect.left() + 30.0 {
                            toggled = Some(change.path.clone());
                        } else {
                            clicked = Some(change.path.clone());
                        }
                    }
                    resp.on_hover_text(&change.path).context_menu(|ui| {
                        if ui.button("Discard changes…").clicked() {
                            discard = Some(vec![change.path.clone()]);
                            ui.close();
                        }
                        if ui.button("Copy path").clicked() {
                            copy = Some(change.path.clone());
                            ui.close();
                        }
                    });
                }
            });

        if let Some(p) = toggled {
            self.sel.toggle_file(&p);
        }
        if let Some(p) = clicked
            && self.selected_file.as_deref() != Some(p.as_str())
        {
            self.selected_file = Some(p);
            self.request_diff();
        }
        if let Some(d) = discard {
            self.confirm = Some(Confirm::DiscardFiles(d));
        }
        if let Some(c) = copy {
            ui.ctx().copy_text(c);
        }
    }

    /// Chips under the Changes header: kinds (with counts), then how the
    /// file stands in the commit. Same model as the TUI (core::filter).
    fn change_filter_bar(&mut self, ui: &mut Ui) {
        let before = self.change_filter;
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing = vec2(4.0, 4.0);
            ui.add_space(8.0); // line up with the header text
            for k in KindFilter::ALL {
                let n = self.files_view.count(k);
                let on = self.change_filter.kind_on(k);
                if n == 0 && !on {
                    continue;
                }
                let color = if on { theme::BG } else { kind_color(k.kind()) };
                let text = RichText::new(format!("{} {n}", k.kind().letter()))
                    .small()
                    .strong()
                    .color(color);
                let mut btn = egui::Button::new(text).small();
                if on {
                    btn = btn.fill(kind_color(k.kind()));
                }
                if ui
                    .add(btn)
                    .on_hover_text(format!("Show only {} files", k.label().to_lowercase()))
                    .clicked()
                {
                    self.change_filter.toggle_kind(k);
                }
            }
            // Narrow sidebar: put the commit-state chips on their own row
            // instead of letting them wrap one by one.
            if ui.max_rect().right() - ui.cursor().min.x < 170.0 {
                ui.end_row();
                ui.add_space(8.0);
            } else {
                ui.separator();
            }
            for (p, label, tip) in [
                (
                    PickFilter::Included,
                    "In",
                    "Files fully or partly in the next commit",
                ),
                (
                    PickFilter::Partly,
                    "Partly",
                    "Files with only some lines picked",
                ),
                (
                    PickFilter::Excluded,
                    "Out",
                    "Files left out of the next commit",
                ),
            ] {
                let on = self.change_filter.picks == p;
                let text = RichText::new(label).small();
                if ui
                    .add(egui::Button::selectable(on, text))
                    .on_hover_text(tip)
                    .clicked()
                {
                    self.change_filter.picks = if on { PickFilter::Any } else { p };
                }
            }
            if self.change_filter.is_active()
                && ui
                    .add(
                        egui::Button::new(RichText::new("× Clear").small().color(theme::TEXT_DIM))
                            .frame(false),
                    )
                    .clicked()
            {
                self.change_filter.clear();
            }
        });
        // Keep a visible file selected after the filter changes.
        if self.change_filter != before
            && let Some(snap) = &self.snapshot
        {
            let rows = self
                .files_view
                .rows(&snap.changes, &self.sel, &self.change_filter);
            let visible = |p: &str| rows.iter().any(|&i| snap.changes[i].path == p);
            if !self.selected_file.as_deref().is_some_and(visible) {
                self.selected_file = rows.first().map(|&i| snap.changes[i].path.clone());
                self.request_diff();
            }
        }
    }

    fn diff_view(&mut self, ui: &mut Ui) {
        // Conflicted files are resolved in the editor, not line by line.
        let pickable = self.diff.as_ref().is_some_and(|d| {
            d.lines_selectable()
                && self.snapshot.as_ref().is_some_and(|s| {
                    s.changes
                        .iter()
                        .any(|c| c.path == d.path && c.kind != ChangeKind::Conflicted)
                })
        });
        let pick = draw_diff(
            ui,
            "work_diff",
            self.diff.as_ref(),
            self.diff_loading,
            "Select a file to see its changes",
            pickable.then_some(&self.sel),
        );
        if let (Some(p), Some(d)) = (pick, self.diff.as_ref()) {
            match p {
                Pick::Line(i) => self.sel.toggle_line(d, i),
                Pick::Hunk(i) => self.sel.toggle_hunk(d, i),
            };
        }
    }

    fn welcome(&mut self, ui: &mut Ui) {
        ui.vertical_centered(|ui| {
            ui.add_space(ui.available_height() * 0.25);
            ui.label(
                RichText::new("gitrust")
                    .size(36.0)
                    .strong()
                    .color(theme::ACCENT),
            );
            ui.label(RichText::new("A fast desktop git client").color(theme::TEXT_DIM));
            ui.add_space(24.0);
            if ui
                .add(egui::Button::new("Add an existing repository…").min_size(vec2(260.0, 34.0)))
                .clicked()
                && let Some(path) = rfd::FileDialog::new().pick_folder()
            {
                self.start_op(Op::AddRepo, Job::AddRepo { path, init: false });
            }
            if ui
                .add(egui::Button::new("Create a new repository…").min_size(vec2(260.0, 34.0)))
                .clicked()
                && let Some(path) = rfd::FileDialog::new().pick_folder()
            {
                self.start_op(Op::AddRepo, Job::AddRepo { path, init: true });
            }
            if ui
                .add(egui::Button::new("Clone a repository…").min_size(vec2(260.0, 34.0)))
                .clicked()
            {
                self.open_clone();
            }
            if ui
                .add(egui::Button::new("Sign in to GitHub or GitLab…").min_size(vec2(260.0, 34.0)))
                .clicked()
            {
                self.open_accounts_window();
            }
            ui.add_space(8.0);
            ui.label(
                RichText::new("Tip: run `gitrust <path>` to open a repository directly")
                    .small()
                    .color(theme::TEXT_DIM),
            );
        });
    }

    fn status_bar(&mut self, ui: &mut Ui) {
        ui.horizontal_centered(|ui| {
            if let Some(p) = &self.progress {
                ui.spinner();
                ui.label(RichText::new(p).color(theme::TEXT_DIM));
            } else if let Some(t) = &self.toast {
                let color = if t.error {
                    theme::REMOVED
                } else {
                    theme::ADDED
                };
                ui.label(RichText::new(&t.text).color(color));
            } else if let Some(e) = &self.snap_error {
                ui.label(RichText::new(e).color(theme::REMOVED));
            } else if let Some(p) = self.current_repo() {
                ui.label(
                    RichText::new(p.display().to_string())
                        .small()
                        .color(theme::TEXT_DIM),
                );
            }
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                let (text, hover) = match &self.log_dir {
                    Some(d) => (
                        "Logging",
                        format!(
                            "Performance log: {}\nClick to copy the folder path.",
                            d.display()
                        ),
                    ),
                    None => (
                        "Logging off",
                        "Turned off by --no-log or GITRUST_LOG=off.".into(),
                    ),
                };
                let r = ui
                    .add(
                        egui::Label::new(RichText::new(text).small().color(theme::TEXT_DIM))
                            .sense(egui::Sense::click()),
                    )
                    .on_hover_text(hover);
                if r.clicked()
                    && let Some(d) = self.log_dir.clone()
                {
                    ui.ctx().copy_text(d.display().to_string());
                    self.notify("Copied log folder path", false);
                }
            });
        });
    }

    fn confirm_dialog(&mut self, ctx: &egui::Context) {
        let Some(confirm) = &self.confirm else {
            return;
        };
        let (title, lines, button): (&str, Vec<String>, &str) = match confirm {
            Confirm::DiscardFiles(paths) => (
                "Discard changes?",
                std::iter::once("This permanently discards your changes to:".to_string())
                    .chain(paths.iter().take(10).cloned())
                    .collect(),
                "Discard",
            ),
            Confirm::DropStash(_, label) => (
                "Discard stash?",
                vec![
                    "This permanently deletes the stashed changes:".to_string(),
                    label.clone(),
                ],
                "Discard stash",
            ),
            Confirm::AbortOp(op) => (
                "Abort?",
                vec![format!(
                    "This stops the {} and puts the branch back where it was. Conflict resolutions made so far are lost.",
                    op.to_lowercase()
                )],
                "Abort",
            ),
            Confirm::Rebase {
                onto,
                current,
                pushed,
            } => (
                "Rebase branch?",
                {
                    let mut v = vec![format!(
                        "Replay the commits of {current} on top of {onto}. This rewrites them."
                    )];
                    if *pushed {
                        v.push(format!(
                            "{current} is already pushed, so you will have to force push afterwards."
                        ));
                    }
                    v
                },
                "Rebase",
            ),
            Confirm::DeleteBranch(name) => (
                "Delete branch?",
                vec![format!(
                    "Delete the local branch {name}? Its remote branch, if any, is kept."
                )],
                "Delete",
            ),
            Confirm::ForceDeleteBranch(name, commits) => (
                "Delete unmerged branch?",
                vec![format!(
                    "{name} has {commits} commit{} that are not on the current branch or its upstream. Deleting it loses them.",
                    if *commits == 1 { "" } else { "s" }
                )],
                "Delete anyway",
            ),
        };
        let mut close = false;
        let mut go = false;
        egui::Window::new(title)
            .collapsible(false)
            .resizable(false)
            .anchor(Align2::CENTER_CENTER, vec2(0.0, 0.0))
            .show(ctx, |ui| {
                for (i, l) in lines.iter().enumerate() {
                    if i == 0 {
                        ui.label(l);
                    } else {
                        ui.label(RichText::new(l).monospace());
                    }
                }
                ui.add_space(8.0);
                ui.horizontal(|ui| {
                    if ui
                        .add(
                            egui::Button::new(RichText::new(button).color(theme::ON_ACCENT))
                                .fill(theme::REMOVED),
                        )
                        .clicked()
                    {
                        go = true;
                    }
                    if ui.button("Cancel").clicked() {
                        close = true;
                    }
                });
            });
        if go
            && let Some(repo) = self.current_repo().map(Path::to_path_buf)
            && let Some(c) = self.confirm.take()
        {
            match c {
                Confirm::DiscardFiles(paths) => {
                    self.start_op(Op::Discard, Job::Discard { repo, paths })
                }
                Confirm::DropStash(index, _) => {
                    self.start_op(Op::StashDrop, Job::StashDrop { repo, index })
                }
                Confirm::AbortOp(_) => self.start_op(Op::AbortOp, Job::AbortOp { repo }),
                Confirm::Rebase { onto, .. } => {
                    self.start_op(Op::Rebase, Job::Rebase { repo, onto })
                }
                Confirm::DeleteBranch(name) => self.start_op(
                    Op::DeleteBranch,
                    Job::DeleteBranch {
                        repo,
                        name,
                        force: false,
                    },
                ),
                Confirm::ForceDeleteBranch(name, _) => self.start_op(
                    Op::DeleteBranch,
                    Job::DeleteBranch {
                        repo,
                        name,
                        force: true,
                    },
                ),
            }
        }
        if close || ctx.input(|i| i.key_pressed(Key::Escape)) {
            self.confirm = None;
        }
    }

    fn clone_dialog(&mut self, ctx: &egui::Context) {
        if !self.clone.open {
            return;
        }
        let mut close = false;
        let mut start = None;
        let mut pick = false;
        let mut load_repos = false;
        let mut picked_url: Option<(String, bool)> = None;
        let url = if self.clone.from_account {
            self.selected_account_clone_url().unwrap_or_default()
        } else {
            git_ops::normalize_clone_url(&self.clone.url)
        };
        let name = git_ops::repo_name_from_url(&url);
        let dest = PathBuf::from(self.clone.parent.trim()).join(&name);
        let cloning = self.busy == Some(Op::Clone);
        egui::Window::new("Clone a repository")
            .collapsible(false)
            .resizable(false)
            .anchor(Align2::CENTER_CENTER, vec2(0.0, 0.0))
            .show(ctx, |ui| {
                ui.set_width(560.0);
                ui.horizontal(|ui| {
                    if ui
                        .selectable_label(!self.clone.from_account, "URL")
                        .clicked()
                    {
                        self.clone.from_account = false;
                    }
                    if ui
                        .selectable_label(self.clone.from_account, "From account")
                        .clicked()
                    {
                        self.clone.from_account = true;
                        load_repos = true;
                    }
                });
                ui.separator();
                if self.clone.from_account {
                    if let Some(u) = self.account_repo_picker(ui) {
                        picked_url = Some(u);
                    }
                } else {
                    ui.label("Repository URL or GitHub owner/name");
                    ui.add(
                        egui::TextEdit::singleline(&mut self.clone.url)
                            .hint_text("owner/repo  or  https://github.com/owner/repo.git")
                            .desired_width(f32::INFINITY),
                    );
                }
                ui.add_space(4.0);
                ui.label("Local folder");
                ui.horizontal(|ui| {
                    ui.add(egui::TextEdit::singleline(&mut self.clone.parent).desired_width(360.0));
                    if ui.button("Choose…").clicked() {
                        pick = true;
                    }
                });
                if !name.is_empty() {
                    ui.label(
                        RichText::new(format!("Clones into {}", dest.display()))
                            .small()
                            .color(theme::TEXT_DIM),
                    );
                }
                ui.add_space(8.0);
                ui.horizontal(|ui| {
                    let ok = !name.is_empty()
                        && !self.clone.parent.trim().is_empty()
                        && self.busy.is_none();
                    if ui
                        .add_enabled(
                            ok,
                            egui::Button::new(RichText::new("Clone").color(theme::ON_ACCENT))
                                .fill(theme::ACCENT),
                        )
                        .clicked()
                    {
                        start = Some((url.clone(), dest.clone()));
                    }
                    if ui
                        .add_enabled(!cloning, egui::Button::new("Cancel"))
                        .clicked()
                    {
                        close = true;
                    }
                    if cloning {
                        ui.spinner();
                    }
                });
            });
        if pick && let Some(p) = rfd::FileDialog::new().pick_folder() {
            self.clone.parent = p.display().to_string();
        }
        if load_repos {
            self.ensure_account_repos();
        }
        // Double-click on a repo in the list clones it right away.
        if let Some((u, true)) = picked_url
            && self.busy.is_none()
            && !self.clone.parent.trim().is_empty()
        {
            let dest =
                PathBuf::from(self.clone.parent.trim()).join(git_ops::repo_name_from_url(&u));
            start = Some((u, dest));
        }
        if let Some((url, dest)) = start {
            self.start_op(Op::Clone, Job::Clone { url, dest });
        }
        if close || (!cloning && ctx.input(|i| i.key_pressed(Key::Escape))) {
            self.clone.open = false;
        }
    }

    /// Underline tabs with a change count, on the same 40 px line as the
    /// diff header.
    fn tab_bar(&mut self, ui: &mut Ui) {
        let n_changes = self.snapshot.as_ref().map_or(0, |s| s.changes.len());
        let (bar, _) = ui.allocate_exact_size(vec2(ui.available_width(), 40.0), Sense::hover());
        let mut x = bar.left() + 10.0;
        for (tab, label) in [
            (Tab::Changes, "Changes"),
            (Tab::History, "History"),
            (Tab::Compare, "Compare"),
        ] {
            let sel = self.tab == tab;
            let font = theme::semibold(theme::SIZE_BODY);
            let color = if sel { theme::TEXT } else { theme::TEXT_DIM };
            let galley = ui.fonts_mut(|f| f.layout_no_wrap(label.to_owned(), font.clone(), color));
            let badge = (tab == Tab::Changes && n_changes > 0).then(|| n_changes.to_string());
            let badge_w = badge
                .as_ref()
                .map_or(0.0, |b| 10.0 + 7.5 * b.len() as f32 + 6.0);
            let w = galley.size().x + badge_w;
            let rect = egui::Rect::from_min_size(egui::pos2(x, bar.top()), vec2(w, bar.height()));
            let resp = ui.interact(rect, ui.scope_id().with(label), Sense::click());
            let painter = ui.painter();
            let text_color = if resp.hovered() && !sel {
                theme::TEXT
            } else {
                color
            };
            painter.galley_with_override_text_color(
                egui::pos2(x, bar.center().y - galley.size().y / 2.0),
                galley.clone(),
                text_color,
            );
            if let Some(b) = badge {
                let r = egui::Rect::from_min_size(
                    egui::pos2(x + galley.size().x + 6.0, bar.center().y - 8.0),
                    vec2(badge_w - 6.0, 16.0),
                );
                painter.rect_filled(r, 8.0, theme::SURFACE);
                painter.text(
                    r.center(),
                    Align2::CENTER_CENTER,
                    b,
                    FontId::monospace(11.0),
                    theme::TEXT_DIM,
                );
            }
            if sel {
                painter.rect_filled(
                    egui::Rect::from_min_size(egui::pos2(x, bar.bottom() - 2.0), vec2(w, 2.0)),
                    0.0,
                    theme::TEXT,
                );
            }
            if resp
                .on_hover_cursor(egui::CursorIcon::PointingHand)
                .clicked()
            {
                self.tab = tab;
            }
            x += w + 22.0;
        }
        ui.painter().line_segment(
            [bar.left_bottom(), bar.right_bottom()],
            Stroke::new(1.0, theme::BORDER),
        );
        if self.tab == Tab::History && self.history_stale() {
            self.load_history();
        }
    }

    fn history_panel(&mut self, ui: &mut Ui) {
        let mut load_more = false;
        if self.hist.commits.len() >= self.hist.limit && self.hist.limit > 0 {
            Panel::bottom("history_more")
                .resizable(false)
                .frame(egui::Frame::new().fill(theme::PANEL).inner_margin(6.0))
                .show(ui, |ui| {
                    if ui
                        .add_sized(
                            vec2(ui.available_width(), 26.0),
                            egui::Button::new("Load more commits"),
                        )
                        .clicked()
                    {
                        load_more = true;
                    }
                });
        }
        let can_rewrite = self.snapshot.as_ref().is_some_and(|s| {
            s.head_branch.is_some() && s.state_note.is_none() && s.head_oid.is_some()
        });
        Panel::top("history_tools")
            .resizable(false)
            .frame(
                egui::Frame::new()
                    .fill(theme::PANEL)
                    .inner_margin(egui::Margin::symmetric(0, 6)),
            )
            .show(ui, |ui| {
                if ui
                    .add_enabled(
                        can_rewrite && self.busy.is_none(),
                        egui::Button::new("Edit unpushed commits…")
                            .min_size(vec2(ui.available_width(), 26.0)),
                    )
                    .on_disabled_hover_text(
                        "Needs a checked-out branch with no merge or rebase in progress",
                    )
                    .clicked()
                {
                    self.open_rewrite();
                }
                if let Some(u) = self.snapshot.as_ref().map(|s| &s.unpushed)
                    && !u.ids.is_empty()
                {
                    let plus = if u.capped { "+" } else { "" };
                    // With an upstream the marks mean "not on that branch".
                    let target = self
                        .snapshot
                        .as_ref()
                        .and_then(|s| s.upstream.clone())
                        .or_else(|| u.remote.clone())
                        .unwrap_or_else(|| "the remote".into());
                    ui.add_space(4.0);
                    ui.horizontal(|ui| {
                        ui.add_space(10.0);
                        ui.label(
                            RichText::new(format!(
                                "↑ {}{plus} not on {target} yet",
                                plural(u.ids.len(), "commit")
                            ))
                            .small()
                            .color(theme::ACCENT),
                        )
                        .on_hover_text("Marked \"Not pushed\" below. Push sends them.");
                    });
                }
            });
        if self.hist.commits.is_empty() {
            ui.add_space(20.0);
            ui.vertical_centered(|ui| {
                if self.hist.loading {
                    ui.spinner();
                } else {
                    ui.label(RichText::new("No commits yet").color(theme::TEXT_DIM));
                }
            });
            return;
        }
        let snap = self.snapshot.as_ref();
        let head_unpushed = snap.is_some_and(|s| !s.head_pushed && s.state_note.is_none());
        let unpushed = snap.map(|s| &s.unpushed);
        let row_h = 46.0;
        let mut clicked = None;
        let mut copy = None;
        let mut undo = false;
        ui.spacing_mut().item_spacing.y = 0.0;
        ScrollArea::vertical()
            .id_salt("history_list")
            .auto_shrink([false, false])
            .show_rows(ui, row_h, self.hist.commits.len(), |ui, range| {
                let start = range.start;
                for (i, c) in self.hist.commits[range].iter().enumerate() {
                    let idx = start + i;
                    let selected = self.hist.selected.as_deref() == Some(c.id.as_str());
                    let (rect, resp) =
                        ui.allocate_exact_size(vec2(ui.available_width(), row_h), Sense::click());
                    let painter = ui.painter_at(rect);
                    if selected {
                        painter.rect_filled(rect, 3.0, theme::SURFACE_HI);
                        painter.rect_filled(
                            egui::Rect::from_min_size(rect.min, vec2(2.0, rect.height())),
                            0.0,
                            theme::TEXT,
                        );
                    } else if resp.hovered() {
                        painter.rect_filled(rect, 3.0, theme::SURFACE);
                    }
                    painter.line_segment(
                        [rect.left_bottom(), rect.right_bottom()],
                        Stroke::new(1.0, theme::BORDER),
                    );
                    let x = rect.left() + 12.0;
                    let max_chars = ((rect.width() - 24.0) / 7.2).max(8.0) as usize;
                    painter.text(
                        egui::pos2(x, rect.top() + 15.0),
                        Align2::LEFT_CENTER,
                        clip(&c.summary, max_chars),
                        FontId::proportional(theme::SIZE_BODY),
                        theme::TEXT,
                    );
                    let meta = format!("{}, {}", c.author, ago(c.time));
                    let m = painter.text(
                        egui::pos2(x, rect.top() + 33.0),
                        Align2::LEFT_CENTER,
                        clip(&meta, max_chars),
                        FontId::proportional(theme::SIZE_META),
                        theme::TEXT_DIM,
                    );
                    // Violet = local work that hasn't been pushed yet.
                    if unpushed.is_some_and(|u| u.contains(&c.id)) {
                        painter.text(
                            egui::pos2(m.right() + 10.0, m.center().y),
                            Align2::LEFT_CENTER,
                            "Not pushed",
                            FontId::proportional(theme::SIZE_META),
                            theme::ACCENT,
                        );
                    }
                    if resp.clicked() && !selected {
                        clicked = Some(c.id.clone());
                    }
                    resp.context_menu(|ui| {
                        if ui.button("Copy SHA").clicked() {
                            copy = Some(c.id.clone());
                            ui.close();
                        }
                        if idx == 0 && head_unpushed && ui.button("Undo commit").clicked() {
                            undo = true;
                            ui.close();
                        }
                    });
                }
            });
        if let Some(id) = clicked {
            self.select_commit(id);
        }
        if let Some(c) = copy {
            ui.ctx().copy_text(c);
        }
        if undo && let Some(repo) = self.current_repo().map(Path::to_path_buf) {
            self.start_op(Op::Undo, Job::Undo { repo });
        }
        if load_more {
            self.hist.limit += HISTORY_PAGE;
            self.load_history();
        }
    }

    fn open_rewrite(&mut self) {
        let Some(repo) = self.current_repo().map(Path::to_path_buf) else {
            return;
        };
        self.rewrite = RewriteState {
            open: true,
            loading: true,
            generation: self.rewrite.generation + 1,
            ..Default::default()
        };
        self.worker.run(Job::LoadRebasePlan {
            generation: self.rewrite.generation,
            repo,
        });
    }

    /// Merge / rebase / cherry-pick stopped on conflicts: list the files,
    /// open each in the IDE, continue or abort. Shown above both tabs.
    fn conflict_panel(&mut self, ui: &mut Ui, state: &ConflictState) {
        let repo = self.current_repo().map(Path::to_path_buf);
        let unresolved = state.unresolved();
        egui::Frame::new()
            .fill(theme::SURFACE)
            .stroke(Stroke::new(1.0, theme::CONFLICT))
            .corner_radius(4.0)
            .inner_margin(8.0)
            .outer_margin(egui::Margin::symmetric(0, 6))
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                let title = if state.files.is_empty() {
                    format!("{} paused", state.op.label())
                } else if unresolved == 0 {
                    format!("{}: all conflicts resolved", state.op.label())
                } else {
                    format!("{}: {}", state.op.label(), plural(unresolved, "conflicted file"))
                };
                ui.label(RichText::new(title).strong().color(theme::CONFLICT));
                if unresolved > 0 {
                    ui.label(
                        RichText::new("Fix them in your editor, save, then Continue.")
                            .small()
                            .color(theme::TEXT_DIM),
                    );
                }
                ScrollArea::vertical()
                    .id_salt("conflict_files")
                    .max_height(160.0)
                    .show(ui, |ui| {
                        for f in &state.files {
                            ui.horizontal(|ui| {
                                let (mark, color) = if f.resolved {
                                    ("✔", theme::ADDED)
                                } else {
                                    ("!", theme::CONFLICT)
                                };
                                ui.label(RichText::new(mark).strong().color(color));
                                ui.label(RichText::new(clip(&f.path, 40)).monospace().small())
                                    .on_hover_text(&f.path);
                                if f.kind == ConflictKind::DeletedByOne {
                                    ui.label(RichText::new("deleted on one side").small().color(theme::TEXT_DIM));
                                }
                                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                    if !f.resolved
                                        && ui
                                            .add_enabled(self.busy.is_none(), egui::Button::new("Mark resolved").small())
                                            .on_hover_text("Keep the file as it is now in your work tree (or deleted, if you deleted it)")
                                            .clicked()
                                        && let Some(r) = repo.clone()
                                    {
                                        self.start_op(
                                            Op::MarkResolved,
                                            Job::MarkResolved { repo: r, path: f.path.clone() },
                                        );
                                    }
                                    if ui.small_button("Open").on_hover_text("Open in your editor").clicked()
                                        && let Some(r) = &repo
                                    {
                                        let launch = ide::plan(None, &r.join(&f.path), None);
                                        match ide::spawn_detached(launch) {
                                            Ok(m) => self.notify(m, false),
                                            Err(e) => self.notify(e, true),
                                        }
                                    }
                                });
                            });
                        }
                    });
                ui.add_space(4.0);
                ui.horizontal(|ui| {
                    let idle = self.busy.is_none();
                    if ui
                        .add_enabled(
                            idle && unresolved == 0,
                            egui::Button::new(RichText::new("Continue").color(theme::ON_ACCENT))
                                .fill(theme::ACCENT),
                        )
                        .on_disabled_hover_text("Resolve every file first")
                        .clicked()
                        && let Some(r) = repo.clone()
                    {
                        self.start_op(Op::ContinueOp, Job::ContinueOp { repo: r });
                    }
                    if ui.add_enabled(idle, egui::Button::new("Abort")).clicked() {
                        self.confirm = Some(Confirm::AbortOp(state.op.label().to_string()));
                    }
                    if ui.small_button("⟳").on_hover_text("Re-check files (F5)").clicked() {
                        self.refresh();
                    }
                });
            });
    }

    fn rewrite_window(&mut self, ctx: &egui::Context) {
        if !self.rewrite.open {
            return;
        }
        let mut open = true;
        let mut apply = false;
        let mut reset = false;
        let busy = self.busy == Some(Op::RewriteCommits);
        egui::Window::new("Squash, reorder or edit commits")
            .open(&mut open)
            .collapsible(false)
            .resizable(true)
            .default_size(vec2(620.0, 520.0))
            .anchor(Align2::CENTER_CENTER, vec2(0.0, 0.0))
            .show(ctx, |ui| {
                if self.rewrite.loading {
                    ui.spinner();
                    return;
                }
                if let Some(e) = &self.rewrite.error {
                    ui.colored_label(theme::REMOVED, e);
                    return;
                }
                let st = &mut self.rewrite;
                let (Some(plan), Some(original)) = (st.plan.as_mut(), st.original.as_ref()) else {
                    return;
                };
                ui.label(
                    RichText::new(format!(
                        "{} on {}, oldest first. Squash folds into the kept commit above. Loaded in {} ms.",
                        plural(plan.items.len(), "unpushed commit"),
                        plan.branch,
                        plan.load_ms
                    ))
                    .small()
                    .color(theme::TEXT_DIM),
                );
                if let Some(note) = &plan.limit_note {
                    ui.label(RichText::new(note).small().color(theme::MODIFIED));
                }
                ui.separator();
                let mut action: Option<(usize, PlanAction)> = None;
                let mut mv: Option<(usize, bool)> = None;
                let n = plan.items.len();
                let footer_h = 70.0;
                ScrollArea::vertical()
                    .id_salt("rewrite_list")
                    .max_height((ui.available_height() - footer_h).max(120.0))
                    .auto_shrink([false, true])
                    .show(ui, |ui| {
                        for idx in 0..n {
                            let item = &mut plan.items[idx];
                            let dim = item.action != PlanAction::Pick;
                            ui.horizontal(|ui| {
                                for a in [PlanAction::Pick, PlanAction::Squash, PlanAction::Drop] {
                                    if ui
                                        .selectable_label(item.action == a, a.label())
                                        .clicked()
                                        && item.action != a
                                    {
                                        action = Some((idx, a));
                                    }
                                }
                                if ui.add_enabled(idx > 0, egui::Button::new("↑").small()).clicked() {
                                    mv = Some((idx, true));
                                }
                                if ui.add_enabled(idx + 1 < n, egui::Button::new("↓").small()).clicked() {
                                    mv = Some((idx, false));
                                }
                                ui.label(RichText::new(item.short_id()).monospace().color(theme::TEXT_DIM));
                                let mut text = RichText::new(clip(item.summary(), 60));
                                if dim {
                                    text = text.color(theme::TEXT_DIM);
                                }
                                if item.action == PlanAction::Drop {
                                    text = text.strikethrough();
                                }
                                if item.message != item.original && item.action == PlanAction::Pick {
                                    text = text.color(theme::ACCENT);
                                }
                                let r = ui.add(egui::Label::new(text).sense(Sense::click()))
                                    .on_hover_text("Click to edit the message");
                                if r.clicked() && item.action == PlanAction::Pick {
                                    st.editing = if st.editing == Some(idx) { None } else { Some(idx) };
                                }
                            });
                            if st.editing == Some(idx) && item.action == PlanAction::Pick {
                                ui.add(
                                    egui::TextEdit::multiline(&mut item.message)
                                        .desired_rows(4)
                                        .desired_width(f32::INFINITY),
                                );
                            }
                        }
                    });
                if let Some((idx, a)) = action {
                    match a {
                        PlanAction::Squash => plan.squash(idx),
                        other => plan.items[idx].action = other,
                    }
                }
                if let Some((idx, up)) = mv
                    && let Some(to) = plan.move_item(idx, up)
                    && st.editing == Some(idx)
                {
                    st.editing = Some(to);
                }
                ui.separator();
                let invalid = plan.validate().err();
                let noop = plan.is_noop(original);
                if let Some(e) = &invalid {
                    ui.colored_label(theme::REMOVED, e);
                } else {
                    ui.label(
                        RichText::new("Rewrites these commits. Uncommitted changes are stashed and put back.")
                            .small()
                            .color(theme::TEXT_DIM),
                    );
                }
                ui.horizontal(|ui| {
                    let label = if busy { "Rewriting…" } else { "Apply" };
                    if ui
                        .add_enabled(
                            invalid.is_none() && !noop && self.busy.is_none(),
                            egui::Button::new(RichText::new(label).color(theme::ON_ACCENT)).fill(theme::ACCENT),
                        )
                        .clicked()
                    {
                        apply = true;
                    }
                    if ui.add_enabled(!noop, egui::Button::new("Reset")).clicked() {
                        reset = true;
                    }
                });
            });
        if reset {
            self.rewrite.plan = self.rewrite.original.clone();
            self.rewrite.editing = None;
        }
        if apply
            && let (Some(repo), Some(plan)) = (
                self.current_repo().map(Path::to_path_buf),
                self.rewrite.plan.clone(),
            )
        {
            self.start_op(Op::RewriteCommits, Job::RewriteCommits { repo, plan });
        }
        if !open && !busy {
            self.rewrite = RewriteState::default();
        }
    }

    fn commit_view(&mut self, ui: &mut Ui) {
        let Some(c) = self
            .hist
            .selected
            .as_ref()
            .and_then(|id| self.hist.commits.iter().find(|c| &c.id == id))
            .cloned()
        else {
            ui.centered_and_justified(|ui| {
                ui.label(RichText::new("Select a commit").color(theme::TEXT_DIM));
            });
            return;
        };

        // Header: summary, body, author, date, SHA.
        ui.label(RichText::new(&c.summary).font(theme::semibold(theme::SIZE_TITLE)));
        let body = c.message.split_once('\n').map(|x| x.1.trim()).unwrap_or("");
        if !body.is_empty() {
            ui.label(RichText::new(body).color(theme::TEXT_DIM));
        }
        ui.horizontal(|ui| {
            ui.label(RichText::new(&c.author).strong())
                .on_hover_text(&c.email);
            ui.label(RichText::new(format_time(c.time)).color(theme::TEXT_DIM));
            ui.label(
                RichText::new(&c.id[..10.min(c.id.len())])
                    .monospace()
                    .color(theme::TEXT_DIM),
            );
            if ui
                .small_button("Copy")
                .on_hover_text("Copy full SHA")
                .clicked()
            {
                ui.ctx().copy_text(c.id.clone());
            }
            if c.parents > 1 {
                ui.label(
                    RichText::new("merge commit (diff vs first parent)")
                        .small()
                        .color(theme::TEXT_DIM),
                );
            }
        });
        ui.separator();

        let mut clicked = None;
        Panel::left("commit_files")
            .resizable(true)
            .default_size(260.0)
            .size_range(160.0..=500.0)
            .frame(
                egui::Frame::new()
                    .fill(theme::BG)
                    .inner_margin(egui::Margin::symmetric(0, 4)),
            )
            .show(ui, |ui| {
                ui.label(
                    RichText::new(plural(self.hist.files.len(), "changed file"))
                        .small()
                        .color(theme::TEXT_DIM),
                );
                ui.add_space(2.0);
                let row_h = 24.0;
                ui.spacing_mut().item_spacing.y = 0.0;
                ScrollArea::vertical()
                    .id_salt("commit_files_list")
                    .auto_shrink([false, false])
                    .show_rows(ui, row_h, self.hist.files.len(), |ui, range| {
                        for f in &self.hist.files[range] {
                            let sel = self.hist.selected_file.as_deref() == Some(f.path.as_str());
                            let (rect, resp) = ui.allocate_exact_size(
                                vec2(ui.available_width(), row_h),
                                Sense::click(),
                            );
                            paint_file_row(
                                &ui.painter_at(rect),
                                rect,
                                &f.path,
                                f.kind,
                                sel,
                                resp.hovered(),
                                None,
                            );
                            if resp.on_hover_text(&f.path).clicked() && !sel {
                                clicked = Some(f.path.clone());
                            }
                        }
                    });
            });
        if let Some(f) = clicked {
            self.select_commit_file(f);
        }
        egui::CentralPanel::default()
            .frame(
                egui::Frame::new()
                    .fill(theme::BG)
                    .inner_margin(egui::Margin {
                        left: 8,
                        ..Default::default()
                    }),
            )
            .show(ui, |ui| {
                draw_diff(
                    ui,
                    "commit_diff",
                    self.hist.diff.as_ref(),
                    self.hist.diff_loading,
                    "Select a file",
                    None,
                );
            });
    }
}

impl eframe::App for GitrustApp {
    fn logic(&mut self, ctx: &egui::Context, frame: &mut eframe::Frame) {
        // CPU time of the previous frame: UI + tessellation + render submit.
        if let Some(secs) = frame.info().cpu_usage {
            self.frames.frame(Duration::from_secs_f32(secs.max(0.0)));
        }
        self.handle_events();

        // Refresh when the window regains focus (the user may have edited
        // files in another app) and periodically while focused.
        let focused = ctx.input(|i| i.focused);
        if focused && !self.was_focused && !self.snap_inflight {
            self.refresh();
        }
        self.was_focused = focused;
        if focused
            && !self.snap_inflight
            && self.busy.is_none()
            && self.last_refresh.elapsed() > AUTO_REFRESH
        {
            self.refresh();
        }
        if ctx.input(|i| i.key_pressed(Key::F5) || (i.modifiers.command && i.key_pressed(Key::R))) {
            self.refresh();
        }
        if ctx.input(|i| i.modifiers.command && i.modifiers.shift && i.key_pressed(Key::G)) {
            self.open_web();
        }
        if ctx.input(|i| i.key_pressed(Key::Escape)) {
            self.popup = Popup::None;
        }
        if let Some(t) = &self.toast
            && t.at.elapsed() > Duration::from_secs(if t.error { 12 } else { 5 })
        {
            self.toast = None;
        }
        // Wake up for the periodic refresh and toast expiry even when idle.
        ctx.request_repaint_after(Duration::from_secs(1));
    }

    fn ui(&mut self, ui: &mut Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();

        Panel::top("toolbar")
            .exact_size(48.0)
            .frame(
                egui::Frame::new()
                    .fill(theme::BG)
                    .inner_margin(egui::Margin::symmetric(6, 4)),
            )
            .show(ui, |ui| self.toolbar(ui));

        Panel::bottom("status")
            .exact_size(24.0)
            .frame(
                egui::Frame::new()
                    .fill(theme::BG)
                    .inner_margin(egui::Margin::symmetric(10, 2)),
            )
            .show(ui, |ui| self.status_bar(ui));

        if self.current_repo().is_none() && !self.opening_arg {
            egui::CentralPanel::default().show(ui, |ui| self.welcome(ui));
        } else if self.snapshot.is_none() {
            // Loading shell: the same sidebar and colors as the loaded view,
            // so the first snapshot fills it in instead of repainting the
            // whole window in another layout.
            sidebar().show(ui, |_| {});
            egui::CentralPanel::default()
                .frame(egui::Frame::new().fill(theme::BG).inner_margin(8.0))
                .show(ui, |ui| {
                    ui.centered_and_justified(|ui| {
                        if let Some(e) = &self.snap_error {
                            ui.label(
                                RichText::new(format!("Could not open repository: {e}"))
                                    .color(theme::REMOVED),
                            );
                        } else if loading_shown(ui.ctx(), self.last_refresh) {
                            ui.spinner();
                        }
                    });
                });
        } else {
            sidebar().show(ui, |ui| {
                if let Some(state) = self.snapshot.as_ref().and_then(|s| s.in_progress.clone()) {
                    self.conflict_panel(ui, &state);
                }
                self.tab_bar(ui);
                match self.tab {
                    Tab::Changes => self.changes_panel(ui),
                    Tab::History => self.history_panel(ui),
                    Tab::Compare => self.compare_panel(ui),
                }
            });
            egui::CentralPanel::default()
                .frame(egui::Frame::new().fill(theme::BG).inner_margin(8.0))
                .show(ui, |ui| match self.tab {
                    Tab::Changes => self.diff_view(ui),
                    Tab::History => self.commit_view(ui),
                    Tab::Compare => self.compare_view(ui),
                });
        }

        match self.popup {
            Popup::Repos => self.repo_popup(&ctx),
            Popup::Branches => self.branch_popup(&ctx),
            Popup::None => {}
        }
        self.confirm_dialog(&ctx);
        self.rename_dialog(&ctx);
        self.clone_dialog(&ctx);
        self.accounts_window(&ctx);
        self.rewrite_window(&ctx);

        if std::mem::take(&mut self.first_layout) {
            ctx.request_discard("first layout of the repository view");
        }
    }

    fn save(&mut self, storage: &mut dyn eframe::Storage) {
        eframe::set_value(storage, STORAGE_KEY, &self.persisted);
    }

    /// eframe's default is a translucent near-black, which shows through
    /// wherever a frame has not covered the window yet (first frame, resize).
    fn clear_color(&self, _visuals: &egui::Visuals) -> [f32; 4] {
        theme::BG.to_normalized_gamma_f32()
    }
}

/// The left sidebar (Changes / History). The loading shell uses it too, so
/// its width and fill don't jump when the first snapshot arrives.
fn sidebar() -> Panel {
    Panel::left("changes")
        .resizable(true)
        .default_size(340.0)
        .size_range(220.0..=700.0)
        .frame(
            egui::Frame::new()
                .fill(theme::PANEL)
                .inner_margin(egui::Margin::symmetric(6, 0)),
        )
}

// ------------------------------------------------------------------ helpers

fn kind_color(k: ChangeKind) -> Color32 {
    match k {
        ChangeKind::Added => theme::ADDED,
        ChangeKind::Modified | ChangeKind::TypeChange => theme::MODIFIED,
        ChangeKind::Deleted => theme::REMOVED,
        ChangeKind::Renamed => theme::RENAMED,
        ChangeKind::Conflicted => theme::CONFLICT,
    }
}

/// One part of the header breadcrumb: optional small caption, the value
/// in SemiBold, and a ▾ because clicking opens a list.
fn crumb(ui: &mut Ui, caption: Option<&str>, value: &str, open: bool) -> egui::Response {
    let value = clip(value, 40);
    let font = theme::semibold(15.0);
    let cap_font = FontId::proportional(theme::SIZE_META);
    let (cap_w, val_w) = ui.fonts_mut(|f| {
        (
            caption.map_or(0.0, |c| {
                f.layout_no_wrap(c.to_owned(), cap_font.clone(), theme::TEXT_DIM)
                    .size()
                    .x
                    + 6.0
            }),
            f.layout_no_wrap(value.clone(), font.clone(), theme::TEXT)
                .size()
                .x,
        )
    });
    let w = 10.0 + cap_w + val_w + 8.0 + 10.0 + 8.0;
    let (rect, resp) = ui.allocate_exact_size(vec2(w, 32.0), Sense::click());
    let painter = ui.painter_at(rect);
    if open {
        painter.rect_filled(rect, 6.0, theme::SURFACE_HI);
    } else if resp.hovered() {
        painter.rect_filled(rect, 6.0, theme::SURFACE);
    }
    let y = rect.center().y;
    let mut x = rect.left() + 10.0;
    if let Some(c) = caption {
        painter.text(
            egui::pos2(x, y + 1.0),
            Align2::LEFT_CENTER,
            c,
            cap_font,
            theme::TEXT_DIM,
        );
        x += cap_w;
    }
    painter.text(
        egui::pos2(x, y),
        Align2::LEFT_CENTER,
        &value,
        font,
        theme::TEXT,
    );
    painter.text(
        egui::pos2(x + val_w + 10.0, y),
        Align2::LEFT_CENTER,
        "▾",
        FontId::proportional(11.0),
        theme::TEXT_DIM,
    );
    resp.on_hover_cursor(egui::CursorIcon::PointingHand)
}

fn clip(s: &str, max: usize) -> String {
    if s.chars().count() > max {
        let mut out: String = s.chars().take(max.saturating_sub(1)).collect();
        out.push('…');
        out
    } else {
        s.to_string()
    }
}

/// "2026-12-20 06:49 UTC" without pulling in a date crate.
fn format_time(t: i64) -> String {
    let days = t.div_euclid(86_400);
    let secs = t.rem_euclid(86_400);
    // Civil-from-days (Howard Hinnant).
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    format!(
        "{y:04}-{m:02}-{d:02} {:02}:{:02} UTC",
        secs / 3600,
        (secs % 3600) / 60
    )
}

/// Avoid closing a popup on the same click that opened it from the toolbar.
fn pointer_below_toolbar(ctx: &egui::Context) -> bool {
    ctx.input(|i| i.pointer.interact_pos().is_some_and(|p| p.y > 48.0))
}

/// A click in the diff gutter that changes what gets committed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Pick {
    Line(usize),
    Hunk(usize),
}

/// Tri-state checkbox: filled = all, bar = some, empty = none.
fn paint_check(painter: &egui::Painter, rect: egui::Rect, state: Check) {
    painter.rect_stroke(
        rect,
        3.0,
        Stroke::new(1.0, theme::TEXT_DIM),
        egui::StrokeKind::Inside,
    );
    match state {
        Check::All => {
            painter.rect_filled(rect.shrink(3.0), 1.5, theme::ACCENT);
        }
        Check::Partial => {
            let bar = egui::Rect::from_center_size(rect.center(), vec2(rect.width() - 6.0, 2.5));
            painter.rect_filled(bar, 1.0, theme::ACCENT);
        }
        Check::None => {}
    }
}

/// One file row, shared by the Changes list and a commit's file list so
/// both read the same: [check] kind  name  folder/.
/// Selection is a neutral fill with a light edge; amber is left to the
/// checkbox, which is about the commit.
fn paint_file_row(
    painter: &egui::Painter,
    rect: egui::Rect,
    path: &str,
    kind: ChangeKind,
    selected: bool,
    hovered: bool,
    check: Option<Check>,
) {
    if selected {
        painter.rect_filled(rect, 3.0, theme::SURFACE_HI);
        painter.rect_filled(
            egui::Rect::from_min_size(rect.min, vec2(2.0, rect.height())),
            0.0,
            theme::TEXT,
        );
    } else if hovered {
        painter.rect_filled(rect, 3.0, theme::SURFACE);
    }
    let y = rect.center().y;
    let mut x = rect.left() + 10.0;
    if let Some(state) = check {
        paint_check(
            painter,
            egui::Rect::from_center_size(egui::pos2(rect.left() + 16.0, y), vec2(14.0, 14.0)),
            state,
        );
        x = rect.left() + 32.0;
    }
    // Kind letter as its own column, next to the box, so it scans.
    painter.text(
        egui::pos2(x, y),
        Align2::LEFT_CENTER,
        kind.letter(),
        theme::mono_semibold(12.0),
        kind_color(kind),
    );
    x += 16.0;
    let (dir, file) = split_path(path);
    let name_color = if kind == ChangeKind::Deleted {
        theme::TEXT_DIM
    } else {
        theme::TEXT
    };
    let r = painter.text(
        egui::pos2(x, y),
        Align2::LEFT_CENTER,
        file,
        FontId::proportional(theme::SIZE_BODY),
        name_color,
    );
    if !dir.is_empty() {
        painter.text(
            egui::pos2(r.right() + 6.0, y),
            Align2::LEFT_CENTER,
            dir.trim_end_matches('/'),
            FontId::proportional(theme::SIZE_META),
            theme::TEXT_DIM,
        );
    }
}

/// Draws a diff. With `pick`, changed lines and hunk headers get
/// checkboxes and a click on them returns what to toggle. Clicking only
/// flips UI state; nothing is re-diffed until commit.
fn draw_diff(
    ui: &mut Ui,
    id: &str,
    diff: Option<&FileDiff>,
    loading: Option<Instant>,
    empty: &str,
    pick: Option<&Selection>,
) -> Option<Pick> {
    let loading_shown = loading.is_some_and(|t| loading_shown(ui.ctx(), t));
    let Some(diff) = diff else {
        // While a diff loads, keep the pane blank until LOADING_DELAY
        // passes rather than flashing "Loading diff…" for a frame.
        let msg = match loading {
            Some(_) if loading_shown => "Loading diff…",
            Some(_) => "",
            None => empty,
        };
        ui.centered_and_justified(|ui| {
            ui.label(RichText::new(msg).color(theme::TEXT_DIM));
        });
        return None;
    };

    // Header: folder / name, then +added −removed.
    let (dir, file) = split_path(&diff.path);
    let (added, removed) = diff.stats();
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 0.0;
        if !dir.is_empty() {
            ui.label(RichText::new(dir).color(theme::TEXT_DIM));
        }
        ui.label(RichText::new(file).font(theme::semibold(14.5)));
        ui.add_space(12.0);
        if !diff.binary {
            ui.label(RichText::new(format!("+{added}")).monospace().color(theme::ADDED));
            ui.add_space(6.0);
            ui.label(RichText::new(format!("−{removed}")).monospace().color(theme::REMOVED));
        }
        if loading_shown {
            ui.add_space(8.0);
            ui.spinner();
        }
        if pick.is_some() {
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                ui.label(
                    RichText::new("Click a line to leave it out")
                        .small()
                        .color(theme::TEXT_DIM),
                )
                .on_hover_text(
                    "The amber rail marks lines that go into the commit. Click beside a line \
                     to leave it out or put it back; click beside a hunk header for the whole hunk.",
                );
            });
        }
    });
    // Hairline seam under the header, level with the sidebar tabs' seam.
    ui.add_space(6.0);
    let y = ui.cursor().top();
    let r = ui.max_rect();
    ui.painter().line_segment(
        [
            egui::pos2(r.left() - 8.0, y),
            egui::pos2(r.right() + 8.0, y),
        ],
        Stroke::new(1.0, theme::BORDER),
    );
    ui.add_space(6.0);

    if diff.binary {
        ui.centered_and_justified(|ui| {
            ui.label(RichText::new("Binary file changed").color(theme::TEXT_DIM));
        });
        return None;
    }
    if diff.truncated {
        ui.colored_label(
            theme::MODIFIED,
            format!(
                "Diff truncated to the first {} lines.",
                git_ops::MAX_DIFF_LINES
            ),
        );
    }

    let font = FontId::monospace(theme::SIZE_CODE);
    let char_w = ui.fonts_mut(|f| f.glyph_width(&font, 'M'));
    let row_h = 18.0;
    // Checkbox column when lines can be picked.
    let cb_w = if pick.is_some() { 22.0 } else { 0.0 };
    let gutter = 92.0 + cb_w;
    let mut picked = None;
    let content_w = (gutter + diff.max_line_cols as f32 * char_w + 24.0).max(ui.available_width());

    ui.spacing_mut().item_spacing.y = 0.0;
    ScrollArea::both()
        .id_salt(id)
        .auto_shrink([false, false])
        .show_rows(ui, row_h, diff.lines.len(), |ui, range| {
            for (idx, line) in diff.lines[range.clone()].iter().enumerate() {
                let idx = idx + range.start;
                let check = pick.and_then(|sel| match line.kind {
                    LineKind::Hunk => Some(sel.hunk_state(diff, idx)),
                    _ => line.line_ref().map(|r| {
                        if sel.line_included(&diff.path, r) {
                            Check::All
                        } else {
                            Check::None
                        }
                    }),
                });
                let sense = if check.is_some() {
                    Sense::click()
                } else {
                    Sense::hover()
                };
                let (full, resp) = ui.allocate_exact_size(vec2(content_w, row_h), sense);
                let painter = ui.painter();
                let rect =
                    egui::Rect::from_min_max(egui::pos2(full.left() + cb_w, full.top()), full.max);
                // Left-out lines are drawn dimmed, with no tint.
                let dim = check == Some(Check::None) && line.kind != LineKind::Hunk;
                let (bg, edge, sign_color, sign) = match line.kind {
                    LineKind::Added if dim => (Color32::TRANSPARENT, None, theme::TEXT_DIM, "+"),
                    LineKind::Removed if dim => (Color32::TRANSPARENT, None, theme::TEXT_DIM, "−"),
                    LineKind::Added => (theme::ADDED_BG, Some(theme::ADDED), theme::ADDED, "+"),
                    LineKind::Removed => {
                        (theme::REMOVED_BG, Some(theme::REMOVED), theme::REMOVED, "−")
                    }
                    LineKind::Hunk => (theme::HUNK_BG, None, theme::RENAMED, ""),
                    LineKind::Meta => (Color32::TRANSPARENT, None, theme::TEXT_DIM, ""),
                    LineKind::Context => (Color32::TRANSPARENT, None, theme::TEXT, " "),
                };
                if bg != Color32::TRANSPARENT {
                    painter.rect_filled(rect, 0.0, bg);
                }
                // The added/removed edge is only drawn where there is no
                // commit rail beside it (history diffs).
                if let (Some(c), None) = (edge, check) {
                    painter.rect_filled(
                        egui::Rect::from_min_size(rect.min, vec2(2.0, row_h)),
                        0.0,
                        c,
                    );
                }
                // The commit rail: an amber bar beside every line that goes
                // into the commit. Consecutive picked lines join into one
                // rail; a left-out line breaks it and shows an empty slot.
                if let Some(state) = check {
                    let col = egui::Rect::from_min_size(full.min, vec2(cb_w, row_h));
                    let hovered = resp.hovered();
                    if hovered {
                        painter.rect_filled(col, 0.0, theme::SURFACE_HI);
                    }
                    if line.kind == LineKind::Hunk {
                        let cb = egui::Rect::from_center_size(col.center(), vec2(12.0, 12.0));
                        paint_check(painter, cb, state);
                    } else if state == Check::All {
                        let bar = egui::Rect::from_center_size(col.center(), vec2(4.0, row_h));
                        painter.rect_filled(bar, 0.0, theme::ACCENT);
                    } else {
                        let slot = egui::Rect::from_center_size(col.center(), vec2(8.0, 8.0));
                        painter.rect_stroke(
                            slot,
                            2.0,
                            Stroke::new(
                                1.0,
                                if hovered {
                                    theme::TEXT
                                } else {
                                    theme::TEXT_DIM
                                },
                            ),
                            egui::StrokeKind::Inside,
                        );
                    }
                    if resp.clicked() {
                        picked = Some(if line.kind == LineKind::Hunk {
                            Pick::Hunk(idx)
                        } else {
                            Pick::Line(idx)
                        });
                    }
                    resp.on_hover_cursor(egui::CursorIcon::PointingHand);
                }
                let y = rect.center().y;
                let num = |n: Option<u32>| n.map(|n| n.to_string()).unwrap_or_default();
                let small = FontId::monospace(11.5);
                painter.text(
                    egui::pos2(rect.left() + 36.0, y),
                    Align2::RIGHT_CENTER,
                    num(line.old_no),
                    small.clone(),
                    theme::TEXT_DIM,
                );
                painter.text(
                    egui::pos2(rect.left() + 74.0, y),
                    Align2::RIGHT_CENTER,
                    num(line.new_no),
                    small,
                    theme::TEXT_DIM,
                );
                // Code keeps its normal ink; the sign, edge and tint say
                // added/removed. Hunk headers and left-out lines stay dim.
                let text_color = match line.kind {
                    LineKind::Hunk => theme::RENAMED,
                    LineKind::Meta => theme::TEXT_DIM,
                    _ if dim => theme::TEXT_DIM,
                    _ => theme::TEXT,
                };
                painter.text(
                    egui::pos2(rect.left() + 80.0, y),
                    Align2::LEFT_CENTER,
                    sign,
                    font.clone(),
                    sign_color,
                );
                painter.text(
                    egui::pos2(rect.left() + gutter - cb_w, y),
                    Align2::LEFT_CENTER,
                    &line.text,
                    font.clone(),
                    text_color,
                );
            }
        });
    picked
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn time_formatting() {
        assert_eq!(format_time(0), "1970-01-01 00:00 UTC");
        assert_eq!(format_time(951_782_400), "2000-02-29 00:00 UTC");
        assert_eq!(format_time(1_766_213_371), "2025-12-20 06:49 UTC");
    }

    #[test]
    fn clip_adds_ellipsis() {
        assert_eq!(clip("hello", 10), "hello");
        assert_eq!(clip("hello world", 6), "hello…");
    }
}
