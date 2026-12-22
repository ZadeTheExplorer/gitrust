//! TUI state and behaviour. Rendering lives in `ui.rs`; this file reacts to
//! keys, mouse clicks (via hit regions recorded during rendering), worker
//! results and background tasks.

use std::path::{Path, PathBuf};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::time::{Duration, Instant};

use gitrust_core::accounts::{self, Account, AccountStatus, Provider, RemoteRepo};
use gitrust_core::branch_list::{self, BranchRow};
use gitrust_core::branch_ops::DeleteOutcome;
use gitrust_core::compare::{self, Comparison};
use gitrust_core::filter::{ChangeFilter, FilteredChanges, KindFilter, PickFilter};
use gitrust_core::git_ops::{
    self, ChangeKind, CommitInfo, FileChange, FileDiff, LineKind, Snapshot, StashInfo,
    repo_name_from_url,
};
use gitrust_core::ide;
use gitrust_core::logging;
use gitrust_core::partial::{Reload, Selection};
use gitrust_core::rebase::{Action as PlanAction, RebasePlan};
use gitrust_core::scan::scan_for_repos;
use gitrust_core::state::{AppState, NoRepoAction, RepoEntry, normalize};
use gitrust_core::sync::{AutoFetch, SyncAction};
use gitrust_core::worker::{Event, Job, Op, Worker};
use ratatui::crossterm::event::{
    KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
};
use ratatui::layout::{Position, Rect};

use crate::input::TextInput;

/// Re-snapshot the work tree this often while idle.
const AUTO_REFRESH: Duration = Duration::from_secs(4);
const DOUBLE_CLICK: Duration = Duration::from_millis(450);
const STATUS_TTL: Duration = Duration::from_secs(8);
const HISTORY_LIMIT: usize = 1_000;
const WHEEL_STEP: isize = 3;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Screen {
    Repos,
    Repo,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Tab {
    Changes,
    Branches,
    Compare,
    History,
}

impl Tab {
    pub const ALL: [Tab; 4] = [Tab::Changes, Tab::Branches, Tab::Compare, Tab::History];
    pub fn label(self) -> &'static str {
        match self {
            Tab::Changes => "Changes",
            Tab::Branches => "Branches",
            Tab::Compare => "Compare",
            Tab::History => "History",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ListId {
    Repos,
    Files,
    Branches,
    CompareFiles,
    Ahead,
    Behind,
    History,
    HistoryFiles,
    Modal,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ScrollId {
    List(ListId),
    Diff,
    CompareDiff,
    HistoryDiff,
    /// The key list in the help modal.
    Help,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Axis {
    Vertical,
    Horizontal,
}

/// A scrollbar drawn last frame: click or drag along `track` to scroll.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Bar {
    pub track: Rect,
    pub id: ScrollId,
    pub axis: Axis,
    /// Scroll offset at the far end of the track.
    pub max: usize,
}

/// The border between the file pane and the diff pane, drawn last frame.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Divider {
    /// Cells that grab the divider (the two touching borders).
    pub grip: Rect,
    /// The area being split.
    pub area: Rect,
    /// Width the left pane had.
    pub left: u16,
}

/// What a held left button is dragging.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Drag {
    Bar(Bar),
    Split(Divider),
}

/// Narrowest the file pane and the diff pane may be made.
pub const MIN_LEFT: u16 = 20;
pub const MIN_RIGHT: u16 = 30;
/// Columns one key press or wheel notch moves a split or a diff sideways.
const SPLIT_STEP: i32 = 4;
const HSCROLL_STEP: isize = 8;

/// Which History column the arrow keys move in.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HistPane {
    Commits,
    Files,
}

/// A destructive step waiting for the user's OK.
#[derive(Clone, Debug, PartialEq)]
pub enum Confirmed {
    Discard(Vec<String>),
    DropStash(usize),
    AbortOp,
    Rebase(String),
    DeleteBranch(String),
    /// The branch has commits found nowhere else; delete anyway.
    ForceDeleteBranch(String),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Side {
    Base,
    Head,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CompareView {
    Files,
    Commits,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Focus {
    None,
    Commit,
    Description,
    RepoFilter,
    /// The Changes filter bar: letters toggle chips.
    ChangeFilter,
    BranchFilter,
}

/// Everything clickable. Rendering records `(Rect, Action)` pairs and a
/// click runs the topmost action under the pointer.
/// Key / mouse handling slower than this gets a `ui key|mouse` log line.
const SLOW_INPUT: Duration = Duration::from_millis(8);

/// Variant name only: payloads can hold typed text or paths.
fn action_name(a: &Action) -> String {
    let mut s = format!("{a:?}");
    if let Some(i) = s.find(['(', ' ', '{']) {
        s.truncate(i);
    }
    s
}

#[derive(Clone, Debug, PartialEq)]
pub enum Action {
    Quit,
    Help,
    GoRepos,
    BackToRepo,
    SetTab(Tab),
    Refresh,
    Fetch,
    Pull,
    Push,
    /// The main sync button: fetch, pull if behind, push if ahead.
    Sync,
    /// The ▾ next to it: fetch / pull / push on their own.
    SyncMenu,
    /// The repo name in the header: dropdown of known repositories.
    RepoMenu,
    OpenIdeRepo,
    OpenIdeSelected,
    /// Open the repository's page on GitHub / GitLab in the browser.
    OpenWeb,
    Select(ListId, usize),
    Activate(ListId, usize),
    /// Checkbox of a Changes row (a row of the filtered list).
    ToggleFile(usize),
    ToggleAll,
    ToggleKindFilter(KindFilter),
    /// Picks that filter; choosing the active one again turns it off.
    PickFilter(PickFilter),
    ClearChangeFilter,
    FocusChangeFilter,
    /// Diff line index: move the diff cursor there.
    DiffCursor(usize),
    /// Diff line index: include/leave out that changed line.
    ToggleLine(usize),
    /// Diff line index: include/leave out the hunk containing it.
    ToggleHunk(usize),
    FocusCommit,
    FocusDescription,
    FocusRepoFilter,
    FocusBranchFilter,
    Commit,
    ToggleAmend,
    Undo,
    DiscardSelected,
    DiscardAll,
    Stash,
    OpenStashes,
    StashRestore(usize),
    StashDrop(usize),
    // Squash / reorder / edit unpushed commits
    OpenRewrite,
    RewriteSet(usize, PlanAction),
    RewriteMove(usize, bool),
    RewriteReword(usize),
    RewriteApply,
    RewriteReset,
    // Merge / rebase stopped on conflicts
    OpenConflict(usize),
    MarkResolved(usize),
    ContinueOp,
    AbortOp,
    // Repo browser
    OpenSelectedRepo,
    AddRepo,
    ScanFolder,
    CloneUrl,
    CloneFromAccount,
    RemoveRepo,
    Settings,
    // Branches
    NewBranch,
    CheckoutSelected,
    CompareSelected,
    MergeSelected,
    RebaseSelected,
    RenameSelected,
    DeleteSelected,
    // Compare
    PickSide(Side),
    SwapSides,
    SetCompareView(CompareView),
    // Modals
    ModalOk,
    ModalCancel,
    ToggleRemember,
    NoRepoLast,
    NoRepoBrowser,
    NoRepoInit,
    GhToggleProtocol,
    /// Start sign-in (GitLab asks for the server address first).
    SignIn(Provider),
    /// Sign out of the Nth account shown in Settings.
    SignOut(usize),
    /// Show repositories of the Nth account in the clone dialog.
    PickAccount(usize),
    ChooseNoRepo(NoRepoAction),
    EditEditor,
    AutoEditor,
    EditCloneRoot,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum InputKind {
    AddRepo,
    ScanFolder,
    CloneUrl,
    CloneDest { url: String },
    NewBranch,
    RenameBranch { old: String },
    Editor,
    CloneRoot,
    GitlabHost,
    Token { provider: Provider, host: String },
}

impl InputKind {
    pub fn masked(&self) -> bool {
        matches!(self, InputKind::Token { .. })
    }
}

#[derive(Clone, Debug)]
pub enum RemoteState {
    Loading,
    /// No account with a working token: offer sign-in.
    NoAccount,
    Error(String),
    Loaded(Vec<RemoteRepo>),
}

/// A sign-in in progress. `detecting`: looking for an existing login
/// (env var, gh/glab, keychain) before asking for a token.
#[derive(Clone, Debug)]
struct SignInFlow {
    provider: Provider,
    host: String,
    detecting: bool,
    from_settings: bool,
}

#[derive(Clone, Debug)]
pub enum Modal {
    Input {
        kind: InputKind,
        title: String,
        hint: String,
        input: TextInput,
    },
    NoRepo {
        cwd: PathBuf,
        last: Option<PathBuf>,
        remember: bool,
    },
    /// Clone from a signed-in GitHub/GitLab account.
    Remote {
        filter: TextInput,
        state: RemoteState,
        ssh: bool,
        accounts: Vec<Account>,
        current: usize,
    },
    BranchPicker {
        side: Side,
        filter: TextInput,
    },
    Settings {
        /// `None` while loading.
        accounts: Option<Vec<AccountStatus>>,
    },
    Confirm {
        title: String,
        lines: Vec<String>,
        ok: String,
        then: Confirmed,
    },
    Stashes,
    /// Dropdown under the sync button's ▾; `x` is the ▾'s column.
    SyncMenu {
        x: u16,
    },
    /// Dropdown under the repo name. Holds its own copy of the list so rows
    /// can't shift under the pointer while a folder import adds repos.
    RepoMenu {
        repos: Vec<RepoEntry>,
    },
    /// Squash / reorder / edit commits; state lives in `App::rewrite`.
    Rewrite,
    Help,
}

/// State of the "edit unpushed commits" modal.
#[derive(Clone, Debug, Default)]
pub struct RewriteUi {
    pub loading: bool,
    pub error: Option<String>,
    /// Plan as loaded, for Reset and to tell whether anything changed.
    pub original: Option<RebasePlan>,
    pub plan: Option<RebasePlan>,
    /// Inline editor for a commit's summary line: (row, input).
    pub reword: Option<(usize, TextInput)>,
}

impl RewriteUi {
    pub fn changed(&self) -> bool {
        match (&self.plan, &self.original) {
            (Some(p), Some(o)) => !p.is_noop(o),
            _ => false,
        }
    }
}

/// List selection plus scroll offset. `follow` asks the renderer to scroll
/// the selection into view (set on keyboard/click selection, not on wheel).
#[derive(Clone, Copy, Debug, Default)]
pub struct Sel {
    pub selected: usize,
    pub offset: usize,
    pub follow: bool,
}

impl Sel {
    pub fn set(&mut self, i: usize) {
        self.selected = i;
        self.follow = true;
    }
    pub fn clamp(&mut self, len: usize) {
        if len == 0 {
            self.selected = 0;
            self.offset = 0;
        } else if self.selected >= len {
            self.selected = len - 1;
            self.follow = true;
        }
    }
    pub fn step(&mut self, delta: isize, len: usize) {
        if len == 0 {
            return;
        }
        let i = (self.selected as isize + delta).clamp(0, len as isize - 1);
        self.set(i as usize);
    }
}

enum Bg {
    Scanned(PathBuf, Vec<PathBuf>),
}

pub struct App {
    pub state: AppState,
    /// Where the performance log goes (`None` = off); shown in Help.
    pub log_dir: Option<PathBuf>,
    state_path: Option<PathBuf>,
    pub screen: Screen,
    pub tab: Tab,
    pub modal: Option<Modal>,
    pub modal_sel: Sel,
    pub focus: Focus,
    pub quit: bool,

    // Repo browser
    pub repos_sel: Sel,
    pub repo_filter: TextInput,

    // Open repository
    pub repo: Option<PathBuf>,
    worker: Worker,
    pub snapshot: Option<Snapshot>,
    pub snapshot_error: Option<String>,
    snap_gen: u64,
    snap_inflight: bool,
    last_refresh: Instant,
    /// Files and lines picked for the next commit.
    pub sel: Selection,
    /// Arrow keys move a line cursor in the diff (for picking lines).
    pub diff_focus: bool,
    pub diff_cursor: usize,
    /// Row in the filtered Changes list (see [`App::file_rows`]).
    pub files_sel: Sel,
    pub change_filter: ChangeFilter,
    files_view: FilteredChanges,
    pub diff: Option<Result<FileDiff, String>>,
    diff_gen: u64,
    diff_for: Option<String>,
    pub diff_scroll: usize,
    pub diff_hscroll: usize,
    pub commit_msg: TextInput,
    pub commit_desc: TextInput,
    pub amend: bool,
    /// Row of [`App::branch_rows`] (headers included).
    pub branches_sel: Sel,
    pub branch_filter: TextInput,

    // Compare
    pub cmp_base: Option<String>,
    pub cmp_head: Option<String>,
    pub comparison: Option<Result<Comparison, String>>,
    pub cmp_loading: bool,
    cmp_gen: u64,
    pub cmp_view: CompareView,
    pub cmp_files_sel: Sel,
    pub ahead_sel: Sel,
    pub behind_sel: Sel,
    pub cmp_diff: Option<Result<FileDiff, String>>,
    cmp_diff_gen: u64,
    cmp_diff_for: Option<String>,
    pub cmp_diff_scroll: usize,
    pub cmp_diff_hscroll: usize,

    // History
    pub history: Option<Result<Vec<CommitInfo>, String>>,
    log_gen: u64,
    pub history_sel: Sel,
    pub hist_pane: HistPane,
    pub hist_files: Option<Result<Vec<FileChange>, String>>,
    hist_files_gen: u64,
    hist_files_for: Option<String>,
    pub hist_files_sel: Sel,
    pub hist_diff: Option<Result<FileDiff, String>>,
    hist_diff_gen: u64,
    hist_diff_for: Option<String>,
    pub hist_diff_scroll: usize,
    pub hist_diff_hscroll: usize,

    /// First row shown in the help modal (it can be taller than the screen).
    pub help_scroll: usize,

    pub busy: Option<Op>,
    pub auto_fetch: AutoFetch,
    /// Column of the sync button's ▾, for placing its dropdown.
    pub sync_menu_x: u16,
    pub progress: Option<String>,
    pub status: Option<(String, bool, Instant)>,
    /// Set by `NoRepoInit`/clone so the repo opens once the worker is done.
    open_after_add: bool,

    // Mouse
    pub hits: Vec<(Rect, Action)>,
    pub scrolls: Vec<(Rect, ScrollId)>,
    pub bars: Vec<Bar>,
    pub divider: Option<Divider>,
    pub drag: Option<Drag>,
    pub hover: Option<Position>,
    last_click: Option<(Action, Instant)>,
    /// Rows the diff view showed last frame (for page up/down).
    pub diff_height: usize,

    /// A terminal editor (vim, helix…) to run with the TUI suspended.
    pub pending_launch: Option<ide::Launch>,
    /// Opens a URL in the browser; tests swap in a recorder.
    pub open_url: fn(&str) -> Result<String, String>,

    pub rewrite: RewriteUi,
    rewrite_gen: u64,

    bg_tx: Sender<Bg>,
    bg_rx: Receiver<Bg>,
    sign_in: Option<SignInFlow>,
}

pub fn expand_tilde(s: &str) -> PathBuf {
    let s = s.trim();
    if let Some(rest) = s.strip_prefix("~")
        && (rest.is_empty() || rest.starts_with('/') || rest.starts_with('\\'))
        && let Some(home) = git_ops::home_dir()
    {
        return home.join(rest.trim_start_matches(['/', '\\']));
    }
    PathBuf::from(s)
}

pub fn display_path(p: &Path) -> String {
    if let Some(home) = git_ops::home_dir()
        && let Ok(rest) = p.strip_prefix(&home)
    {
        return format!("~/{}", rest.display());
    }
    p.display().to_string()
}

impl App {
    pub fn new(state: AppState, state_path: Option<PathBuf>) -> Self {
        let (bg_tx, bg_rx) = channel();
        Self {
            state,
            log_dir: None,
            state_path,
            screen: Screen::Repos,
            tab: Tab::Changes,
            modal: None,
            modal_sel: Sel::default(),
            focus: Focus::None,
            quit: false,
            repos_sel: Sel::default(),
            repo_filter: TextInput::default(),
            repo: None,
            worker: Worker::new(|| {}),
            snapshot: None,
            snapshot_error: None,
            snap_gen: 0,
            snap_inflight: false,
            last_refresh: Instant::now(),
            sel: Selection::default(),
            diff_focus: false,
            diff_cursor: 0,
            files_sel: Sel::default(),
            change_filter: ChangeFilter::default(),
            files_view: FilteredChanges::default(),
            diff: None,
            diff_gen: 0,
            diff_for: None,
            diff_scroll: 0,
            diff_hscroll: 0,
            commit_msg: TextInput::default(),
            commit_desc: TextInput::default(),
            amend: false,
            branches_sel: Sel::default(),
            branch_filter: TextInput::default(),
            cmp_base: None,
            cmp_head: None,
            comparison: None,
            cmp_loading: false,
            cmp_gen: 0,
            cmp_view: CompareView::Files,
            cmp_files_sel: Sel::default(),
            ahead_sel: Sel::default(),
            behind_sel: Sel::default(),
            cmp_diff: None,
            cmp_diff_gen: 0,
            cmp_diff_for: None,
            cmp_diff_scroll: 0,
            cmp_diff_hscroll: 0,
            history: None,
            log_gen: 0,
            history_sel: Sel::default(),
            hist_pane: HistPane::Commits,
            hist_files: None,
            hist_files_gen: 0,
            hist_files_for: None,
            hist_files_sel: Sel::default(),
            hist_diff: None,
            hist_diff_gen: 0,
            hist_diff_for: None,
            hist_diff_scroll: 0,
            hist_diff_hscroll: 0,
            help_scroll: 0,
            busy: None,
            auto_fetch: AutoFetch::default(),
            sync_menu_x: 0,
            progress: None,
            status: None,
            open_after_add: false,
            hits: Vec::new(),
            scrolls: Vec::new(),
            bars: Vec::new(),
            divider: None,
            drag: None,
            hover: None,
            last_click: None,
            diff_height: 20,
            pending_launch: None,
            open_url: gitrust_core::web::open_in_browser,
            rewrite: RewriteUi::default(),
            rewrite_gen: 0,
            bg_tx,
            bg_rx,
            sign_in: None,
        }
    }

    // ------------------------------------------------------------- startup

    /// Opens `target` if it is inside a repository; otherwise applies the
    /// user's "not a repo" preference (ask, repo browser, or last repo).
    pub fn start_in(&mut self, target: &Path, force_browser: bool) {
        if force_browser {
            self.screen = Screen::Repos;
            return;
        }
        if let Ok(root) = git_ops::discover(target) {
            self.open_repo(root);
            return;
        }
        let last = self.state.last_existing_repo();
        match (self.state.no_repo_action, last) {
            (NoRepoAction::LastRepo, Some(last)) => {
                self.open_repo(last);
                self.notify(
                    format!(
                        "{} is not a repository; opened your last repo",
                        display_path(target)
                    ),
                    false,
                );
            }
            (NoRepoAction::Browser, _) | (NoRepoAction::LastRepo, None) => {
                self.screen = Screen::Repos;
            }
            (NoRepoAction::Ask, last) => {
                self.screen = Screen::Repos;
                self.modal = Some(Modal::NoRepo {
                    cwd: target.to_path_buf(),
                    last,
                    remember: false,
                });
            }
        }
    }

    pub fn save_state(&mut self) {
        if let Some(p) = &self.state_path
            && let Err(e) = self.state.save(p)
        {
            self.notify(format!("Could not save settings: {e}"), true);
        }
    }

    pub fn notify(&mut self, msg: impl Into<String>, error: bool) {
        self.status = Some((msg.into(), error, Instant::now()));
    }

    // ----------------------------------------------------------- repo open

    pub fn open_repo(&mut self, path: PathBuf) {
        let root = normalize(&git_ops::discover(&path).unwrap_or(path));
        self.state.touch_repo(&root);
        self.save_state();
        self.repo = Some(root.clone());
        self.screen = Screen::Repo;
        self.tab = Tab::Changes;
        self.focus = Focus::None;
        self.snapshot = None;
        self.snapshot_error = None;
        self.sel.clear();
        self.diff_focus = false;
        self.files_sel = Sel::default();
        self.change_filter.clear();
        self.files_view.invalidate();
        self.diff = None;
        self.diff_for = None;
        self.branches_sel = Sel::default();
        self.branch_filter.clear();
        self.cmp_base = compare::default_base(&root);
        self.cmp_head = None;
        self.comparison = None;
        self.cmp_diff = None;
        self.cmp_diff_for = None;
        self.history = None;
        self.history_sel = Sel::default();
        self.hist_pane = HistPane::Commits;
        self.hist_files = None;
        self.hist_files_for = None;
        self.hist_files_sel = Sel::default();
        self.hist_diff = None;
        self.hist_diff_for = None;
        self.commit_msg.clear();
        self.commit_desc.clear();
        self.amend = false;
        self.snap_inflight = false;
        self.refresh_snapshot();
    }

    /// Opens a repo from the known list, which may have moved or been deleted.
    fn open_known_repo(&mut self, path: PathBuf) {
        if path.exists() {
            self.open_repo(path);
        } else {
            self.notify(format!("{} no longer exists", display_path(&path)), true);
        }
    }

    fn refresh_snapshot(&mut self) {
        let Some(repo) = self.repo.clone() else {
            return;
        };
        if self.snap_inflight {
            return;
        }
        self.snap_gen += 1;
        self.snap_inflight = true;
        self.last_refresh = Instant::now();
        self.worker.run(Job::Snapshot {
            generation: self.snap_gen,
            repo,
        });
    }

    /// Full refresh: snapshot plus whatever the current tab shows.
    pub fn refresh(&mut self) {
        self.refresh_snapshot();
        match self.tab {
            Tab::Compare => self.request_compare(),
            Tab::History => self.request_log(),
            _ => {}
        }
    }

    pub fn selected_file(&self) -> Option<&git_ops::FileChange> {
        let i = *self.files_view.cached().get(self.files_sel.selected)?;
        self.snapshot.as_ref()?.changes.get(i)
    }

    /// Rows of the Changes list after the filter: indices into
    /// `snapshot.changes`. Cached; cheap to call every frame.
    pub fn file_rows(&mut self) -> &[usize] {
        let changes = self
            .snapshot
            .as_ref()
            .map_or(&[][..], |s| s.changes.as_slice());
        self.files_view
            .rows(changes, &self.sel, &self.change_filter)
    }

    pub fn kind_count(&self, k: KindFilter) -> usize {
        self.files_view.count(k)
    }

    /// Re-applies the filter after the snapshot, the filter or the picks
    /// changed. Keeps the selected file selected when it still shows;
    /// otherwise the cursor stays on the same row.
    fn refilter(&mut self) {
        let before = self.selected_file().map(|f| f.path.clone());
        let rows = self.file_rows().to_vec();
        let changes = self
            .snapshot
            .as_ref()
            .map_or(&[][..], |s| s.changes.as_slice());
        if let Some(p) = before
            && let Some(row) = rows.iter().position(|&i| changes[i].path == p)
        {
            self.files_sel.set(row);
        }
        self.files_sel.clamp(rows.len());
        if self.tab == Tab::Changes && self.snapshot.is_some() {
            self.request_diff(false);
        }
    }

    fn request_diff(&mut self, force: bool) {
        let (Some(repo), Some(file)) = (
            self.repo.clone(),
            self.selected_file().map(|f| f.path.clone()),
        ) else {
            self.diff = None;
            self.diff_for = None;
            return;
        };
        if !force && self.diff_for.as_deref() == Some(file.as_str()) {
            return;
        }
        if self.diff_for.as_deref() != Some(file.as_str()) {
            self.diff_scroll = 0;
            self.diff_hscroll = 0;
            self.diff_cursor = 0;
        }
        self.diff_for = Some(file.clone());
        self.diff_gen += 1;
        self.worker.run(Job::Diff {
            generation: self.diff_gen,
            repo,
            file,
        });
    }

    pub fn request_compare(&mut self) {
        let Some(repo) = self.repo.clone() else {
            return;
        };
        let (Some(base), Some(head)) = (self.cmp_base.clone(), self.cmp_head.clone()) else {
            return;
        };
        self.cmp_gen += 1;
        self.cmp_loading = true;
        self.worker.run(Job::Compare {
            generation: self.cmp_gen,
            repo,
            base,
            head,
        });
    }

    fn selected_compare_file(&self) -> Option<&compare::FileStat> {
        match &self.comparison {
            Some(Ok(c)) => c.files.get(self.cmp_files_sel.selected),
            _ => None,
        }
    }

    fn request_compare_diff(&mut self, force: bool) {
        let Some(repo) = self.repo.clone() else {
            return;
        };
        let Some(f) = self.selected_compare_file().cloned() else {
            self.cmp_diff = None;
            self.cmp_diff_for = None;
            return;
        };
        let (Some(base), Some(head)) = (self.cmp_base.clone(), self.cmp_head.clone()) else {
            return;
        };
        let key = format!("{base}\0{head}\0{}", f.path);
        if !force && self.cmp_diff_for.as_deref() == Some(key.as_str()) {
            return;
        }
        self.cmp_diff_scroll = 0;
        self.cmp_diff_hscroll = 0;
        self.cmp_diff_for = Some(key);
        self.cmp_diff_gen += 1;
        self.worker.run(Job::CompareDiff {
            generation: self.cmp_diff_gen,
            repo,
            base,
            head,
            path: f.path,
            old_path: f.old_path,
        });
    }

    fn request_log(&mut self) {
        let Some(repo) = self.repo.clone() else {
            return;
        };
        self.log_gen += 1;
        self.worker.run(Job::History {
            generation: self.log_gen,
            repo,
            limit: HISTORY_LIMIT,
        });
    }

    pub fn selected_commit(&self) -> Option<&CommitInfo> {
        match &self.history {
            Some(Ok(h)) => h.get(self.history_sel.selected),
            _ => None,
        }
    }

    /// Loads the changed files of the selected History commit.
    fn request_hist_files(&mut self, force: bool) {
        let Some(repo) = self.repo.clone() else {
            return;
        };
        let Some(id) = self.selected_commit().map(|c| c.id.clone()) else {
            self.hist_files = None;
            self.hist_files_for = None;
            self.hist_diff = None;
            self.hist_diff_for = None;
            return;
        };
        if !force && self.hist_files_for.as_deref() == Some(id.as_str()) {
            return;
        }
        if self.hist_files_for.as_deref() != Some(id.as_str()) {
            self.hist_files = None;
            self.hist_files_sel = Sel::default();
            self.hist_diff = None;
            self.hist_diff_for = None;
        }
        self.hist_files_for = Some(id.clone());
        self.hist_files_gen += 1;
        self.worker.run(Job::CommitFiles {
            generation: self.hist_files_gen,
            repo,
            id,
        });
    }

    pub fn selected_hist_file(&self) -> Option<&FileChange> {
        match &self.hist_files {
            Some(Ok(f)) => f.get(self.hist_files_sel.selected),
            _ => None,
        }
    }

    fn request_hist_diff(&mut self, force: bool) {
        let Some(repo) = self.repo.clone() else {
            return;
        };
        let (Some(id), Some(file)) = (
            self.hist_files_for.clone(),
            self.selected_hist_file().map(|f| f.path.clone()),
        ) else {
            self.hist_diff = None;
            self.hist_diff_for = None;
            return;
        };
        let key = format!("{id}\0{file}");
        if !force && self.hist_diff_for.as_deref() == Some(key.as_str()) {
            return;
        }
        if self.hist_diff_for.as_deref() != Some(key.as_str()) {
            self.hist_diff_scroll = 0;
            self.hist_diff_hscroll = 0;
        }
        self.hist_diff_for = Some(key);
        self.hist_diff_gen += 1;
        self.worker.run(Job::CommitDiff {
            generation: self.hist_diff_gen,
            repo,
            id,
            file,
        });
    }

    /// The HEAD commit can be amended or undone: it exists, is not on the
    /// upstream yet, and no merge/rebase is in progress.
    pub fn can_rewrite_head(&self) -> bool {
        self.snapshot
            .as_ref()
            .is_some_and(|s| s.head_oid.is_some() && !s.head_pushed && s.state_note.is_none())
    }

    pub fn stashes(&self) -> Vec<StashInfo> {
        self.snapshot
            .as_ref()
            .map(|s| s.stashes.clone())
            .unwrap_or_default()
    }

    fn set_message(&mut self, message: &str) {
        let (summary, desc) = message.split_once('\n').unwrap_or((message, ""));
        self.commit_msg = TextInput::new(summary.trim().to_string());
        // The description box is one line; keep paragraphs readable.
        let desc = desc.split_whitespace().collect::<Vec<_>>().join(" ");
        self.commit_desc = TextInput::new(desc);
    }

    fn confirm(&mut self, title: &str, lines: Vec<String>, ok: &str, then: Confirmed) {
        self.modal = Some(Modal::Confirm {
            title: title.into(),
            lines,
            ok: ok.into(),
            then,
        });
    }

    fn confirm_discard(&mut self, paths: Vec<String>) {
        if paths.is_empty() {
            self.notify("No changes to discard", true);
            return;
        }
        let mut lines = vec![format!(
            "This permanently throws away your changes to {} file{}:",
            paths.len(),
            if paths.len() == 1 { "" } else { "s" }
        )];
        lines.extend(paths.iter().take(6).map(|p| format!("  {p}")));
        if paths.len() > 6 {
            lines.push(format!("  …and {} more", paths.len() - 6));
        }
        lines.push("New files are deleted. This cannot be undone.".into());
        self.confirm(
            "Discard changes?",
            lines,
            "Discard changes",
            Confirmed::Discard(paths),
        );
    }

    fn run_confirmed(&mut self, then: Confirmed) {
        let Some(repo) = self.repo.clone() else {
            return;
        };
        match then {
            Confirmed::Discard(paths) => self.run_op(Op::Discard, Job::Discard { repo, paths }),
            Confirmed::DropStash(index) => {
                self.run_op(Op::StashDrop, Job::StashDrop { repo, index })
            }
            Confirmed::AbortOp => self.run_op(Op::AbortOp, Job::AbortOp { repo }),
            Confirmed::Rebase(onto) => self.run_op(Op::Rebase, Job::Rebase { repo, onto }),
            Confirmed::DeleteBranch(name) => self.run_op(
                Op::DeleteBranch,
                Job::DeleteBranch {
                    repo,
                    name,
                    force: false,
                },
            ),
            Confirmed::ForceDeleteBranch(name) => self.run_op(
                Op::DeleteBranch,
                Job::DeleteBranch {
                    repo,
                    name,
                    force: true,
                },
            ),
        }
    }

    fn run_op(&mut self, op: Op, job: Job) {
        if let Some(b) = self.busy {
            self.notify(format!("Busy: {}…", b.label()), true);
            return;
        }
        self.busy = Some(op);
        self.progress = Some(format!("{}…", op.label()));
        self.worker.run(job);
    }

    // ------------------------------------------------------------- events

    /// A git job is running or its result is waiting to be pumped.
    pub fn jobs_active(&self) -> bool {
        self.worker.is_active()
    }

    /// Drains worker and background results. Returns true if anything changed.
    pub fn pump(&mut self) -> bool {
        let mut changed = false;
        while let Some((ev, _timing)) = self.worker.try_recv() {
            self.on_worker(ev);
            changed = true;
        }
        while let Ok(ev) = self.bg_rx.try_recv() {
            self.on_bg(ev);
            changed = true;
        }
        changed
    }

    /// Periodic work. Returns true if a redraw is needed.
    pub fn tick(&mut self) -> bool {
        let mut changed = false;
        if let Some((_, _, t)) = &self.status
            && t.elapsed() > STATUS_TTL
            && self.busy.is_none()
        {
            self.status = None;
            changed = true;
        }
        if self.screen == Screen::Repo
            && self.busy.is_none()
            && self.last_refresh.elapsed() > AUTO_REFRESH
        {
            self.refresh_snapshot();
        }
        changed
    }

    fn on_worker(&mut self, ev: Event) {
        match ev {
            Event::Snapshot { generation, result } => {
                if generation != self.snap_gen {
                    return;
                }
                self.snap_inflight = false;
                match result {
                    Ok(snap) => {
                        self.sel.retain(&snap.changes);
                        let before = self.selected_file().map(|f| f.path.clone());
                        self.files_view.invalidate();
                        // Keep the same branch selected when the list reorders.
                        let keep = self.selected_branch().map(|b| b.name);
                        let head_changed = self.cmp_head.is_none();
                        if head_changed {
                            self.cmp_head =
                                Some(snap.head_branch.clone().unwrap_or_else(|| "HEAD".into()));
                        }
                        if let Some(repo) = self.repo.clone()
                            && self.auto_fetch.on_snapshot(&repo, &snap)
                        {
                            self.worker.run(Job::AutoFetch { repo });
                        }
                        self.snapshot = Some(snap);
                        self.snapshot_error = None;
                        let rows = self.file_rows().to_vec();
                        if let (Some(p), Some(s)) = (before, &self.snapshot)
                            && let Some(row) = rows.iter().position(|&i| s.changes[i].path == p)
                        {
                            self.files_sel.set(row);
                        }
                        self.files_sel.clamp(rows.len());
                        self.reselect_branch(keep.as_deref());
                        if self.amend && !self.can_rewrite_head() {
                            self.amend = false;
                        }
                        self.request_diff(true);
                        if head_changed && self.tab == Tab::Compare {
                            self.request_compare();
                        }
                    }
                    Err(e) => self.snapshot_error = Some(e),
                }
            }
            Event::Diff { generation, result } => {
                if generation == self.diff_gen {
                    if let Ok(d) = &result {
                        if self.sel.diff_loaded(d) == Reload::Reset {
                            self.notify(
                                format!(
                                    "{} changed on disk: line picks cleared, file unchecked",
                                    d.path
                                ),
                                true,
                            );
                        }
                        self.diff_cursor = self.diff_cursor.min(d.lines.len().saturating_sub(1));
                    }
                    self.diff = Some(result);
                }
            }
            Event::Compare { generation, result } => {
                if generation != self.cmp_gen {
                    return;
                }
                self.cmp_loading = false;
                if let Ok(c) = &result {
                    self.cmp_files_sel.clamp(c.files.len());
                    self.ahead_sel.clamp(c.ahead.len());
                    self.behind_sel.clamp(c.behind.len());
                }
                self.comparison = Some(result);
                self.request_compare_diff(true);
            }
            Event::CompareDiff { generation, result } => {
                if generation == self.cmp_diff_gen {
                    self.cmp_diff = Some(result);
                }
            }
            Event::History { generation, result } => {
                if generation == self.log_gen {
                    if let Ok(l) = &result {
                        self.history_sel.clamp(l.len());
                    }
                    self.history = Some(result);
                    self.request_hist_files(false);
                }
            }
            Event::Progress(p) => self.progress = Some(p),
            Event::CommitFiles { generation, result } => {
                if generation == self.hist_files_gen {
                    if let Ok(f) = &result {
                        self.hist_files_sel.clamp(f.len());
                    }
                    self.hist_files = Some(result);
                    self.request_hist_diff(true);
                }
            }
            Event::CommitDiff { generation, result } => {
                if generation == self.hist_diff_gen {
                    self.hist_diff = Some(result);
                }
            }
            Event::Undone(result) => {
                self.busy = None;
                self.progress = None;
                match result {
                    Ok(message) => {
                        self.set_message(&message);
                        self.amend = false;
                        self.set_tab(Tab::Changes);
                        self.notify(
                            "Undid last commit. Its changes are back in your working tree.",
                            false,
                        );
                    }
                    Err(e) => self.notify(format!("Undo failed: {e}"), true),
                }
                self.snap_inflight = false;
                self.refresh();
            }
            Event::AutoFetched { repo, result } => {
                self.auto_fetch.finished(&repo);
                if self.repo.as_ref() == Some(&repo) {
                    match result {
                        Ok(_) => {
                            self.snap_inflight = false;
                            self.refresh();
                        }
                        Err(e) => self.notify(format!("Auto fetch failed: {e}"), false),
                    }
                }
            }
            Event::OpDone { op, result } => {
                self.busy = None;
                self.progress = None;
                if matches!(op, Op::Fetch | Op::Pull | Op::Sync)
                    && result.is_ok()
                    && let Some(repo) = self.repo.clone()
                {
                    self.auto_fetch.fetched_now(&repo);
                }
                match result {
                    Ok(msg) => {
                        if op == Op::Commit {
                            self.sel.clear_partials();
                            self.commit_msg.clear();
                            self.commit_desc.clear();
                            self.amend = false;
                            self.focus = Focus::None;
                        }
                        if matches!(op, Op::Checkout | Op::CreateBranch | Op::RenameBranch) {
                            self.cmp_head = None; // follow the new HEAD
                        }
                        if op == Op::RewriteCommits && matches!(self.modal, Some(Modal::Rewrite)) {
                            self.modal = None;
                            self.rewrite = RewriteUi::default();
                        }
                        self.notify(msg, false);
                    }
                    Err(e) => self.notify(format!("{} failed: {e}", op.label()), true),
                }
                self.snap_inflight = false;
                self.refresh();
            }
            Event::RepoAdded(result) => match result.map(|r| normalize(&r)) {
                Ok(root) => {
                    if std::mem::take(&mut self.open_after_add) {
                        self.open_repo(root);
                    } else {
                        let new = self.state.add_repo(&root);
                        self.save_state();
                        self.select_repo_path(&root);
                        self.notify(
                            if new {
                                format!("Added {}", display_path(&root))
                            } else {
                                format!("{} is already in the list", display_path(&root))
                            },
                            false,
                        );
                    }
                }
                Err(e) => {
                    self.open_after_add = false;
                    self.notify(format!("Not a git repository: {e}"), true);
                }
            },
            Event::RebasePlan { generation, result } => {
                if generation != self.rewrite_gen {
                    return;
                }
                self.rewrite.loading = false;
                match result {
                    Ok(plan) => {
                        self.rewrite.original = Some(plan.clone());
                        self.rewrite.plan = Some(plan);
                    }
                    Err(e) => self.rewrite.error = Some(e),
                }
            }
            Event::BranchDeleted(result) => {
                self.busy = None;
                self.progress = None;
                match result {
                    Ok(DeleteOutcome::Deleted(msg)) => self.notify(msg, false),
                    Ok(DeleteOutcome::Unmerged { name, commits }) => self.confirm(
                        "Delete unmerged branch?",
                        vec![
                            format!(
                                "{name} has {commits} commit{} that are not on the current branch or its upstream.",
                                if commits == 1 { "" } else { "s" }
                            ),
                            "Deleting it loses them.".into(),
                        ],
                        "Delete anyway",
                        Confirmed::ForceDeleteBranch(name),
                    ),
                    Err(e) => self.notify(format!("Delete failed: {e}"), true),
                }
                self.snap_inflight = false;
                self.refresh();
            }
            Event::Cloned(result) => {
                self.busy = None;
                self.progress = None;
                match result {
                    Ok(root) => {
                        self.notify(format!("Cloned into {}", display_path(&root)), false);
                        self.open_repo(root);
                    }
                    Err(e) => self.notify(format!("Clone failed: {e}"), true),
                }
            }
            Event::Accounts(list) => self.on_accounts(list),
            Event::SignedIn(result) => self.on_signed_in(result),
            Event::SignedOut(result) => match result {
                Ok(a) => {
                    self.notify(format!("Signed out of {}", a.label()), false);
                    if matches!(self.modal, Some(Modal::Settings { .. })) {
                        self.open_settings();
                    }
                }
                Err(e) => self.notify(e, true),
            },
            Event::RemoteRepos { account, result } => {
                if let Some(Modal::Remote {
                    state,
                    accounts,
                    current,
                    ..
                }) = &mut self.modal
                    && accounts.get(*current) == Some(&account)
                {
                    *state = match result {
                        Ok(repos) => RemoteState::Loaded(repos),
                        Err(e) => RemoteState::Error(e),
                    };
                    self.modal_sel = Sel::default();
                }
            }
        }
    }

    fn on_accounts(&mut self, list: Vec<AccountStatus>) {
        match &mut self.modal {
            Some(Modal::Settings { accounts }) => *accounts = Some(list),
            Some(Modal::Remote {
                state: state @ RemoteState::Loading,
                accounts,
                current,
                ..
            }) if accounts.is_empty() => {
                *accounts = list
                    .into_iter()
                    .filter(|s| s.source.is_some())
                    .map(|s| s.account)
                    .collect();
                *current = 0;
                match accounts.first() {
                    None => *state = RemoteState::NoAccount,
                    Some(a) => {
                        let account = a.clone();
                        self.worker.run(Job::RemoteRepos { account });
                    }
                }
            }
            _ => {}
        }
    }

    fn on_signed_in(&mut self, result: Result<(Account, accounts::TokenSource), String>) {
        let Some(flow) = self.sign_in.take() else {
            return;
        };
        self.progress = None;
        match result {
            Ok((account, source)) => {
                self.notify(
                    format!(
                        "Signed in to {} (token from {})",
                        account.label(),
                        source.label(account.provider)
                    ),
                    false,
                );
                if flow.from_settings {
                    self.open_settings();
                } else {
                    self.open_remote();
                }
            }
            // Nothing usable found, or the token was rejected: ask for one.
            Err(e) => {
                let note = if flow.detecting && e.starts_with("No existing") {
                    None
                } else {
                    Some(e)
                };
                self.open_token_input(flow, note);
            }
        }
    }

    fn start_sign_in(&mut self, provider: Provider, host: String, token: Option<String>) {
        let from_settings = matches!(self.modal, Some(Modal::Settings { .. }))
            || self.sign_in.as_ref().is_some_and(|f| f.from_settings);
        self.progress = Some(match token {
            None => format!("Looking for an existing {} login…", provider.label()),
            Some(_) => format!("Checking the token with {}…", provider.label()),
        });
        self.sign_in = Some(SignInFlow {
            provider,
            host: host.clone(),
            detecting: token.is_none(),
            from_settings,
        });
        self.modal = None;
        self.worker.run(Job::SignIn {
            provider,
            host,
            token,
        });
    }

    fn open_token_input(&mut self, flow: SignInFlow, error: Option<String>) {
        let p = flow.provider;
        let mut hint = match &error {
            Some(e) => format!("{e}\n\n"),
            None => String::new(),
        };
        if let Some(old) =
            accounts::signed_in(p).filter(|a| a.host != flow.host || p == Provider::GitHub)
        {
            hint.push_str(&accounts::replace_note(&old));
            hint.push_str("\n\n");
        }
        hint.push_str(&format!(
            "Create a personal access token at {} (scopes: {}). \
             gitrust checks it, then keeps it in your OS keychain only.",
            p.token_page(&flow.host),
            p.token_scopes()
        ));
        let title = match p {
            Provider::GitHub => "GitHub token".to_string(),
            Provider::GitLab => format!("GitLab token for {}", flow.host),
        };
        // Keep where we came from, so success returns there.
        self.sign_in = Some(SignInFlow {
            detecting: false,
            ..flow.clone()
        });
        self.open_input(
            InputKind::Token {
                provider: p,
                host: flow.host,
            },
            &title,
            &hint,
            String::new(),
        );
    }

    fn on_bg(&mut self, ev: Bg) {
        match ev {
            Bg::Scanned(root, found) => {
                self.busy = None;
                self.progress = None;
                let new = found.iter().filter(|p| self.state.add_repo(p)).count();
                self.save_state();
                self.notify(
                    format!(
                        "Found {} repositories under {} ({new} new)",
                        found.len(),
                        display_path(&root)
                    ),
                    false,
                );
            }
        }
    }

    // --------------------------------------------------------- repo browser

    pub fn filtered_repos(&self) -> Vec<RepoEntry> {
        let q = self.repo_filter.value.to_lowercase();
        self.state
            .sorted_repos()
            .into_iter()
            .filter(|r| {
                q.is_empty()
                    || r.name().to_lowercase().contains(&q)
                    || r.path.to_string_lossy().to_lowercase().contains(&q)
            })
            .collect()
    }

    fn select_repo_path(&mut self, p: &Path) {
        if let Some(i) = self.filtered_repos().iter().position(|r| r.path == p) {
            self.repos_sel.set(i);
        }
    }

    fn selected_repo(&self) -> Option<RepoEntry> {
        self.filtered_repos().get(self.repos_sel.selected).cloned()
    }

    fn open_input(&mut self, kind: InputKind, title: &str, hint: &str, value: String) {
        self.modal = Some(Modal::Input {
            kind,
            title: title.into(),
            hint: hint.into(),
            input: TextInput::new(value),
        });
    }

    pub fn open_remote(&mut self) {
        self.modal = Some(Modal::Remote {
            filter: TextInput::default(),
            state: RemoteState::Loading,
            ssh: false,
            accounts: Vec::new(),
            current: 0,
        });
        self.modal_sel = Sel::default();
        self.worker.run(Job::Accounts);
    }

    fn pick_account(&mut self, i: usize) {
        if let Some(Modal::Remote {
            state,
            accounts,
            current,
            ..
        }) = &mut self.modal
            && let Some(a) = accounts.get(i)
            && (i != *current || !matches!(state, RemoteState::Loading))
        {
            *current = i;
            *state = RemoteState::Loading;
            let account = a.clone();
            self.modal_sel = Sel::default();
            self.worker.run(Job::RemoteRepos { account });
        }
    }

    pub fn filtered_remote(&self) -> Vec<RemoteRepo> {
        let Some(Modal::Remote {
            filter,
            state: RemoteState::Loaded(repos),
            ..
        }) = &self.modal
        else {
            return Vec::new();
        };
        let q = filter.value.to_lowercase();
        repos
            .iter()
            .filter(|r| q.is_empty() || r.full_name.to_lowercase().contains(&q))
            .cloned()
            .collect()
    }

    fn clone_into(&mut self, url: String, dest: PathBuf) {
        if dest.join(".git").exists() {
            self.modal = None;
            self.notify(
                format!("{} already exists; opening it", display_path(&dest)),
                false,
            );
            self.open_repo(dest);
            return;
        }
        self.modal = None;
        self.run_op(Op::Clone, Job::Clone { url, dest });
    }

    fn clone_selected_remote(&mut self) {
        let ssh = matches!(self.modal, Some(Modal::Remote { ssh: true, .. }));
        let Some(r) = self.filtered_remote().get(self.modal_sel.selected).cloned() else {
            return;
        };
        let dest = self.state.clone_root().join(r.short_name());
        let url = if ssh { r.ssh_url } else { r.clone_url };
        self.clone_into(url, dest);
    }

    fn open_settings(&mut self) {
        self.modal = Some(Modal::Settings { accounts: None });
        self.worker.run(Job::Accounts);
    }

    // ------------------------------------------------------------ branches

    pub fn branch_names(&self) -> Vec<String> {
        self.snapshot
            .as_ref()
            .map(|s| s.branches.iter().map(|b| b.name.clone()).collect())
            .unwrap_or_default()
    }

    pub fn filtered_branches(&self) -> Vec<String> {
        let Some(Modal::BranchPicker { filter, .. }) = &self.modal else {
            return Vec::new();
        };
        let q = filter.value.to_lowercase();
        self.branch_names()
            .into_iter()
            .filter(|b| q.is_empty() || b.to_lowercase().contains(&q))
            .collect()
    }

    /// The Branches tab's rows: section headers and branches matching the
    /// search box.
    pub fn branch_rows(&self) -> Vec<BranchRow> {
        self.snapshot
            .as_ref()
            .map(|s| branch_list::branch_rows(&s.branches, &self.branch_filter.value))
            .unwrap_or_default()
    }

    /// Row of the named branch in [`App::branch_rows`].
    pub fn branch_row_of(&self, name: &str) -> Option<usize> {
        let snap = self.snapshot.as_ref()?;
        self.branch_rows()
            .iter()
            .position(|r| r.branch().is_some_and(|i| snap.branches[i].name == name))
    }

    /// Select `name` if it is listed, else the nearest branch row.
    fn reselect_branch(&mut self, name: Option<&str>) {
        let rows = self.branch_rows();
        let row = name
            .and_then(|n| self.branch_row_of(n))
            .or_else(|| branch_list::nearest_branch_row(&rows, self.branches_sel.selected, 1));
        match row {
            Some(r) if r != self.branches_sel.selected => self.branches_sel.set(r),
            Some(_) => {}
            None => self.branches_sel = Sel::default(),
        }
    }

    /// Move the branch selection by `delta` rows, stepping over headers.
    fn step_branch(&mut self, delta: isize) {
        let rows = self.branch_rows();
        if rows.is_empty() {
            return;
        }
        let target =
            (self.branches_sel.selected as isize + delta).clamp(0, rows.len() as isize - 1);
        if let Some(r) = branch_list::nearest_branch_row(&rows, target as usize, delta.signum()) {
            self.branches_sel.set(r);
        }
    }

    fn checkout_selected(&mut self) {
        let Some(repo) = self.repo.clone() else {
            return;
        };
        let Some(b) = self.selected_branch() else {
            return;
        };
        if b.is_head {
            self.notify(format!("Already on {}", b.name), false);
            return;
        }
        self.run_op(
            Op::Checkout,
            Job::Checkout {
                repo,
                name: b.name,
                is_remote: b.is_remote,
            },
        );
    }

    pub fn selected_branch(&self) -> Option<git_ops::BranchInfo> {
        let snap = self.snapshot.as_ref()?;
        let i = self
            .branch_rows()
            .get(self.branches_sel.selected)?
            .branch()?;
        snap.branches.get(i).cloned()
    }

    /// Branch to merge/rebase with: another branch, with a branch checked
    /// out and no merge or rebase already open.
    fn other_branch_for(&mut self, verb: &str) -> Option<(PathBuf, String, String)> {
        let repo = self.repo.clone()?;
        let b = self.selected_branch()?;
        let snap = self.snapshot.as_ref()?;
        let Some(current) = snap.head_branch.clone() else {
            self.notify(format!("Check out a branch before you {verb}"), true);
            return None;
        };
        if snap.state_note.is_some() {
            self.notify("Finish or abort the operation in progress first", true);
            return None;
        }
        if b.is_head {
            self.notify(
                format!("Pick another branch to {verb} with {current}"),
                true,
            );
            return None;
        }
        Some((repo, b.name, current))
    }

    fn merge_selected(&mut self) {
        if let Some((repo, branch, _)) = self.other_branch_for("merge") {
            self.run_op(Op::Merge, Job::Merge { repo, branch });
        }
    }

    fn rebase_selected(&mut self) {
        let Some((_, onto, current)) = self.other_branch_for("rebase") else {
            return;
        };
        let pushed = self
            .snapshot
            .as_ref()
            .is_some_and(|s| s.upstream.is_some() && s.head_pushed);
        let mut lines = vec![
            format!("Replay the commits of {current} on top of {onto}?"),
            "This rewrites those commits.".into(),
        ];
        if pushed {
            lines.push(format!(
                "{current} is already pushed, so you will have to force push afterwards."
            ));
        }
        self.confirm("Rebase branch?", lines, "Rebase", Confirmed::Rebase(onto));
    }

    fn rename_selected(&mut self) {
        let Some(b) = self.selected_branch() else {
            return;
        };
        if b.is_remote {
            self.notify("Only local branches can be renamed", true);
            return;
        }
        self.open_input(
            InputKind::RenameBranch {
                old: b.name.clone(),
            },
            &format!("Rename {}", b.name),
            "New branch name",
            b.name,
        );
    }

    fn delete_selected(&mut self) {
        let Some(b) = self.selected_branch() else {
            return;
        };
        if b.is_remote {
            self.notify("Only local branches can be deleted here", true);
            return;
        }
        if b.is_head {
            self.notify("You can't delete the branch you have checked out", true);
            return;
        }
        self.confirm(
            "Delete branch?",
            vec![
                format!("Delete the local branch {}?", b.name),
                "Its remote branch, if any, is kept.".into(),
            ],
            "Delete",
            Confirmed::DeleteBranch(b.name),
        );
    }

    fn set_tab(&mut self, tab: Tab) {
        self.tab = tab;
        self.focus = Focus::None;
        match tab {
            Tab::Compare if self.comparison.is_none() => self.request_compare(),
            Tab::History => self.request_log(),
            _ => {}
        }
    }

    // ----------------------------------------------------------------- IDE

    fn open_in_editor(&mut self, target: PathBuf, line: Option<u32>) {
        let launch = ide::plan(self.state.editor.as_deref(), &target, line);
        if launch.in_terminal {
            self.pending_launch = Some(launch);
        } else {
            match ide::spawn_detached(launch) {
                Ok(m) => self.notify(m, false),
                Err(e) => self.notify(e, true),
            }
        }
    }

    fn open_web(&mut self) {
        if self.screen != Screen::Repo {
            return;
        }
        match self
            .snapshot
            .as_ref()
            .map(|s| (s.has_remote, s.web_url.clone()))
        {
            Some((_, Some(url))) => match (self.open_url)(&url) {
                Ok(m) => self.notify(m, false),
                Err(e) => self.notify(e, true),
            },
            Some((false, None)) => self.notify("This repository has no remote", true),
            Some((true, None)) => self.notify(
                "The remote is not on a web host (local path or unknown URL)",
                true,
            ),
            None => {}
        }
    }

    fn open_ide_selected(&mut self) {
        if self.screen == Screen::Repos {
            if let Some(r) = self.selected_repo() {
                self.open_in_editor(r.path, None);
            }
            return;
        }
        let Some(repo) = self.repo.clone() else {
            return;
        };
        match self.tab {
            Tab::Changes => {
                if let Some(f) = self.selected_file().map(|f| f.path.clone()) {
                    let line = match &self.diff {
                        Some(Ok(d)) => d
                            .lines
                            .iter()
                            .find(|l| matches!(l.kind, LineKind::Added | LineKind::Removed))
                            .and_then(|l| l.new_no.or(l.old_no)),
                        _ => None,
                    };
                    let p = repo.join(&f);
                    if p.exists() {
                        return self.open_in_editor(p, line);
                    }
                }
            }
            Tab::History => {
                if let Some(f) = self.selected_hist_file().map(|f| f.path.clone()) {
                    let p = repo.join(&f);
                    if p.exists() {
                        return self.open_in_editor(p, None);
                    }
                    self.notify(format!("{f} does not exist in the working tree"), true);
                    return;
                }
            }
            Tab::Compare => {
                if let Some(f) = self.selected_compare_file().map(|f| f.path.clone()) {
                    let p = repo.join(&f);
                    if p.exists() {
                        return self.open_in_editor(p, None);
                    }
                    self.notify(format!("{f} does not exist in the working tree"), true);
                    return;
                }
            }
            _ => {}
        }
        self.open_in_editor(repo, None);
    }

    // ------------------------------------------------------------- actions

    pub fn do_action(&mut self, action: Action) {
        let _t = logging::enabled()
            .then(|| logging::span("ui", format!("action:{}", action_name(&action))))
            .flatten();
        match action {
            Action::Quit => self.quit = true,
            Action::Help => {
                self.help_scroll = 0;
                self.modal = Some(Modal::Help);
            }
            Action::GoRepos => {
                self.screen = Screen::Repos;
                self.focus = Focus::None;
                if let Some(r) = self.repo.clone() {
                    self.select_repo_path(&r);
                }
            }
            Action::BackToRepo => {
                if self.repo.is_some() {
                    self.screen = Screen::Repo;
                }
            }
            Action::SetTab(t) => self.set_tab(t),
            Action::Refresh => {
                self.snap_inflight = false;
                self.refresh();
                self.notify("Refreshed", false);
            }
            Action::Fetch | Action::Pull | Action::Push | Action::Sync => {
                let Some(repo) = self.repo.clone() else {
                    return;
                };
                let op = match action {
                    Action::Fetch => Op::Fetch,
                    Action::Pull => Op::Pull,
                    Action::Push => Op::Push,
                    // Whatever the button says right now.
                    _ => match self.snapshot.as_ref().map(SyncAction::for_snapshot) {
                        Some(a) => match a.op() {
                            Some(op) => op,
                            None => return self.notify(a.caption(), true),
                        },
                        None => return,
                    },
                };
                let job = match op {
                    Op::Fetch => Job::Fetch { repo },
                    Op::Pull => Job::Pull { repo },
                    Op::Push => Job::Push { repo },
                    _ => Job::Sync { repo },
                };
                self.run_op(op, job);
            }
            Action::SyncMenu => {
                if self.snapshot.as_ref().is_some_and(|s| s.has_remote) {
                    self.modal_sel = Sel::default();
                    self.modal = Some(Modal::SyncMenu {
                        x: self.sync_menu_x,
                    });
                }
            }
            Action::RepoMenu => {
                let repos = self.state.sorted_repos();
                let current = repos
                    .iter()
                    .position(|r| self.repo.as_deref() == Some(r.path.as_path()));
                self.modal_sel = Sel::default();
                self.modal_sel.set(current.unwrap_or(0));
                self.modal = Some(Modal::RepoMenu { repos });
            }
            Action::OpenIdeRepo => {
                let target = match self.screen {
                    Screen::Repo => self.repo.clone(),
                    Screen::Repos => self.selected_repo().map(|r| r.path),
                };
                if let Some(t) = target {
                    self.open_in_editor(t, None);
                }
            }
            Action::OpenIdeSelected => self.open_ide_selected(),
            Action::OpenWeb => self.open_web(),
            Action::Select(list, i) => self.select(list, i),
            Action::Activate(list, i) => {
                self.select(list, i);
                self.activate(list);
            }
            Action::ToggleFile(row) => {
                self.diff_focus = false;
                self.files_sel.set(row);
                if let Some(p) = self.selected_file().map(|f| f.path.clone()) {
                    self.sel.toggle_file(&p);
                }
                self.request_diff(false);
                self.refilter();
            }
            Action::ToggleAll => {
                if self.change_filter.is_active() {
                    // Only the files the filter shows.
                    let rows = self.file_rows().to_vec();
                    if let Some(s) = &self.snapshot {
                        self.sel.toggle_files(rows.iter().map(|&i| &s.changes[i]));
                    }
                } else if let Some(s) = &self.snapshot {
                    self.sel.toggle_all(&s.changes);
                }
                self.refilter();
            }
            Action::ToggleKindFilter(k) => {
                self.change_filter.toggle_kind(k);
                self.refilter();
            }
            Action::PickFilter(p) => {
                self.change_filter.picks = if self.change_filter.picks == p {
                    PickFilter::Any
                } else {
                    p
                };
                self.refilter();
            }
            Action::ClearChangeFilter => {
                self.change_filter.clear();
                self.refilter();
            }
            Action::FocusChangeFilter => self.focus = Focus::ChangeFilter,
            Action::DiffCursor(i) => {
                self.diff_focus = true;
                self.diff_cursor = i;
            }
            Action::ToggleLine(i) | Action::ToggleHunk(i) => {
                self.diff_focus = true;
                self.diff_cursor = i;
                if !self.can_pick_lines() {
                    self.notify(
                        "Lines can't be picked in this file (binary, too large or conflicted)",
                        true,
                    );
                    return;
                }
                if let Some(Ok(d)) = &self.diff {
                    if matches!(action, Action::ToggleHunk(_)) {
                        self.sel.toggle_hunk(d, i);
                    } else {
                        self.sel.toggle_line(d, i);
                    }
                }
                self.refilter();
            }
            Action::FocusCommit => self.focus = Focus::Commit,
            Action::FocusDescription => self.focus = Focus::Description,
            Action::FocusRepoFilter => self.focus = Focus::RepoFilter,
            Action::FocusBranchFilter => self.focus = Focus::BranchFilter,
            Action::Commit => self.commit(),
            Action::ToggleAmend => {
                if !self.amend && !self.can_rewrite_head() {
                    self.notify(
                        "The last commit is already pushed (or a merge is in progress); it can't be amended",
                        true,
                    );
                    return;
                }
                self.amend = !self.amend;
                if self.amend && self.commit_msg.value.trim().is_empty() {
                    let msg = self
                        .snapshot
                        .as_ref()
                        .and_then(|s| s.head_message.clone())
                        .unwrap_or_default();
                    self.set_message(&msg);
                }
            }
            Action::Undo => {
                let Some(repo) = self.repo.clone() else {
                    return;
                };
                if !self.can_rewrite_head() {
                    self.notify(
                        "Nothing to undo: the last commit is already pushed (or there is none)",
                        true,
                    );
                    return;
                }
                self.run_op(Op::Undo, Job::Undo { repo });
            }
            Action::DiscardSelected => {
                if let Some(f) = self.selected_file().map(|f| f.path.clone()) {
                    self.confirm_discard(vec![f]);
                }
            }
            Action::DiscardAll => {
                let all = self
                    .snapshot
                    .as_ref()
                    .map(|s| s.changes.iter().map(|c| c.path.clone()).collect())
                    .unwrap_or_default();
                self.confirm_discard(all);
            }
            Action::Stash => {
                let Some(repo) = self.repo.clone() else {
                    return;
                };
                if self.snapshot.as_ref().is_some_and(|s| s.changes.is_empty()) {
                    self.notify("No local changes to stash", true);
                    return;
                }
                self.run_op(Op::Stash, Job::Stash { repo });
            }
            Action::OpenRewrite => {
                let Some(repo) = self.repo.clone() else {
                    return;
                };
                self.rewrite_gen += 1;
                self.rewrite = RewriteUi {
                    loading: true,
                    ..Default::default()
                };
                self.modal = Some(Modal::Rewrite);
                self.modal_sel = Sel::default();
                self.worker.run(Job::LoadRebasePlan {
                    generation: self.rewrite_gen,
                    repo,
                });
            }
            Action::RewriteSet(i, a) => {
                self.modal_sel.set(i);
                if let Some(plan) = &mut self.rewrite.plan
                    && i < plan.items.len()
                    && plan.items[i].action != a
                {
                    match a {
                        PlanAction::Squash => plan.squash(i),
                        other => plan.items[i].action = other,
                    }
                }
            }
            Action::RewriteMove(i, up) => {
                if let Some(plan) = &mut self.rewrite.plan
                    && let Some(to) = plan.move_item(i, up)
                {
                    self.modal_sel.set(to);
                }
            }
            Action::RewriteReword(i) => {
                self.modal_sel.set(i);
                if let Some(item) = self.rewrite.plan.as_ref().and_then(|p| p.items.get(i))
                    && item.action == PlanAction::Pick
                {
                    self.rewrite.reword = Some((i, TextInput::new(item.summary().to_string())));
                } else {
                    self.notify("Only kept (pick) commits can be reworded", true);
                }
            }
            Action::RewriteApply => {
                let Some(repo) = self.repo.clone() else {
                    return;
                };
                let Some(plan) = self.rewrite.plan.clone() else {
                    return;
                };
                if !self.rewrite.changed() {
                    self.notify("Nothing changed", true);
                    return;
                }
                if let Err(e) = plan.validate() {
                    self.notify(e, true);
                    return;
                }
                self.run_op(Op::RewriteCommits, Job::RewriteCommits { repo, plan });
            }
            Action::RewriteReset => {
                self.rewrite.plan = self.rewrite.original.clone();
                self.rewrite.reword = None;
            }
            Action::OpenConflict(i) => {
                let (Some(repo), Some(f)) = (
                    self.repo.clone(),
                    self.snapshot
                        .as_ref()
                        .and_then(|s| s.in_progress.as_ref())
                        .and_then(|c| c.files.get(i))
                        .map(|f| f.path.clone()),
                ) else {
                    return;
                };
                self.open_in_editor(repo.join(f), None);
            }
            Action::MarkResolved(i) => {
                let (Some(repo), Some(path)) = (
                    self.repo.clone(),
                    self.snapshot
                        .as_ref()
                        .and_then(|s| s.in_progress.as_ref())
                        .and_then(|c| c.files.get(i))
                        .map(|f| f.path.clone()),
                ) else {
                    return;
                };
                self.run_op(Op::MarkResolved, Job::MarkResolved { repo, path });
            }
            Action::ContinueOp => {
                let Some(repo) = self.repo.clone() else {
                    return;
                };
                let Some(state) = self.snapshot.as_ref().and_then(|s| s.in_progress.clone()) else {
                    return;
                };
                if state.unresolved() > 0 {
                    self.notify(
                        {
                            let n = state.unresolved();
                            format!(
                                "{} still {} conflict markers",
                                gitrust_core::text::plural(n, "file"),
                                if n == 1 { "has" } else { "have" }
                            )
                        },
                        true,
                    );
                    return;
                }
                self.run_op(Op::ContinueOp, Job::ContinueOp { repo });
            }
            Action::AbortOp => {
                let Some(state) = self.snapshot.as_ref().and_then(|s| s.in_progress.clone()) else {
                    return;
                };
                self.confirm(
                    &format!("Abort {}?", state.op.label().to_lowercase()),
                    vec![
                        format!(
                            "This stops the {} and puts the branch back where it was.",
                            state.op.label().to_lowercase()
                        ),
                        "Conflict resolutions made so far are lost.".into(),
                    ],
                    "Abort",
                    Confirmed::AbortOp,
                );
            }
            Action::OpenStashes => {
                self.modal = Some(Modal::Stashes);
                self.modal_sel = Sel::default();
            }
            Action::StashRestore(index) => {
                let Some(repo) = self.repo.clone() else {
                    return;
                };
                self.modal = None;
                self.run_op(Op::StashPop, Job::StashPop { repo, index });
            }
            Action::StashDrop(index) => {
                let label = self
                    .stashes()
                    .into_iter()
                    .find(|s| s.index == index)
                    .map(|s| s.message)
                    .unwrap_or_default();
                self.confirm(
                    "Discard stash?",
                    vec![
                        "This permanently deletes the stashed changes:".into(),
                        format!("  stash@{{{index}}}: {label}"),
                    ],
                    "Discard stash",
                    Confirmed::DropStash(index),
                );
            }

            Action::OpenSelectedRepo => {
                if let Some(r) = self.selected_repo() {
                    self.open_known_repo(r.path);
                }
            }
            Action::AddRepo => {
                let start = std::env::current_dir()
                    .map(|p| display_path(&p))
                    .unwrap_or_default();
                self.open_input(
                    InputKind::AddRepo,
                    "Add an existing repository",
                    "Path to a folder inside a git repository (~ works)",
                    start,
                );
            }
            Action::ScanFolder => {
                let start = display_path(&self.state.clone_root());
                self.open_input(
                    InputKind::ScanFolder,
                    "Import all repositories in a folder",
                    "Searches up to 4 levels deep for git repositories",
                    start,
                );
            }
            Action::CloneUrl => self.open_input(
                InputKind::CloneUrl,
                "Clone a repository",
                "HTTPS or SSH URL (GitHub, GitLab, anything git can reach)",
                String::new(),
            ),
            Action::CloneFromAccount => self.open_remote(),
            Action::RemoveRepo => {
                if let Some(r) = self.selected_repo() {
                    self.state.remove_repo(&r.path);
                    self.save_state();
                    let n = self.filtered_repos().len();
                    self.repos_sel.clamp(n);
                    self.notify(
                        format!("Removed {} from the list (files untouched)", r.name()),
                        false,
                    );
                }
            }
            Action::Settings => self.open_settings(),
            Action::NewBranch => self.open_input(
                InputKind::NewBranch,
                "New branch",
                "Created from the current branch and checked out",
                String::new(),
            ),
            Action::CheckoutSelected => self.checkout_selected(),
            Action::MergeSelected => self.merge_selected(),
            Action::RebaseSelected => self.rebase_selected(),
            Action::RenameSelected => self.rename_selected(),
            Action::DeleteSelected => self.delete_selected(),
            Action::CompareSelected => {
                let Some(b) = self.selected_branch() else {
                    return;
                };
                let Some(snap) = &self.snapshot else { return };
                self.cmp_head = Some(b.name.clone());
                if let Some(cur) = snap.head_branch.clone()
                    && cur != b.name
                {
                    self.cmp_base = Some(cur);
                }
                self.comparison = None;
                self.set_tab(Tab::Compare);
                self.request_compare();
            }
            Action::PickSide(side) => {
                self.modal = Some(Modal::BranchPicker {
                    side,
                    filter: TextInput::default(),
                });
                let current = match side {
                    Side::Base => self.cmp_base.clone(),
                    Side::Head => self.cmp_head.clone(),
                };
                let idx = current
                    .and_then(|c| self.branch_names().iter().position(|b| *b == c))
                    .unwrap_or(0);
                self.modal_sel = Sel::default();
                self.modal_sel.set(idx);
            }
            Action::SwapSides => {
                std::mem::swap(&mut self.cmp_base, &mut self.cmp_head);
                self.request_compare();
            }
            Action::SetCompareView(v) => self.cmp_view = v,
            Action::ModalOk => self.modal_ok(),
            Action::ModalCancel => {
                if let Some(Modal::Input {
                    kind: InputKind::Token { .. } | InputKind::GitlabHost,
                    ..
                }) = &self.modal
                {
                    self.sign_in = None;
                }
                if matches!(self.modal, Some(Modal::NoRepo { .. })) {
                    self.screen = Screen::Repos;
                }
                self.modal = None;
            }
            Action::ToggleRemember => {
                if let Some(Modal::NoRepo { remember, .. }) = &mut self.modal {
                    *remember = !*remember;
                }
            }
            Action::NoRepoLast | Action::NoRepoBrowser => {
                let Some(Modal::NoRepo { last, remember, .. }) = self.modal.take() else {
                    return;
                };
                let want_last = action == Action::NoRepoLast;
                if remember {
                    self.state.no_repo_action = if want_last {
                        NoRepoAction::LastRepo
                    } else {
                        NoRepoAction::Browser
                    };
                    self.save_state();
                }
                match (want_last, last) {
                    (true, Some(l)) => self.open_repo(l),
                    _ => self.screen = Screen::Repos,
                }
            }
            Action::NoRepoInit => {
                let Some(Modal::NoRepo { cwd, .. }) = self.modal.take() else {
                    return;
                };
                self.open_after_add = true;
                self.worker.run(Job::AddRepo {
                    path: cwd,
                    init: true,
                });
            }
            Action::GhToggleProtocol => {
                if let Some(Modal::Remote { ssh, .. }) = &mut self.modal {
                    *ssh = !*ssh;
                }
            }
            Action::SignIn(Provider::GitHub) => {
                self.start_sign_in(Provider::GitHub, "github.com".into(), None)
            }
            Action::SignIn(Provider::GitLab) => {
                let from_settings = matches!(self.modal, Some(Modal::Settings { .. }));
                self.sign_in = Some(SignInFlow {
                    provider: Provider::GitLab,
                    host: String::new(),
                    detecting: false,
                    from_settings,
                });
                let mut hint = String::from(
                    "Your GitLab server's address, e.g. gitlab.example.com (gitlab.com works too). HTTPS only.",
                );
                let current = accounts::signed_in(Provider::GitLab);
                if let Some(old) = &current {
                    hint.push_str("\n\n");
                    hint.push_str(&accounts::replace_note(old));
                }
                let prefill = current.map(|a| a.host).unwrap_or_default();
                self.open_input(InputKind::GitlabHost, "Sign in to GitLab", &hint, prefill);
            }
            Action::SignOut(i) => {
                if let Some(Modal::Settings {
                    accounts: Some(list),
                }) = &self.modal
                    && let Some(s) = list.get(i)
                {
                    let account = s.account.clone();
                    self.worker.run(Job::SignOut { account });
                }
            }
            Action::PickAccount(i) => self.pick_account(i),
            Action::ChooseNoRepo(a) => {
                self.state.no_repo_action = a;
                self.save_state();
            }
            Action::EditEditor => {
                let cur = self.state.editor.clone().unwrap_or_default();
                self.open_input(
                    InputKind::Editor,
                    "Editor command",
                    "e.g. code, zed, idea, subl, nvim. Empty = auto-detect",
                    cur,
                );
            }
            Action::AutoEditor => {
                self.state.editor = None;
                self.save_state();
            }
            Action::EditCloneRoot => {
                let cur = display_path(&self.state.clone_root());
                self.open_input(
                    InputKind::CloneRoot,
                    "Clone folder",
                    "New clones go into <folder>/<repo-name>",
                    cur,
                );
            }
        }
    }

    fn select(&mut self, list: ListId, i: usize) {
        match list {
            ListId::Repos => self.repos_sel.set(i),
            ListId::Files => {
                self.files_sel.set(i);
                self.diff_focus = false;
                self.request_diff(false);
            }
            // Headers aren't selectable.
            ListId::Branches => {
                if self
                    .branch_rows()
                    .get(i)
                    .is_some_and(|r| r.branch().is_some())
                {
                    self.branches_sel.set(i)
                }
            }
            ListId::CompareFiles => {
                self.cmp_files_sel.set(i);
                self.request_compare_diff(false);
            }
            ListId::Ahead => self.ahead_sel.set(i),
            ListId::Behind => self.behind_sel.set(i),
            ListId::History => {
                self.history_sel.set(i);
                self.hist_pane = HistPane::Commits;
                self.request_hist_files(false);
            }
            ListId::HistoryFiles => {
                self.hist_files_sel.set(i);
                self.hist_pane = HistPane::Files;
                self.request_hist_diff(false);
            }
            ListId::Modal => self.modal_sel.set(i),
        }
    }

    /// Double-click / Enter on the selected row.
    fn activate(&mut self, list: ListId) {
        match list {
            ListId::Repos => self.do_action(Action::OpenSelectedRepo),
            ListId::Files | ListId::CompareFiles | ListId::HistoryFiles => self.open_ide_selected(),
            ListId::History => self.hist_pane = HistPane::Files,
            ListId::Branches => self.checkout_selected(),
            ListId::Modal if matches!(self.modal, Some(Modal::Rewrite)) => {
                self.do_action(Action::RewriteReword(self.modal_sel.selected))
            }
            ListId::Modal => self.modal_ok(),
            _ => {}
        }
    }

    fn commit(&mut self) {
        let Some(repo) = self.repo.clone() else {
            return;
        };
        let mut msg = self.commit_msg.value.trim().to_string();
        if msg.is_empty() {
            self.focus = Focus::Commit;
            self.notify("Write a commit summary first", true);
            return;
        }
        let (include, partial) = self
            .snapshot
            .as_ref()
            .map(|s| self.sel.commit_payload(&s.changes))
            .unwrap_or_default();
        if include.is_empty() && partial.is_empty() && !self.amend {
            self.notify("No files selected to commit", true);
            return;
        }
        let desc = self.commit_desc.value.trim();
        if !desc.is_empty() {
            msg.push_str("\n\n");
            msg.push_str(desc);
        }
        self.run_op(
            Op::Commit,
            Job::Commit {
                repo,
                include,
                partial,
                message: msg,
                amend: self.amend,
            },
        );
    }

    fn modal_ok(&mut self) {
        let Some(modal) = self.modal.clone() else {
            return;
        };
        let modal_before_ok = modal.clone();
        match modal {
            Modal::Input { kind, input, .. } => {
                let v = input.value.trim().to_string();
                self.modal = None;
                match kind {
                    InputKind::AddRepo => {
                        if v.is_empty() {
                            return;
                        }
                        self.worker.run(Job::AddRepo {
                            path: expand_tilde(&v),
                            init: false,
                        });
                    }
                    InputKind::ScanFolder => {
                        let root = expand_tilde(&v);
                        if !root.is_dir() {
                            self.notify(format!("{v} is not a folder"), true);
                            return;
                        }
                        self.busy = Some(Op::AddRepo);
                        self.progress = Some(format!("Scanning {}…", display_path(&root)));
                        let tx = self.bg_tx.clone();
                        std::thread::spawn(move || {
                            let found = scan_for_repos(&root, 4);
                            let _ = tx.send(Bg::Scanned(root, found));
                        });
                    }
                    InputKind::CloneUrl => {
                        if v.is_empty() {
                            return;
                        }
                        let dest = self.state.clone_root().join(repo_name_from_url(&v));
                        self.open_input(
                            InputKind::CloneDest { url: v },
                            "Clone into",
                            "Folder must not exist yet (or be empty)",
                            display_path(&dest),
                        );
                    }
                    InputKind::CloneDest { url } => {
                        if !v.is_empty() {
                            self.clone_into(url, expand_tilde(&v));
                        }
                    }
                    InputKind::NewBranch => {
                        let Some(repo) = self.repo.clone() else {
                            return;
                        };
                        if v.is_empty() {
                            return;
                        }
                        self.run_op(Op::CreateBranch, Job::CreateBranch { repo, name: v });
                    }
                    InputKind::RenameBranch { old } => {
                        let Some(repo) = self.repo.clone() else {
                            return;
                        };
                        if v.is_empty() || v == old {
                            return;
                        }
                        self.run_op(Op::RenameBranch, Job::RenameBranch { repo, old, new: v });
                    }
                    InputKind::Editor => {
                        self.state.editor = (!v.is_empty()).then_some(v);
                        self.save_state();
                        self.open_settings();
                    }
                    InputKind::CloneRoot => {
                        if !v.is_empty() {
                            self.state.clone_root = Some(expand_tilde(&v));
                            self.save_state();
                        }
                        self.open_settings();
                    }
                    InputKind::GitlabHost => match accounts::normalize_host(&v) {
                        Ok(host) => self.start_sign_in(Provider::GitLab, host, None),
                        Err(e) => {
                            self.notify(e, true);
                            self.modal = Some(modal_before_ok);
                        }
                    },
                    InputKind::Token { provider, host } => {
                        if v.is_empty() {
                            self.sign_in = None;
                            return;
                        }
                        self.start_sign_in(provider, host, Some(v));
                    }
                }
            }
            Modal::NoRepo { last, .. } => self.do_action(if last.is_some() {
                Action::NoRepoLast
            } else {
                Action::NoRepoBrowser
            }),
            Modal::Remote {
                state,
                accounts,
                current,
                ..
            } => match state {
                RemoteState::Loaded(_) => self.clone_selected_remote(),
                RemoteState::NoAccount => self.do_action(Action::SignIn(Provider::GitHub)),
                RemoteState::Error(_) => {
                    let a = &accounts[current];
                    let flow = SignInFlow {
                        provider: a.provider,
                        host: a.host.clone(),
                        detecting: false,
                        from_settings: false,
                    };
                    self.open_token_input(flow, None);
                }
                RemoteState::Loading => {}
            },
            Modal::BranchPicker { side, filter } => {
                let list = self.filtered_branches();
                let pick = list.get(self.modal_sel.selected).cloned().or_else(|| {
                    (!filter.value.trim().is_empty()).then(|| filter.value.trim().to_string())
                });
                self.modal = None;
                if let Some(b) = pick {
                    match side {
                        Side::Base => self.cmp_base = Some(b),
                        Side::Head => self.cmp_head = Some(b),
                    }
                    self.request_compare();
                }
            }
            Modal::Confirm { then, .. } => {
                self.modal = None;
                self.run_confirmed(then);
            }
            Modal::Stashes => {
                if let Some(s) = self.stashes().get(self.modal_sel.selected) {
                    self.do_action(Action::StashRestore(s.index));
                }
            }
            Modal::Rewrite => {
                // `modal_ok` took the modal; keep it open while the run is
                // queued, the OpDone handler closes it on success.
                self.modal = Some(Modal::Rewrite);
                self.do_action(Action::RewriteApply);
            }
            Modal::SyncMenu { .. } => {
                self.modal = None;
                let items = self.sync_menu_items();
                if let Some((_, action, true)) = items.get(self.modal_sel.selected).cloned() {
                    self.do_action(action);
                }
            }
            Modal::RepoMenu { repos } => {
                self.modal = None;
                // Reopening the current repo would drop its picks and draft
                // message, so that row only closes the menu.
                if let Some(r) = repos.into_iter().nth(self.modal_sel.selected)
                    && self.repo.as_deref() != Some(r.path.as_path())
                {
                    self.open_known_repo(r.path);
                }
            }
            Modal::Settings { .. } | Modal::Help => self.modal = None,
        }
    }

    /// Rows of the sync dropdown: label, action, enabled.
    pub fn sync_menu_items(&self) -> Vec<(String, Action, bool)> {
        let Some(s) = &self.snapshot else {
            return Vec::new();
        };
        let tracked = s.upstream.is_some();
        let count = |word: &str, arrow: char, n: usize| {
            if n > 0 {
                format!("{word} {arrow}{n}")
            } else {
                word.to_string()
            }
        };
        let mut items = vec![
            ("Fetch".to_string(), Action::Fetch, true),
            (count("Pull", '↓', s.behind), Action::Pull, tracked),
            (
                if tracked {
                    count("Push", '↑', s.ahead)
                } else {
                    "Publish branch".into()
                },
                Action::Push,
                s.head_branch.is_some(),
            ),
        ];
        if tracked {
            items.push(("Sync (pull, then push)".into(), Action::Sync, true));
        }
        items
    }

    // ---------------------------------------------------------------- keys

    pub fn on_paste(&mut self, s: &str) {
        if let Some((_, input)) = &mut self.rewrite.reword
            && matches!(self.modal, Some(Modal::Rewrite))
        {
            input.insert_str(&s.replace(['\r', '\n'], " "));
        } else if let Some(input) = self.modal_input() {
            input.insert_str(s);
            self.modal_sel.set(0);
        } else if self.focus == Focus::Commit {
            self.commit_msg.insert_str(s);
        } else if self.focus == Focus::Description {
            self.commit_desc.insert_str(s);
        } else if self.focus == Focus::RepoFilter {
            self.repo_filter.insert_str(s);
        } else if self.focus == Focus::BranchFilter {
            self.branch_filter.insert_str(s);
            self.reselect_branch(None);
        }
    }

    fn modal_input(&mut self) -> Option<&mut TextInput> {
        match &mut self.modal {
            Some(Modal::Input { input, .. }) => Some(input),
            Some(Modal::Remote { filter, .. }) | Some(Modal::BranchPicker { filter, .. }) => {
                Some(filter)
            }
            _ => None,
        }
    }

    fn modal_list_len(&self) -> usize {
        match &self.modal {
            Some(Modal::Remote { .. }) => self.filtered_remote().len(),
            Some(Modal::BranchPicker { .. }) => self.filtered_branches().len(),
            Some(Modal::Stashes) => self.stashes().len(),
            Some(Modal::SyncMenu { .. }) => self.sync_menu_items().len(),
            Some(Modal::RepoMenu { repos }) => repos.len(),
            Some(Modal::Rewrite) => self.rewrite.plan.as_ref().map_or(0, |p| p.items.len()),
            _ => 0,
        }
    }

    pub fn on_key(&mut self, key: KeyEvent) {
        if key.kind == KeyEventKind::Release {
            return;
        }
        // Raw input is frequent; only slow handling is worth a line (the
        // action it triggers is logged separately).
        let _t = logging::span_over("ui", "key", SLOW_INPUT);
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        if ctrl && key.code == KeyCode::Char('c') {
            self.quit = true;
            return;
        }
        if self.modal.is_some() {
            return self.on_modal_key(key);
        }
        match self.focus {
            Focus::Commit | Focus::Description => {
                let desc = self.focus == Focus::Description;
                match key.code {
                    KeyCode::Esc => self.focus = Focus::None,
                    KeyCode::Enter => self.commit(),
                    KeyCode::Tab | KeyCode::BackTab | KeyCode::Up | KeyCode::Down => {
                        self.focus = if desc {
                            Focus::Commit
                        } else {
                            Focus::Description
                        };
                    }
                    _ => {
                        if desc {
                            self.commit_desc.handle_key(key);
                        } else {
                            self.commit_msg.handle_key(key);
                        }
                    }
                }
                return;
            }
            Focus::RepoFilter => {
                let len = self.filtered_repos().len();
                match key.code {
                    KeyCode::Esc => {
                        self.repo_filter.clear();
                        self.focus = Focus::None;
                    }
                    KeyCode::Enter => self.do_action(Action::OpenSelectedRepo),
                    KeyCode::Up => self.repos_sel.step(-1, len),
                    KeyCode::Down => self.repos_sel.step(1, len),
                    _ => {
                        if self.repo_filter.handle_key(key) {
                            self.repos_sel.set(0);
                        }
                    }
                }
                return;
            }
            Focus::ChangeFilter => {
                let kind = |c: char| match c {
                    'a' => Some(KindFilter::Added),
                    'm' => Some(KindFilter::Modified),
                    'd' => Some(KindFilter::Deleted),
                    'r' => Some(KindFilter::Renamed),
                    'c' | '!' => Some(KindFilter::Conflicted),
                    _ => None,
                };
                match key.code {
                    KeyCode::Esc | KeyCode::Enter | KeyCode::Char('/') => self.focus = Focus::None,
                    KeyCode::Char('0') | KeyCode::Backspace => {
                        self.do_action(Action::ClearChangeFilter)
                    }
                    KeyCode::Char('i') => self.do_action(Action::PickFilter(PickFilter::Included)),
                    KeyCode::Char('p') => self.do_action(Action::PickFilter(PickFilter::Partly)),
                    KeyCode::Char('o') => self.do_action(Action::PickFilter(PickFilter::Excluded)),
                    KeyCode::Char(c) if kind(c).is_some() => {
                        self.do_action(Action::ToggleKindFilter(kind(c).unwrap()))
                    }
                    // Anything else (arrows, space…) works on the list as usual.
                    _ => {
                        self.focus = Focus::None;
                        return self.on_key(key);
                    }
                }
                return;
            }
            Focus::BranchFilter => {
                match key.code {
                    KeyCode::Esc => {
                        self.branch_filter.clear();
                        self.focus = Focus::None;
                        let keep = self.selected_branch().map(|b| b.name);
                        self.reselect_branch(keep.as_deref());
                    }
                    KeyCode::Enter => self.checkout_selected(),
                    KeyCode::Up => self.step_branch(-1),
                    KeyCode::Down => self.step_branch(1),
                    KeyCode::PageUp => self.step_branch(-10),
                    KeyCode::PageDown => self.step_branch(10),
                    _ => {
                        if self.branch_filter.handle_key(key) {
                            // Jump to the first match.
                            self.branches_sel = Sel::default();
                            self.reselect_branch(None);
                        }
                    }
                }
                return;
            }
            Focus::None => {}
        }

        // Global keys
        match key.code {
            KeyCode::Char('q') => return self.quit = true,
            KeyCode::Char('?') | KeyCode::F(1) => return self.do_action(Action::Help),
            KeyCode::Char(',') => return self.do_action(Action::Settings),
            KeyCode::Char('e') => return self.do_action(Action::OpenIdeSelected),
            KeyCode::Char('E') => return self.do_action(Action::OpenIdeRepo),
            KeyCode::Char('w') => return self.do_action(Action::OpenWeb),
            _ => {}
        }
        match self.screen {
            Screen::Repos => self.on_repos_key(key),
            Screen::Repo => self.on_repo_key(key),
        }
    }

    fn on_repos_key(&mut self, key: KeyEvent) {
        let len = self.filtered_repos().len();
        match key.code {
            KeyCode::Up | KeyCode::Char('k') => self.repos_sel.step(-1, len),
            KeyCode::Down | KeyCode::Char('j') => self.repos_sel.step(1, len),
            KeyCode::PageUp => self.repos_sel.step(-10, len),
            KeyCode::PageDown => self.repos_sel.step(10, len),
            KeyCode::Enter => self.do_action(Action::OpenSelectedRepo),
            KeyCode::Char('/') => self.focus = Focus::RepoFilter,
            KeyCode::Char('a') => self.do_action(Action::AddRepo),
            KeyCode::Char('s') => self.do_action(Action::ScanFolder),
            KeyCode::Char('c') => self.do_action(Action::CloneUrl),
            KeyCode::Char('g') => self.do_action(Action::CloneFromAccount),
            KeyCode::Char('d') | KeyCode::Delete => self.do_action(Action::RemoveRepo),
            KeyCode::Esc if self.repo.is_some() => self.screen = Screen::Repo,
            _ => {}
        }
    }

    fn on_repo_key(&mut self, key: KeyEvent) {
        let shift = key.modifiers.contains(KeyModifiers::SHIFT);
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        // Layout keys work in every tab, also while picking lines.
        match key.code {
            KeyCode::Left | KeyCode::Right if ctrl => {
                let d = if key.code == KeyCode::Left { -1 } else { 1 };
                return self.resize_split(d * SPLIT_STEP);
            }
            KeyCode::Char('-') => return self.resize_split(-SPLIT_STEP),
            KeyCode::Char('+' | '=') => return self.resize_split(SPLIT_STEP),
            KeyCode::Left | KeyCode::Right if shift => {
                let d = if key.code == KeyCode::Left { -1 } else { 1 };
                return self.hscroll_current(d * HSCROLL_STEP);
            }
            KeyCode::Char('<') => return self.hscroll_current(-HSCROLL_STEP),
            KeyCode::Char('>') => return self.hscroll_current(HSCROLL_STEP),
            _ => {}
        }
        if self.tab == Tab::Changes && self.diff_focus && self.on_diff_key(key) {
            return;
        }
        match key.code {
            KeyCode::Char('1') => return self.do_action(Action::SetTab(Tab::Changes)),
            KeyCode::Char('2') => return self.do_action(Action::SetTab(Tab::Branches)),
            KeyCode::Char('3') => return self.do_action(Action::SetTab(Tab::Compare)),
            KeyCode::Char('4') => return self.do_action(Action::SetTab(Tab::History)),
            KeyCode::Tab | KeyCode::BackTab => {
                let i = Tab::ALL.iter().position(|t| *t == self.tab).unwrap_or(0);
                let back = key.code == KeyCode::BackTab || shift;
                let n = Tab::ALL.len();
                return self.do_action(Action::SetTab(
                    Tab::ALL[if back { (i + n - 1) % n } else { (i + 1) % n }],
                ));
            }
            KeyCode::Char('r') | KeyCode::F(5) => return self.do_action(Action::Refresh),
            KeyCode::Char('f') => return self.do_action(Action::Fetch),
            KeyCode::Char('p') => return self.do_action(Action::Pull),
            KeyCode::Char('P') => return self.do_action(Action::Push),
            KeyCode::Char('y') => return self.do_action(Action::Sync),
            KeyCode::Char('Y') => return self.do_action(Action::SyncMenu),
            KeyCode::Char('o') => return self.do_action(Action::RepoMenu),
            KeyCode::Char('b') | KeyCode::Esc => return self.do_action(Action::GoRepos),
            KeyCode::Char('u') => return self.do_action(Action::Undo),
            KeyCode::Char('S') => return self.do_action(Action::Stash),
            KeyCode::Char('z') => return self.do_action(Action::OpenStashes),
            KeyCode::F(6) => return self.do_action(Action::ContinueOp),
            KeyCode::F(7) => return self.do_action(Action::AbortOp),
            _ => {}
        }
        let page = self.diff_height.max(1) as isize;
        match self.tab {
            Tab::Changes => {
                let len = self.file_rows().len();
                match key.code {
                    KeyCode::Up | KeyCode::Char('k') => {
                        self.files_sel.step(-1, len);
                        self.request_diff(false);
                    }
                    KeyCode::Down | KeyCode::Char('j') => {
                        self.files_sel.step(1, len);
                        self.request_diff(false);
                    }
                    KeyCode::Char(' ') => {
                        self.do_action(Action::ToggleFile(self.files_sel.selected))
                    }
                    KeyCode::Right | KeyCode::Char('l') => self.focus_diff(),
                    KeyCode::Char('a') => self.do_action(Action::ToggleAll),
                    KeyCode::Char('A') => self.do_action(Action::ToggleAmend),
                    KeyCode::Char('/') => self.do_action(Action::FocusChangeFilter),
                    KeyCode::Char('c') => self.focus = Focus::Commit,
                    KeyCode::Char('d') => self.focus = Focus::Description,
                    KeyCode::Char('x') | KeyCode::Delete => self.do_action(Action::DiscardSelected),
                    KeyCode::Char('X') => self.do_action(Action::DiscardAll),
                    KeyCode::Enter => self.open_ide_selected(),
                    KeyCode::PageDown | KeyCode::Char('J') => self.scroll(ScrollId::Diff, page),
                    KeyCode::PageUp | KeyCode::Char('K') => self.scroll(ScrollId::Diff, -page),
                    _ => {}
                }
            }
            Tab::Branches => match key.code {
                KeyCode::Up | KeyCode::Char('k') => self.step_branch(-1),
                KeyCode::Down | KeyCode::Char('j') => self.step_branch(1),
                KeyCode::PageUp => self.step_branch(-10),
                KeyCode::PageDown => self.step_branch(10),
                KeyCode::Char('/') => self.focus = Focus::BranchFilter,
                KeyCode::Enter => self.checkout_selected(),
                KeyCode::Char('n') => self.do_action(Action::NewBranch),
                KeyCode::Char('c') => self.do_action(Action::CompareSelected),
                KeyCode::Char('m') => self.do_action(Action::MergeSelected),
                KeyCode::Char('R') => self.do_action(Action::RebaseSelected),
                KeyCode::F(2) => self.do_action(Action::RenameSelected),
                KeyCode::Char('D') | KeyCode::Delete => self.do_action(Action::DeleteSelected),
                _ => {}
            },
            Tab::Compare => match key.code {
                KeyCode::Char('s') => self.do_action(Action::SwapSides),
                KeyCode::Char('v') => {
                    self.cmp_view = match self.cmp_view {
                        CompareView::Files => CompareView::Commits,
                        CompareView::Commits => CompareView::Files,
                    }
                }
                KeyCode::Char('B') => self.do_action(Action::PickSide(Side::Base)),
                KeyCode::Char('H') | KeyCode::Char('C') => {
                    self.do_action(Action::PickSide(Side::Head))
                }
                KeyCode::Up | KeyCode::Char('k') | KeyCode::Down | KeyCode::Char('j') => {
                    let d = if matches!(key.code, KeyCode::Up | KeyCode::Char('k')) {
                        -1
                    } else {
                        1
                    };
                    match (&self.comparison, self.cmp_view) {
                        (Some(Ok(c)), CompareView::Files) => {
                            let n = c.files.len();
                            self.cmp_files_sel.step(d, n);
                            self.request_compare_diff(false);
                        }
                        (Some(Ok(c)), CompareView::Commits) => {
                            let n = c.ahead.len();
                            self.ahead_sel.step(d, n);
                        }
                        _ => {}
                    }
                }
                KeyCode::Enter => self.open_ide_selected(),
                KeyCode::PageDown | KeyCode::Char('J') => self.scroll(ScrollId::CompareDiff, page),
                KeyCode::PageUp | KeyCode::Char('K') => self.scroll(ScrollId::CompareDiff, -page),
                _ => {}
            },
            Tab::History => {
                let len = match &self.history {
                    Some(Ok(h)) => h.len(),
                    _ => 0,
                };
                let nfiles = match &self.hist_files {
                    Some(Ok(f)) => f.len(),
                    _ => 0,
                };
                let step = |app: &mut App, d: isize| match app.hist_pane {
                    HistPane::Commits => {
                        app.history_sel.step(d, len);
                        app.request_hist_files(false);
                    }
                    HistPane::Files => {
                        app.hist_files_sel.step(d, nfiles);
                        app.request_hist_diff(false);
                    }
                };
                match key.code {
                    KeyCode::Up | KeyCode::Char('k') => step(self, -1),
                    KeyCode::Down | KeyCode::Char('j') => step(self, 1),
                    KeyCode::Home => step(self, -(len.max(nfiles) as isize)),
                    KeyCode::End => step(self, len.max(nfiles) as isize),
                    KeyCode::Char('i') => self.do_action(Action::OpenRewrite),
                    KeyCode::Left | KeyCode::Char('h') => self.hist_pane = HistPane::Commits,
                    KeyCode::Right | KeyCode::Char('l') => self.hist_pane = HistPane::Files,
                    KeyCode::Enter => match self.hist_pane {
                        HistPane::Commits => self.hist_pane = HistPane::Files,
                        HistPane::Files => self.open_ide_selected(),
                    },
                    KeyCode::PageDown | KeyCode::Char('J') => {
                        self.scroll(ScrollId::HistoryDiff, page)
                    }
                    KeyCode::PageUp | KeyCode::Char('K') => {
                        self.scroll(ScrollId::HistoryDiff, -page)
                    }
                    _ => {}
                }
            }
        }
    }

    /// Whether lines of the shown diff can be picked.
    pub fn can_pick_lines(&self) -> bool {
        let Some(Ok(d)) = &self.diff else {
            return false;
        };
        d.lines_selectable()
            && self
                .selected_file()
                .is_some_and(|f| f.path == d.path && f.kind != ChangeKind::Conflicted)
    }

    fn focus_diff(&mut self) {
        let Some(Ok(d)) = &self.diff else { return };
        if d.lines.is_empty() {
            return;
        }
        self.diff_focus = true;
        // Start on the first change at or below the top of the view.
        let from = self.diff_scroll.min(d.lines.len() - 1);
        if self.diff_cursor < self.diff_scroll
            || self.diff_cursor >= self.diff_scroll + self.diff_height.max(1)
        {
            self.diff_cursor = (from..d.lines.len())
                .find(|&i| d.lines[i].line_ref().is_some())
                .unwrap_or(from);
        }
        self.follow_cursor();
    }

    /// Scrolls the diff so the cursor row is visible.
    fn follow_cursor(&mut self) {
        let h = self.diff_height.max(1);
        if self.diff_cursor < self.diff_scroll {
            self.diff_scroll = self.diff_cursor;
        } else if self.diff_cursor >= self.diff_scroll + h {
            self.diff_scroll = self.diff_cursor + 1 - h;
        }
    }

    /// Keys while the diff has the line cursor. Returns true if handled.
    fn on_diff_key(&mut self, key: KeyEvent) -> bool {
        let Some(Ok(d)) = &self.diff else {
            self.diff_focus = false;
            return false;
        };
        let n = d.lines.len();
        let page = self.diff_height.max(1);
        let cur = self.diff_cursor.min(n.saturating_sub(1));
        let hunk = |fwd: bool| -> Option<usize> {
            if fwd {
                (cur + 1..n).find(|&i| d.lines[i].kind == LineKind::Hunk)
            } else {
                (0..cur).rev().find(|&i| d.lines[i].kind == LineKind::Hunk)
            }
        };
        let (next_hunk, prev_hunk) = match key.code {
            KeyCode::Char(']' | '}') => (hunk(true), None),
            KeyCode::Char('[' | '{') => (None, hunk(false)),
            _ => (None, None),
        };
        let line_no = d.lines.get(cur).and_then(|l| l.new_no.or(l.old_no));
        let target = match key.code {
            KeyCode::Esc | KeyCode::Left | KeyCode::Char('h') => {
                self.diff_focus = false;
                return true;
            }
            KeyCode::Up | KeyCode::Char('k') => Some(cur.saturating_sub(1)),
            KeyCode::Down | KeyCode::Char('j') => Some((cur + 1).min(n.saturating_sub(1))),
            KeyCode::PageUp | KeyCode::Char('K') => Some(cur.saturating_sub(page)),
            KeyCode::PageDown | KeyCode::Char('J') => Some((cur + page).min(n.saturating_sub(1))),
            KeyCode::Home | KeyCode::Char('g') => Some(0),
            KeyCode::End | KeyCode::Char('G') => Some(n.saturating_sub(1)),
            KeyCode::Char(']' | '}') => next_hunk,
            KeyCode::Char('[' | '{') => prev_hunk,
            KeyCode::Char(' ') => {
                self.do_action(Action::ToggleLine(cur));
                // Step on, so space can sweep through a block of lines.
                Some((cur + 1).min(n.saturating_sub(1)))
            }
            KeyCode::Char('a') => {
                self.do_action(Action::ToggleHunk(cur));
                return true;
            }
            KeyCode::Enter => {
                let line = line_no;
                if let (Some(repo), Some(f)) = (self.repo.clone(), self.diff_for.clone()) {
                    self.open_in_editor(repo.join(f), line);
                }
                return true;
            }
            _ => return false,
        };
        if let Some(t) = target {
            self.diff_cursor = t;
            self.follow_cursor();
        }
        true
    }

    fn on_modal_key(&mut self, key: KeyEvent) {
        if matches!(self.modal, Some(Modal::Help)) {
            // Arrows and paging scroll the list; any other key closes it.
            match key.code {
                KeyCode::Up | KeyCode::Char('k') => self.scroll(ScrollId::Help, -1),
                KeyCode::Down | KeyCode::Char('j') => self.scroll(ScrollId::Help, 1),
                KeyCode::PageUp => self.scroll(ScrollId::Help, -10),
                KeyCode::PageDown | KeyCode::Char(' ') => self.scroll(ScrollId::Help, 10),
                _ => self.modal = None,
            }
            return;
        }
        let len = self.modal_list_len();
        if matches!(self.modal, Some(Modal::Rewrite)) {
            return self.on_rewrite_key(key, len);
        }
        if matches!(self.modal, Some(Modal::Stashes))
            && matches!(key.code, KeyCode::Char('d') | KeyCode::Delete)
        {
            if let Some(s) = self.stashes().get(self.modal_sel.selected) {
                self.do_action(Action::StashDrop(s.index));
            }
            return;
        }
        match key.code {
            KeyCode::Esc => return self.do_action(Action::ModalCancel),
            KeyCode::Enter => return self.modal_ok(),
            KeyCode::Up => return self.modal_sel.step(-1, len),
            KeyCode::Down => return self.modal_sel.step(1, len),
            KeyCode::PageUp => return self.modal_sel.step(-10, len),
            KeyCode::PageDown => return self.modal_sel.step(10, len),
            KeyCode::Tab if matches!(self.modal, Some(Modal::Remote { .. })) => {
                return self.do_action(Action::GhToggleProtocol);
            }
            KeyCode::BackTab => {
                if let Some(Modal::Remote {
                    accounts, current, ..
                }) = &self.modal
                    && accounts.len() > 1
                {
                    let next = (current + 1) % accounts.len();
                    return self.pick_account(next);
                }
            }
            _ => {}
        }
        if let Some(Modal::NoRepo { .. }) = &self.modal {
            match key.code {
                KeyCode::Char('l') => self.do_action(Action::NoRepoLast),
                KeyCode::Char('b') => self.do_action(Action::NoRepoBrowser),
                KeyCode::Char('i') => self.do_action(Action::NoRepoInit),
                KeyCode::Char(' ') => self.do_action(Action::ToggleRemember),
                _ => {}
            }
            return;
        }
        if let Some(input) = self.modal_input()
            && input.handle_key(key)
            && len > 0
        {
            self.modal_sel = Sel::default();
            self.modal_sel.follow = true;
        }
    }

    fn on_rewrite_key(&mut self, key: KeyEvent, len: usize) {
        if let Some((row, input)) = &mut self.rewrite.reword {
            match key.code {
                KeyCode::Esc => self.rewrite.reword = None,
                KeyCode::Enter => {
                    let (row, summary) = (*row, input.value.trim().to_string());
                    self.rewrite.reword = None;
                    if summary.is_empty() {
                        self.notify("The summary cannot be empty", true);
                    } else if let Some(item) = self
                        .rewrite
                        .plan
                        .as_mut()
                        .and_then(|p| p.items.get_mut(row))
                    {
                        // Replace the first line, keep the body.
                        let body = item.message.split_once('\n').map(|(_, b)| b).unwrap_or("");
                        item.message = if body.trim().is_empty() {
                            format!("{summary}\n")
                        } else {
                            format!("{summary}\n{body}")
                        };
                    }
                }
                _ => {
                    input.handle_key(key);
                }
            }
            return;
        }
        let i = self.modal_sel.selected;
        let shift = key.modifiers.contains(KeyModifiers::SHIFT);
        match key.code {
            KeyCode::Esc => self.do_action(Action::ModalCancel),
            KeyCode::Enter => self.do_action(Action::RewriteApply),
            KeyCode::Up if shift => self.do_action(Action::RewriteMove(i, true)),
            KeyCode::Down if shift => self.do_action(Action::RewriteMove(i, false)),
            KeyCode::Char('K') => self.do_action(Action::RewriteMove(i, true)),
            KeyCode::Char('J') => self.do_action(Action::RewriteMove(i, false)),
            KeyCode::Up | KeyCode::Char('k') => self.modal_sel.step(-1, len),
            KeyCode::Down | KeyCode::Char('j') => self.modal_sel.step(1, len),
            KeyCode::Char('p') => self.do_action(Action::RewriteSet(i, PlanAction::Pick)),
            KeyCode::Char('s') => self.do_action(Action::RewriteSet(i, PlanAction::Squash)),
            KeyCode::Char('d') | KeyCode::Delete => {
                self.do_action(Action::RewriteSet(i, PlanAction::Drop))
            }
            KeyCode::Char('r') | KeyCode::Char('e') => self.do_action(Action::RewriteReword(i)),
            KeyCode::Char('R') => self.do_action(Action::RewriteReset),
            _ => {}
        }
    }

    // --------------------------------------------------------------- mouse

    pub fn hit_at(&self, pos: Position) -> Option<Action> {
        self.hits
            .iter()
            .rev()
            .find(|(r, _)| r.contains(pos))
            .map(|(_, a)| a.clone())
    }

    pub fn on_mouse(&mut self, ev: MouseEvent) {
        let _t = logging::span_over("ui", "mouse", SLOW_INPUT);
        let pos = Position::new(ev.column, ev.row);
        match ev.kind {
            MouseEventKind::Drag(MouseButton::Left) if self.drag.is_some() => {
                self.hover = Some(pos);
                match self.drag {
                    Some(Drag::Bar(bar)) => self.drag_bar(bar, pos),
                    Some(Drag::Split(div)) => self.drag_split(div, pos),
                    None => {}
                }
            }
            MouseEventKind::Up(_) => {
                if matches!(self.drag.take(), Some(Drag::Split(_))) {
                    self.save_state();
                }
            }
            MouseEventKind::Moved | MouseEventKind::Drag(_) => self.hover = Some(pos),
            MouseEventKind::Down(MouseButton::Left) => {
                self.hover = Some(pos);
                // Scrollbars and the pane divider sit on borders, above
                // any click target.
                if let Some(bar) = self.bars.iter().rev().find(|b| b.track.contains(pos)) {
                    let bar = *bar;
                    self.drag = Some(Drag::Bar(bar));
                    self.drag_bar(bar, pos);
                    return;
                }
                if let Some(div) = self.divider.filter(|d| d.grip.contains(pos)) {
                    self.drag = Some(Drag::Split(div));
                    return;
                }
                let Some(action) = self.hit_at(pos) else {
                    // Clicking empty space drops text focus.
                    self.focus = Focus::None;
                    return;
                };
                let now = Instant::now();
                let double = matches!(&self.last_click, Some((a, t)) if *a == action && now.duration_since(*t) < DOUBLE_CLICK);
                self.last_click = Some((action.clone(), now));
                if !matches!(
                    action,
                    Action::FocusCommit
                        | Action::FocusDescription
                        | Action::FocusRepoFilter
                        | Action::FocusBranchFilter
                        | Action::Commit
                        | Action::ToggleAmend
                ) {
                    self.focus = Focus::None;
                }
                match (double, &action) {
                    (true, Action::Select(list, i)) => {
                        self.last_click = None;
                        self.do_action(Action::Activate(*list, *i));
                    }
                    _ => self.do_action(action),
                }
            }
            MouseEventKind::ScrollDown
            | MouseEventKind::ScrollUp
            | MouseEventKind::ScrollLeft
            | MouseEventKind::ScrollRight => {
                let Some(id) = self
                    .scrolls
                    .iter()
                    .rev()
                    .find(|(r, _)| r.contains(pos))
                    .map(|(_, id)| *id)
                else {
                    return;
                };
                let back = matches!(
                    ev.kind,
                    MouseEventKind::ScrollUp | MouseEventKind::ScrollLeft
                );
                // Shift+wheel or a sideways wheel/touchpad swipe pans a diff.
                let sideways = matches!(
                    ev.kind,
                    MouseEventKind::ScrollLeft | MouseEventKind::ScrollRight
                ) || ev.modifiers.contains(KeyModifiers::SHIFT);
                if sideways {
                    self.hscroll(id, if back { -HSCROLL_STEP } else { HSCROLL_STEP });
                } else {
                    self.scroll(id, if back { -WHEEL_STEP } else { WHEEL_STEP });
                }
            }
            _ => {}
        }
    }

    /// Moves a scroll offset to where `pos` falls along the bar's track.
    fn drag_bar(&mut self, bar: Bar, pos: Position) {
        let (p, start, len) = match bar.axis {
            Axis::Vertical => (pos.y, bar.track.y, bar.track.height),
            Axis::Horizontal => (pos.x, bar.track.x, bar.track.width),
        };
        let span = len.saturating_sub(1).max(1) as usize;
        let rel = (p.saturating_sub(start) as usize).min(span);
        let value = (rel * bar.max + span / 2) / span;
        match bar.axis {
            Axis::Vertical => self.set_scroll(bar.id, value),
            Axis::Horizontal => {
                if let Some(h) = self.hscroll_mut(bar.id) {
                    *h = value;
                }
            }
        }
    }

    fn drag_split(&mut self, div: Divider, pos: Position) {
        // The grip is the left pane's right border, so the pointer sits on
        // the last column of the left pane.
        let want = pos.x.saturating_sub(div.area.x) + 1;
        self.set_split(div.area.width, want);
    }

    /// Clamps and stores the file pane width for an area `total` wide.
    fn set_split(&mut self, total: u16, want: u16) {
        let max = total.saturating_sub(MIN_RIGHT).max(MIN_LEFT);
        self.state.tui_split = Some(want.clamp(MIN_LEFT, max));
    }

    fn resize_split(&mut self, delta: i32) {
        let Some(div) = self.divider else { return };
        // Several presses can land before the next frame redraws the
        // divider, so build on the stored width when there is one.
        let cur = self.state.tui_split.unwrap_or(div.left);
        let want = (cur as i32 + delta).max(0) as u16;
        self.set_split(div.area.width, want);
        self.save_state();
    }

    fn hscroll_mut(&mut self, id: ScrollId) -> Option<&mut usize> {
        match id {
            ScrollId::Diff => Some(&mut self.diff_hscroll),
            ScrollId::CompareDiff => Some(&mut self.cmp_diff_hscroll),
            ScrollId::HistoryDiff => Some(&mut self.hist_diff_hscroll),
            ScrollId::List(_) | ScrollId::Help => None,
        }
    }

    /// Pans a diff sideways. The view clamps the right end each frame,
    /// since only it knows how wide the code column is.
    pub fn hscroll(&mut self, id: ScrollId, delta: isize) {
        let widest = match id {
            ScrollId::Diff => &self.diff,
            ScrollId::CompareDiff => &self.cmp_diff,
            ScrollId::HistoryDiff => &self.hist_diff,
            ScrollId::List(_) | ScrollId::Help => return,
        };
        let widest = match widest {
            Some(Ok(d)) => d.max_line_len,
            _ => 0,
        };
        if let Some(h) = self.hscroll_mut(id) {
            *h = (*h as isize + delta).clamp(0, widest as isize) as usize;
        }
    }

    /// Pans the diff of the tab on screen.
    fn hscroll_current(&mut self, delta: isize) {
        let id = match self.tab {
            Tab::Changes => ScrollId::Diff,
            Tab::Compare => ScrollId::CompareDiff,
            Tab::History => ScrollId::HistoryDiff,
            Tab::Branches => return,
        };
        self.hscroll(id, delta);
    }

    /// Sets a vertical scroll offset outright (scrollbar drags).
    fn set_scroll(&mut self, id: ScrollId, value: usize) {
        let cur = match id {
            ScrollId::Diff => self.diff_scroll,
            ScrollId::CompareDiff => self.cmp_diff_scroll,
            ScrollId::HistoryDiff => self.hist_diff_scroll,
            ScrollId::List(list) => self.list_sel(list).offset,
            ScrollId::Help => self.help_scroll,
        };
        self.scroll(id, value as isize - cur as isize);
    }

    fn list_sel(&self, list: ListId) -> &Sel {
        match list {
            ListId::Repos => &self.repos_sel,
            ListId::Files => &self.files_sel,
            ListId::Branches => &self.branches_sel,
            ListId::CompareFiles => &self.cmp_files_sel,
            ListId::Ahead => &self.ahead_sel,
            ListId::Behind => &self.behind_sel,
            ListId::History => &self.history_sel,
            ListId::HistoryFiles => &self.hist_files_sel,
            ListId::Modal => &self.modal_sel,
        }
    }

    pub fn scroll(&mut self, id: ScrollId, delta: isize) {
        let apply = |v: &mut usize, max: usize| {
            *v = (*v as isize + delta).clamp(0, max as isize) as usize;
        };
        match id {
            ScrollId::Diff => {
                let n = match &self.diff {
                    Some(Ok(d)) => d.lines.len(),
                    _ => 0,
                };
                apply(&mut self.diff_scroll, n.saturating_sub(1));
            }
            ScrollId::CompareDiff => {
                let n = match &self.cmp_diff {
                    Some(Ok(d)) => d.lines.len(),
                    _ => 0,
                };
                apply(&mut self.cmp_diff_scroll, n.saturating_sub(1));
            }
            ScrollId::HistoryDiff => {
                let n = match &self.hist_diff {
                    Some(Ok(d)) => d.lines.len(),
                    _ => 0,
                };
                apply(&mut self.hist_diff_scroll, n.saturating_sub(1));
            }
            // The view clamps the far end; it knows the list's length.
            ScrollId::Help => apply(&mut self.help_scroll, 200),
            ScrollId::List(list) => {
                let (sel, len) = match list {
                    ListId::Repos => (&mut self.repos_sel, self.state.repos.len()),
                    ListId::Files => (&mut self.files_sel, self.files_view.cached().len()),
                    ListId::Branches => {
                        let n = self.branch_rows().len();
                        (&mut self.branches_sel, n)
                    }
                    ListId::CompareFiles | ListId::Ahead | ListId::Behind => {
                        let (f, a, b) = match &self.comparison {
                            Some(Ok(c)) => (c.files.len(), c.ahead.len(), c.behind.len()),
                            _ => (0, 0, 0),
                        };
                        match list {
                            ListId::CompareFiles => (&mut self.cmp_files_sel, f),
                            ListId::Ahead => (&mut self.ahead_sel, a),
                            _ => (&mut self.behind_sel, b),
                        }
                    }
                    ListId::History => (
                        &mut self.history_sel,
                        match &self.history {
                            Some(Ok(h)) => h.len(),
                            _ => 0,
                        },
                    ),
                    ListId::HistoryFiles => (
                        &mut self.hist_files_sel,
                        match &self.hist_files {
                            Some(Ok(f)) => f.len(),
                            _ => 0,
                        },
                    ),
                    ListId::Modal => {
                        let n = self.modal_list_len();
                        (&mut self.modal_sel, n)
                    }
                };
                sel.follow = false;
                apply(&mut sel.offset, len.saturating_sub(1));
            }
        }
    }
}
