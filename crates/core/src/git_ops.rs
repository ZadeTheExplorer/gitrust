//! All git work lives here. Every function opens the repository itself, so
//! it can run on any background thread (git2 handles are not `Sync`).

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Instant;

use crate::partial::PartialFile;
use git2::{
    BranchType, CredentialType, Delta, DiffOptions, ErrorClass, ErrorCode, FetchOptions,
    PushOptions, RemoteCallbacks, Repository, Status, StatusOptions,
};

pub type Result<T> = std::result::Result<T, String>;

pub(crate) fn err<E: std::fmt::Display>(e: E) -> String {
    e.to_string()
}

// ---------------------------------------------------------------------------
// Data handed to the UI
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ChangeKind {
    Added,
    Modified,
    Deleted,
    Renamed,
    TypeChange,
    Conflicted,
}

impl ChangeKind {
    pub fn letter(self) -> &'static str {
        match self {
            ChangeKind::Added => "A",
            ChangeKind::Modified => "M",
            ChangeKind::Deleted => "D",
            ChangeKind::Renamed => "R",
            ChangeKind::TypeChange => "T",
            ChangeKind::Conflicted => "!",
        }
    }
}

#[derive(Clone, Debug)]
pub struct FileChange {
    pub path: String,
    pub kind: ChangeKind,
}

#[derive(Clone, Debug)]
pub struct BranchInfo {
    pub name: String,
    pub is_head: bool,
    pub is_remote: bool,
    pub upstream: Option<String>,
    /// Time of the branch's tip commit, seconds since the Unix epoch.
    pub commit_time: Option<i64>,
    /// When the branch was last checked out (HEAD reflog); local only.
    pub last_checkout: Option<i64>,
    /// 0 = the most recently checked-out branch, 1 = the one before, …
    /// Orders Recent even when checkouts share a second.
    pub checkout_rank: Option<usize>,
}

#[derive(Clone, Debug, Default)]
pub struct Snapshot {
    /// Current branch name, or `None` when HEAD is detached / unborn.
    pub head_branch: Option<String>,
    pub head_desc: String,
    pub upstream: Option<String>,
    pub ahead: usize,
    pub behind: usize,
    pub state_note: Option<String>,
    pub changes: Vec<FileChange>,
    pub branches: Vec<BranchInfo>,
    pub has_remote: bool,
    /// Browser page of the repository on its host (GitHub, GitLab, …),
    /// from the upstream remote, else `origin`, else the first remote.
    pub web_url: Option<String>,
    /// HEAD commit id, used to tell when history needs reloading.
    pub head_oid: Option<String>,
    /// HEAD commit is already on its upstream (undo/amend would rewrite shared history).
    pub head_pushed: bool,
    /// Full message of the HEAD commit (for amend / undo prefill).
    pub head_message: Option<String>,
    pub stashes: Vec<StashInfo>,
    /// A merge / rebase / cherry-pick / revert that stopped half-way.
    pub in_progress: Option<crate::conflicts::ConflictState>,
    /// Commits on HEAD that the push remote doesn't have yet.
    pub unpushed: Box<Unpushed>,
}

/// Commits on HEAD that the remote doesn't have yet: not on the upstream
/// branch, or for a branch with no upstream, on no branch of the push remote
/// (the upstream's remote, else `origin`, else the first remote). See
/// `unpushed_commits` for how it stays cheap.
///
/// Computed with every snapshot so it follows pushes and fetches without a
/// history reload. The walk stops after [`MAX_UNPUSHED`] commits.
#[derive(Clone, Debug, Default)]
pub struct Unpushed {
    pub ids: std::collections::HashSet<String>,
    /// Remote the commits are compared against; `None` when the repo has no
    /// remote, in which case nothing is marked.
    pub remote: Option<String>,
    /// The walk stopped at [`MAX_UNPUSHED`]; older commits may be unpushed too.
    pub capped: bool,
    /// Time the walk took, for the perf notes in PRs.
    pub micros: u128,
}

impl Unpushed {
    pub fn contains(&self, id: &str) -> bool {
        self.ids.contains(id)
    }
}

/// Cap on the unpushed walk. Matches the history list length, so a branch
/// that was never pushed (or a remote that was never fetched) costs at most
/// one history page.
pub const MAX_UNPUSHED: usize = 1_000;

#[derive(Clone, Debug)]
pub struct StashInfo {
    pub index: usize,
    pub message: String,
}

#[derive(Clone, Debug)]
pub struct CommitInfo {
    pub id: String,
    pub summary: String,
    pub message: String,
    pub author: String,
    pub email: String,
    /// Seconds since the Unix epoch.
    pub time: i64,
    pub parents: usize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LineKind {
    Context,
    Added,
    Removed,
    Hunk,
    Meta,
}

#[derive(Clone, Debug)]
pub struct DiffLine {
    pub kind: LineKind,
    pub old_no: Option<u32>,
    pub new_no: Option<u32>,
    pub text: String,
}

#[derive(Clone, Debug, Default)]
pub struct FileDiff {
    pub path: String,
    pub lines: Vec<DiffLine>,
    pub binary: bool,
    pub truncated: bool,
    /// Longest line in chars, so the view can size horizontal scrolling.
    pub max_line_len: usize,
    /// Widest line in columns when a tab counts as [`TAB_WIDTH`]. Views
    /// that draw tabs as spaces size horizontal scrolling with this.
    pub max_line_cols: usize,
    /// Set for work-tree diffs whose lines can be picked for a commit
    /// (see [`crate::partial`]); `None` for history/compare diffs.
    pub fingerprint: Option<String>,
}

impl FileDiff {
    /// (added, removed) line counts, for the "+12 −3" summary in both UIs.
    pub fn stats(&self) -> (usize, usize) {
        self.lines.iter().fold((0, 0), |(a, r), l| match l.kind {
            LineKind::Added => (a + 1, r),
            LineKind::Removed => (a, r + 1),
            _ => (a, r),
        })
    }
}

/// Hard cap on diff lines kept in memory; beyond this the diff is truncated.
pub const MAX_DIFF_LINES: usize = 50_000;

/// Columns a tab takes in [`FileDiff::max_line_cols`] (egui's default).
pub const TAB_WIDTH: usize = 4;

/// Width of `s` in columns, with each tab as [`TAB_WIDTH`].
pub fn line_cols(s: &str) -> usize {
    s.chars()
        .map(|c| if c == '\t' { TAB_WIDTH } else { 1 })
        .sum()
}

// ---------------------------------------------------------------------------
// Repository discovery / snapshot
// ---------------------------------------------------------------------------

/// Validates a folder and returns the repository work-tree root.
pub fn discover(path: &Path) -> Result<PathBuf> {
    let repo = Repository::discover(path).map_err(err)?;
    repo.workdir()
        .map(Path::to_path_buf)
        .ok_or_else(|| "Bare repositories are not supported".to_string())
}

pub fn init(path: &Path) -> Result<PathBuf> {
    let repo = Repository::init(path).map_err(err)?;
    repo.workdir()
        .map(Path::to_path_buf)
        .ok_or_else(|| "Bare repositories are not supported".to_string())
}

fn status_kind(s: Status) -> Option<ChangeKind> {
    if s.is_conflicted() {
        Some(ChangeKind::Conflicted)
    } else if s.intersects(Status::WT_NEW | Status::INDEX_NEW) {
        // Staged-new then deleted in the work tree means nothing to commit.
        if s.contains(Status::WT_DELETED) {
            None
        } else {
            Some(ChangeKind::Added)
        }
    } else if s.intersects(Status::WT_DELETED | Status::INDEX_DELETED) {
        Some(ChangeKind::Deleted)
    } else if s.intersects(Status::WT_RENAMED | Status::INDEX_RENAMED) {
        Some(ChangeKind::Renamed)
    } else if s.intersects(Status::WT_TYPECHANGE | Status::INDEX_TYPECHANGE) {
        Some(ChangeKind::TypeChange)
    } else if s.intersects(Status::WT_MODIFIED | Status::INDEX_MODIFIED) {
        Some(ChangeKind::Modified)
    } else {
        None
    }
}

pub fn snapshot(path: &Path) -> Result<Snapshot> {
    let mut repo = Repository::open(path).map_err(err)?;
    let mut snap = Snapshot::default();

    if let Ok(commit) = repo.head().and_then(|h| h.peel_to_commit()) {
        snap.head_oid = Some(commit.id().to_string());
        snap.head_message = commit.message().ok().map(str::to_string);
    }

    // --- HEAD / upstream -------------------------------------------------
    match repo.head() {
        Ok(head) => {
            if head.is_branch() {
                let name = head.shorthand().unwrap_or("HEAD").to_string();
                snap.head_desc = name.clone();
                if let Ok(branch) = repo.find_branch(&name, BranchType::Local)
                    && let Ok(up) = branch.upstream()
                {
                    snap.upstream = up.name().ok().map(str::to_string);
                    if let (Some(l), Some(u)) = (branch.get().target(), up.get().target())
                        && let Ok((a, b)) = repo.graph_ahead_behind(l, u)
                    {
                        snap.ahead = a;
                        snap.behind = b;
                        snap.head_pushed =
                            l == u || repo.graph_descendant_of(u, l).unwrap_or(false);
                    }
                }
                snap.head_branch = Some(name);
            } else {
                let id = head.target().map(|o| o.to_string()).unwrap_or_default();
                snap.head_desc = format!("detached @ {}", &id[..id.len().min(8)]);
            }
        }
        Err(e) if e.code() == ErrorCode::UnbornBranch => {
            // Fresh repo with no commits yet.
            let name = repo
                .find_reference("HEAD")
                .ok()
                .and_then(|r| r.symbolic_target().ok().flatten().map(str::to_string))
                .map(|t| t.trim_start_matches("refs/heads/").to_string())
                .unwrap_or_else(|| "main".to_string());
            snap.head_desc = name.clone();
            snap.head_branch = Some(name);
        }
        Err(e) => return Err(err(e)),
    }

    snap.in_progress = crate::conflicts::conflict_state_of(&repo);
    snap.state_note = match repo.state() {
        git2::RepositoryState::Clean => None,
        _ if snap.in_progress.is_some() => snap
            .in_progress
            .as_ref()
            .map(|c| format!("{} in progress", c.op.label())),
        other => Some(format!("Repository state: {other:?}")),
    };

    snap.has_remote = repo.remotes().map(|r| !r.is_empty()).unwrap_or(false);
    if snap.has_remote {
        snap.unpushed = Box::new(unpushed_commits(
            &repo,
            snap.upstream.as_deref(),
            MAX_UNPUSHED,
        ));
        snap.web_url = crate::web::repo_web_url(&repo, snap.head_branch.as_deref());
    }

    let mut stashes = Vec::new();
    let _ = repo.stash_foreach(|index, message, _oid| {
        stashes.push(StashInfo {
            index,
            message: message.to_string(),
        });
        true
    });
    snap.stashes = stashes;

    // --- working tree status --------------------------------------------
    let mut opts = StatusOptions::new();
    opts.include_untracked(true)
        .recurse_untracked_dirs(true)
        .include_ignored(false)
        .exclude_submodules(true)
        .renames_head_to_index(false);
    let statuses = repo.statuses(Some(&mut opts)).map_err(err)?;
    snap.changes.reserve(statuses.len());
    for entry in statuses.iter() {
        let Some(kind) = status_kind(entry.status()) else {
            continue;
        };
        let Ok(path) = entry.path() else { continue };
        snap.changes.push(FileChange {
            path: path.to_string(),
            kind,
        });
    }
    snap.changes.sort_by(|a, b| a.path.cmp(&b.path));

    // --- branches ---------------------------------------------------------
    let checkouts = crate::branch_list::last_checkouts(&repo);
    for (ty, is_remote) in [(BranchType::Local, false), (BranchType::Remote, true)] {
        let Ok(iter) = repo.branches(Some(ty)) else {
            continue;
        };
        for (branch, _) in iter.flatten() {
            let Some(name) = branch.name().ok().map(str::to_string) else {
                continue;
            };
            if is_remote && name.ends_with("/HEAD") {
                continue;
            }
            let upstream = if is_remote {
                None
            } else {
                branch
                    .upstream()
                    .ok()
                    .and_then(|u| u.name().ok().map(str::to_string))
            };
            let commit_time = branch
                .get()
                .target()
                .and_then(|oid| crate::branch_list::commit_time(&repo, oid));
            let (last_checkout, checkout_rank) = match checkouts.get(&name) {
                Some(&(t, rank)) if !is_remote => (Some(t), Some(rank)),
                _ => (None, None),
            };
            snap.branches.push(BranchInfo {
                is_head: branch.is_head(),
                name,
                is_remote,
                upstream,
                commit_time,
                last_checkout,
                checkout_rank,
            });
        }
    }

    Ok(snap)
}

/// See [`Unpushed`]. `upstream` is the branch's upstream shorthand
/// (`origin/main`).
///
/// libgit2's revwalk gets slow when it has to hide many old tips (it walks
/// back to the oldest one), so the remote's branches are not all hidden:
/// - With an upstream, only the upstream is hidden. That is also what Push
///   sends, so the marks agree with the ↑N count.
/// - Without one (a new branch), the remote's default branch is hidden
///   first. If commits remain, remote branches whose tip is newer than the
///   oldest remaining commit (minus a day for clock skew) are hidden too;
///   an older tip can't contain them. That covers a branch started from
///   someone else's pushed branch without walking the whole history.
fn unpushed_commits(repo: &Repository, upstream: Option<&str>, cap: usize) -> Unpushed {
    let started = Instant::now();
    let mut out = Unpushed {
        remote: pick_remote(repo).ok(),
        ..Unpushed::default()
    };
    let Some(remote) = out.remote.clone() else {
        return out;
    };
    let Ok(head) = repo.head().and_then(|h| h.peel_to_commit()) else {
        return out; // unborn
    };
    let tip = |name: &str| {
        repo.find_reference(name)
            .and_then(|r| r.resolve())
            .ok()
            .and_then(|r| r.target())
    };
    let mut hide = Vec::new();
    if let Some(up) = upstream {
        hide.extend(tip(&format!("refs/remotes/{up}")));
    } else {
        hide.extend(tip(&format!("refs/remotes/{remote}/HEAD")));
    }
    let (mut ids, mut capped, oldest) = walk_hiding(repo, head.id(), &hide, cap);
    if upstream.is_none() && !ids.is_empty() {
        let prefix = format!("refs/remotes/{remote}/");
        let floor = oldest - 86_400;
        let before = hide.len();
        if let Ok(refs) = repo.references_glob(&format!("{prefix}*")) {
            let mut times = TIP_TIMES.lock().unwrap_or_else(|e| e.into_inner());
            if times.len() > 100_000 {
                times.clear();
            }
            for r in refs.flatten() {
                let Some(id) = r.target() else { continue }; // symbolic (HEAD)
                // A commit's time never changes, so this cache is always valid.
                let t = match times.get(&id) {
                    Some(t) => *t,
                    None => {
                        let Ok(c) = r.peel_to_commit() else { continue };
                        times.insert(id, c.time().seconds());
                        c.time().seconds()
                    }
                };
                if t >= floor && !hide.contains(&id) {
                    hide.push(id);
                }
            }
        }
        if hide.len() > before {
            (ids, capped, _) = walk_hiding(repo, head.id(), &hide, cap);
        }
    }
    out.ids = ids.iter().map(|o| o.to_string()).collect();
    out.capped = capped;
    out.micros = started.elapsed().as_micros();
    out
}

/// Commit time of remote branch tips, so a new branch in a repo with
/// thousands of remote branches doesn't re-read every tip on each snapshot.
static TIP_TIMES: std::sync::LazyLock<std::sync::Mutex<std::collections::HashMap<git2::Oid, i64>>> =
    std::sync::LazyLock::new(Default::default);

/// Commits reachable from `head` but not from `hide`, at most `cap`.
/// Returns them, whether the cap was hit, and the oldest commit time seen.
fn walk_hiding(
    repo: &Repository,
    head: git2::Oid,
    hide: &[git2::Oid],
    cap: usize,
) -> (Vec<git2::Oid>, bool, i64) {
    let mut ids = Vec::new();
    let mut oldest = i64::MAX;
    let Ok(mut walk) = repo.revwalk() else {
        return (ids, false, oldest);
    };
    if walk.push(head).is_err() {
        return (ids, false, oldest);
    }
    for h in hide {
        let _ = walk.hide(*h);
    }
    for oid in walk {
        let Ok(oid) = oid else { break };
        if ids.len() == cap {
            return (ids, true, oldest);
        }
        if let Ok(c) = repo.find_commit(oid) {
            oldest = oldest.min(c.time().seconds());
        }
        ids.push(oid);
    }
    (ids, false, oldest)
}

// ---------------------------------------------------------------------------
// Diff
// ---------------------------------------------------------------------------

/// HEAD → working tree diff of one file. Line picking (see
/// [`crate::partial`]) relies on the view and the commit using these exact
/// options, so both go through here.
pub(crate) fn workdir_diff<'r>(repo: &'r Repository, file: &str) -> Result<git2::Diff<'r>> {
    let head_tree = match repo.head() {
        Ok(h) => Some(h.peel_to_tree().map_err(err)?),
        Err(_) => None,
    };
    let mut opts = DiffOptions::new();
    opts.pathspec(file)
        .map_err(err)?
        .disable_pathspec_match(true)
        .include_untracked(true)
        .recurse_untracked_dirs(true)
        .show_untracked_content(true)
        .context_lines(3);
    repo.diff_tree_to_workdir_with_index(head_tree.as_ref(), Some(&mut opts))
        .map_err(err)
}

/// Diff of one file: HEAD → working tree (what the commit would contain).
pub fn file_diff(repo_path: &Path, file: &str) -> Result<FileDiff> {
    let repo = Repository::open(repo_path).map_err(err)?;
    let diff = workdir_diff(&repo, file)?;
    let mut out = render_diff(&diff, file)?;
    // Conflicted files have entries in stages 1-3 of the index.
    let conflicted = repo
        .index()
        .is_ok_and(|i| (1..=3).any(|stage| i.get_path(Path::new(file), stage).is_some()));
    let has_changes = out.lines.iter().any(|l| l.line_ref().is_some());
    if !out.binary && !out.truncated && !conflicted && has_changes {
        out.fingerprint = Some(crate::partial::fingerprint(&repo, file));
    }
    Ok(out)
}

pub(crate) fn render_diff(diff: &git2::Diff, file: &str) -> Result<FileDiff> {
    let mut out = FileDiff {
        path: file.to_string(),
        ..Default::default()
    };
    for delta in diff.deltas() {
        if delta.flags().is_binary() {
            out.binary = true;
        }
    }
    if out.binary {
        return Ok(out);
    }

    let mut truncated = false;
    let res = diff.print(git2::DiffFormat::Patch, |delta, _hunk, line| {
        if delta.flags().is_binary() {
            out.binary = true;
            return true;
        }
        if out.lines.len() >= MAX_DIFF_LINES {
            truncated = true;
            return false; // stop iteration
        }
        let kind = match line.origin() {
            ' ' => LineKind::Context,
            '+' => LineKind::Added,
            '-' => LineKind::Removed,
            'H' => LineKind::Hunk,
            'F' => return true,  // file header: we show our own
            _ => LineKind::Meta, // "\ No newline at end of file", etc.
        };
        let mut text = String::from_utf8_lossy(line.content()).into_owned();
        while text.ends_with('\n') || text.ends_with('\r') {
            text.pop();
        }
        // Tabs render poorly in egui labels and terminals; expand them.
        if text.contains('\t') {
            text = text.replace('\t', "    ");
        }
        out.lines.push(DiffLine {
            kind,
            old_no: line.old_lineno(),
            new_no: line.new_lineno(),
            text,
        });
        true
    });
    // Aborting the callback surfaces as a "user" error; that's expected.
    if let Err(e) = res
        && !truncated
        && e.code() != ErrorCode::User
    {
        return Err(err(e));
    }
    out.truncated = truncated;
    out.max_line_len = out
        .lines
        .iter()
        .map(|l| l.text.chars().count())
        .max()
        .unwrap_or(0);
    out.max_line_cols = out
        .lines
        .iter()
        .map(|l| line_cols(&l.text))
        .max()
        .unwrap_or(0);

    if out.lines.is_empty() && !out.binary {
        let delta_status = diff.deltas().next().map(|d| d.status());
        let note = match delta_status {
            Some(Delta::Added) | Some(Delta::Untracked) => "Empty new file",
            Some(Delta::Deleted) => "Empty file deleted",
            None => "No changes",
            _ => "Mode or metadata change only",
        };
        out.lines.push(DiffLine {
            kind: LineKind::Meta,
            old_no: None,
            new_no: None,
            text: note.to_string(),
        });
    }
    Ok(out)
}

// ---------------------------------------------------------------------------
// Commit
// ---------------------------------------------------------------------------

/// Commits exactly `include` (paths relative to the work tree).
///
/// Like the checkbox model in popular GUI clients: included files are staged
/// from the work tree, every other path is reset to HEAD in the index, then
/// the index is committed.
pub fn commit(repo_path: &Path, include: &[String], message: &str, amend: bool) -> Result<String> {
    commit_partial(repo_path, include, &[], message, amend)
}

/// Like [`commit`], plus files of which only some lines are included.
/// Only those files are re-diffed; whole files are staged as before.
pub fn commit_partial(
    repo_path: &Path,
    include: &[String],
    partial: &[PartialFile],
    message: &str,
    amend: bool,
) -> Result<String> {
    if message.trim().is_empty() {
        return Err("Commit message is empty".into());
    }
    if include.is_empty() && partial.is_empty() && !amend {
        return Err("No files selected".into());
    }
    let repo = Repository::open(repo_path).map_err(err)?;
    let workdir = repo.workdir().ok_or("bare repository")?.to_path_buf();
    let head_commit = repo.head().ok().and_then(|h| h.peel_to_commit().ok());

    // Build partial blobs before touching the index, so a stale pick
    // fails without side effects.
    let mut partial_blobs = Vec::with_capacity(partial.len());
    for p in partial {
        partial_blobs.push(crate::partial::build_partial_blob(&repo, p)?);
    }

    // Unstage everything first so only the checked files end up committed.
    match &head_commit {
        Some(c) => repo
            .reset_default(Some(c.as_object()), ["*"])
            .map_err(err)?,
        None => {
            let mut idx = repo.index().map_err(err)?;
            idx.clear().map_err(err)?;
            idx.write().map_err(err)?;
        }
    }

    let mut index = repo.index().map_err(err)?;
    for p in include {
        let rel = Path::new(p);
        if workdir.join(rel).symlink_metadata().is_ok() {
            index.add_path(rel).map_err(|e| format!("{p}: {e}"))?;
        } else {
            // Deleted in work tree.
            let _ = index.remove_path(rel);
        }
    }
    for (p, blob) in partial.iter().zip(&partial_blobs) {
        stage_buffer(&repo, &mut index, &workdir, &p.path, blob)?;
    }
    index.write().map_err(err)?;
    let tree_id = index.write_tree().map_err(err)?;
    let tree = repo.find_tree(tree_id).map_err(err)?;

    let sig = repo
        .signature()
        .map_err(|_| "Set user.name and user.email in your git config first".to_string())?;

    if amend {
        let head = head_commit.ok_or("There is no commit to amend")?;
        if repo.state() != git2::RepositoryState::Clean {
            return Err("Finish the merge or rebase before amending".into());
        }
        let oid = head
            .amend(
                Some("HEAD"),
                None,
                Some(&sig),
                None,
                Some(message),
                Some(&tree),
            )
            .map_err(err)?;
        return Ok(format!("Amended last commit ({})", &oid.to_string()[..8]));
    }

    if let Some(parent) = &head_commit
        && parent.tree_id() == tree_id
        && repo.state() != git2::RepositoryState::Merge
    {
        return Err("Nothing to commit for the selected files".into());
    }

    // Merge commits (after resolving conflicts) get MERGE_HEAD as 2nd parent.
    let mut parents = Vec::new();
    if let Some(c) = head_commit {
        parents.push(c);
    }
    if repo.state() == git2::RepositoryState::Merge {
        let merge_head = repo
            .revparse_single("MERGE_HEAD")
            .and_then(|o| o.peel_to_commit())
            .map_err(err)?;
        parents.push(merge_head);
    }
    let parent_refs: Vec<&git2::Commit> = parents.iter().collect();
    let oid = repo
        .commit(Some("HEAD"), &sig, &sig, message, &tree, &parent_refs)
        .map_err(err)?;
    if parents.len() > 1 {
        repo.cleanup_state().map_err(err)?;
    }
    Ok(format!("Committed {}", &oid.to_string()[..8]))
}

/// Stages `content` as `path` without touching the work tree.
fn stage_buffer(
    repo: &Repository,
    index: &mut git2::Index,
    workdir: &Path,
    path: &str,
    content: &[u8],
) -> Result<()> {
    let rel = Path::new(path);
    let head_mode = repo
        .head()
        .ok()
        .and_then(|h| h.peel_to_tree().ok())
        .and_then(|t| t.get_path(rel).ok())
        .map(|e| e.filemode() as u32);
    let mode = match workdir.join(rel).symlink_metadata() {
        Ok(m) if m.file_type().is_symlink() => {
            return Err(format!("{path}: can't pick lines of a symlink"));
        }
        Ok(m) => file_mode(&m).or(head_mode),
        Err(_) => head_mode,
    }
    .unwrap_or(0o100644);
    // Zeroed stat data: git must re-read the work tree file, since its
    // content differs from what is staged.
    let entry = git2::IndexEntry {
        ctime: git2::IndexTime::new(0, 0),
        mtime: git2::IndexTime::new(0, 0),
        dev: 0,
        ino: 0,
        mode,
        uid: 0,
        gid: 0,
        file_size: 0,
        id: git2::Oid::ZERO_SHA1,
        flags: 0,
        flags_extended: 0,
        path: path.as_bytes().to_vec(),
    };
    index
        .add_frombuffer(&entry, content)
        .map_err(|e| format!("{path}: {e}"))
}

#[cfg(unix)]
fn file_mode(m: &std::fs::Metadata) -> Option<u32> {
    use std::os::unix::fs::PermissionsExt;
    Some(if m.permissions().mode() & 0o111 != 0 {
        0o100755
    } else {
        0o100644
    })
}

#[cfg(not(unix))]
fn file_mode(_: &std::fs::Metadata) -> Option<u32> {
    None // no exec bit to read; keep HEAD's mode
}

pub fn discard(repo_path: &Path, paths: &[String]) -> Result<String> {
    let repo = Repository::open(repo_path).map_err(err)?;
    let workdir = repo.workdir().ok_or("bare repository")?.to_path_buf();
    let head = repo.head().ok().and_then(|h| h.peel_to_tree().ok());
    let mut co = git2::build::CheckoutBuilder::new();
    co.force();
    let mut any_tracked = false;
    for p in paths {
        let tracked = head
            .as_ref()
            .is_some_and(|t| t.get_path(Path::new(p)).is_ok());
        if tracked {
            co.path(p).map_err(err)?;
            any_tracked = true;
        } else {
            // Untracked: delete the file and drop it from the index.
            let full = workdir.join(p);
            if full.is_dir() {
                std::fs::remove_dir_all(&full).map_err(|e| format!("{p}: {e}"))?;
            } else if full.exists() {
                std::fs::remove_file(&full).map_err(|e| format!("{p}: {e}"))?;
            }
            if let Ok(mut idx) = repo.index() {
                let _ = idx.remove_path(Path::new(p));
                let _ = idx.write();
            }
        }
    }
    if any_tracked && let Some(t) = &head {
        // Reset index entries, then work tree.
        if let Ok(commit) = repo.head().and_then(|h| h.peel_to_commit()) {
            let tracked: Vec<&String> = paths
                .iter()
                .filter(|p| t.get_path(Path::new(p)).is_ok())
                .collect();
            repo.reset_default(Some(commit.as_object()), tracked)
                .map_err(err)?;
        }
        repo.checkout_tree(t.as_object(), Some(&mut co))
            .map_err(err)?;
    }
    Ok(format!("Discarded changes in {} file(s)", paths.len()))
}

// ---------------------------------------------------------------------------
// Branches
// ---------------------------------------------------------------------------

pub fn checkout_branch(repo_path: &Path, name: &str, is_remote: bool) -> Result<String> {
    let repo = Repository::open(repo_path).map_err(err)?;
    let local_name = if is_remote {
        // "origin/feature" -> local "feature" tracking it.
        let local = name
            .split_once('/')
            .map(|x| x.1)
            .unwrap_or(name)
            .to_string();
        if repo.find_branch(&local, BranchType::Local).is_err() {
            let remote = repo.find_branch(name, BranchType::Remote).map_err(err)?;
            let commit = remote.get().peel_to_commit().map_err(err)?;
            let mut b = repo.branch(&local, &commit, false).map_err(err)?;
            b.set_upstream(Some(name)).map_err(err)?;
        }
        local
    } else {
        name.to_string()
    };

    let refname = format!("refs/heads/{local_name}");
    let obj = repo.revparse_single(&refname).map_err(err)?;
    let mut co = git2::build::CheckoutBuilder::new();
    co.safe();
    repo.checkout_tree(&obj, Some(&mut co)).map_err(|e| {
        if e.code() == ErrorCode::Conflict {
            "Your local changes would be overwritten. Commit or discard them first.".to_string()
        } else {
            err(e)
        }
    })?;
    repo.set_head(&refname).map_err(err)?;
    Ok(format!("Switched to {local_name}"))
}

pub fn create_branch(repo_path: &Path, name: &str, checkout: bool) -> Result<String> {
    let name = name.trim();
    if !git2::Branch::name_is_valid(name).unwrap_or(false) {
        return Err(format!("'{name}' is not a valid branch name"));
    }
    let repo = Repository::open(repo_path).map_err(err)?;
    let head = repo
        .head()
        .and_then(|h| h.peel_to_commit())
        .map_err(|_| "Make a first commit before creating branches".to_string())?;
    repo.branch(name, &head, false).map_err(err)?;
    if checkout {
        // Same commit, so no files change: just move HEAD.
        repo.set_head(&format!("refs/heads/{name}")).map_err(err)?;
    }
    Ok(format!("Created branch {name}"))
}

// ---------------------------------------------------------------------------
// Network: fetch / pull / push
// ---------------------------------------------------------------------------

/// Progress sink for network operations.
pub type Progress<'a> = &'a dyn Fn(String);

/// `dir`: the repository (or, for a clone, the destination's parent), so
/// the user's repo-local git config applies when asking credential helpers.
pub(crate) fn callbacks<'a>(dir: Option<&Path>, progress: Progress<'a>) -> RemoteCallbacks<'a> {
    let dir = dir.map(Path::to_path_buf);
    let mut attempts = 0u32;
    let mut tried_token = false;
    let mut tried_helper = false;
    let mut cb = RemoteCallbacks::new();
    cb.credentials(move |url, username, allowed| {
        attempts += 1;
        if attempts > 6 {
            return Err(git2::Error::from_str("authentication failed"));
        }
        if allowed.contains(CredentialType::SSH_KEY) {
            let user = username.unwrap_or("git");
            if attempts <= 1 {
                return git2::Cred::ssh_key_from_agent(user);
            }
            if let Some(home) = home_dir() {
                for key in ["id_ed25519", "id_ecdsa", "id_rsa"] {
                    let private = home.join(".ssh").join(key);
                    if private.exists() && attempts <= 4 {
                        let public = home.join(".ssh").join(format!("{key}.pub"));
                        let public = public.exists().then_some(public);
                        if let Ok(c) = git2::Cred::ssh_key(user, public.as_deref(), &private, None)
                        {
                            return Ok(c);
                        }
                    }
                }
            }
        }
        if allowed.contains(CredentialType::USER_PASS_PLAINTEXT) {
            // A server the user signed in to: its token first. They gave it
            // to us for exactly this, and asking the credential helper first
            // made Git Credential Manager prompt on every push and pull.
            if !tried_token {
                tried_token = true;
                if let Some((user, token)) = crate::accounts::https_credentials(url, username) {
                    return git2::Cred::userpass_plaintext(&user, &token);
                }
            }
            // Then whatever the user's credential helpers already store,
            // asked through git itself and never interactively.
            if !tried_helper {
                tried_helper = true;
                if let Some((user, pass)) = credential_fill(dir.as_deref(), url, username) {
                    return git2::Cred::userpass_plaintext(&user, &pass);
                }
            }
        }
        if allowed.contains(CredentialType::DEFAULT) {
            return git2::Cred::default();
        }
        Err(git2::Error::from_str("no usable credentials"))
    });
    cb.transfer_progress(move |p| {
        if p.total_objects() > 0 {
            progress(format!(
                "Receiving objects {}/{} ({} KiB)",
                p.received_objects(),
                p.total_objects(),
                p.received_bytes() / 1024
            ));
        }
        true
    });
    cb.push_transfer_progress(move |cur, total, _bytes| {
        if total > 0 {
            progress(format!("Pushing objects {cur}/{total}"));
        }
    });
    cb
}

/// Asks the user's git credential helpers for a stored login with
/// `git credential fill`, without letting any of them prompt.
///
/// libgit2's own helper support (`Cred::credential_helper`) runs helpers
/// through `sh`, which Windows usually lacks, never tells the helper a
/// login worked, and lets Git Credential Manager open its sign-in window.
/// So it prompted on every operation and nothing was ever remembered.
/// Going through `git` uses the same helper setup the CLI uses, and
/// `GCM_INTERACTIVE=never` keeps GCM quiet; real interactive sign-in is
/// left to the CLI fallback, where git stores what the user enters.
fn credential_fill(
    dir: Option<&Path>,
    url: &str,
    username: Option<&str>,
) -> Option<(String, String)> {
    use std::io::Write;
    let mut cmd = Command::new("git");
    if let Some(d) = dir {
        cmd.arg("-C").arg(d);
    }
    cmd.args(["credential", "fill"])
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GCM_INTERACTIVE", "never")
        // An empty askpass makes git skip GIT_ASKPASS / SSH_ASKPASS popups.
        .env("GIT_ASKPASS", "")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    let mut child = cmd.spawn().ok()?;
    {
        let mut stdin = child.stdin.take()?;
        let _ = writeln!(stdin, "url={url}");
        if let Some(u) = username.filter(|u| !u.is_empty()) {
            let _ = writeln!(stdin, "username={u}");
        }
        let _ = writeln!(stdin);
    }
    let out = child.wait_with_output().ok()?;
    if !out.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&out.stdout);
    let field = |k: &str| {
        text.lines()
            .find_map(|l| l.strip_prefix(k)?.strip_prefix('='))
            .map(str::to_string)
    };
    match (field("username"), field("password")) {
        (Some(u), Some(p)) if !p.is_empty() => Some((u, p)),
        _ => None,
    }
}

pub fn home_dir() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from)
}

/// Errors where shelling out to the user's `git` is likely to succeed
/// (credential managers, SSH configs, proxies libgit2 does not know about).
pub(crate) fn should_fallback(e: &git2::Error) -> bool {
    e.code() == ErrorCode::Auth
        || matches!(
            e.class(),
            ErrorClass::Ssh | ErrorClass::Http | ErrorClass::Net
        )
        || e.message().contains("authentication")
        || e.message().contains("credentials")
}

pub(crate) fn git_cli(repo_path: &Path, args: &[&str]) -> Result<String> {
    git_cli_env(repo_path, args, &[])
}

/// Runs a network `git` command (fetch/pull/push/clone) against `url`, with
/// the signed-in account's token when one serves that URL.
fn git_cli_net(repo_path: &Path, url: Option<&str>, args: &[&str]) -> Result<String> {
    let env = url
        .map(crate::accounts::cli_credential_env)
        .unwrap_or_default();
    let env: Vec<(&str, &str)> = env.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect();
    git_cli_env(repo_path, args, &env)
}

/// URL `git` talks to for this remote (push URL for pushes).
fn remote_url(repo: &Repository, name: &str, push: bool) -> Option<String> {
    let r = repo.find_remote(name).ok()?;
    let push_url = if push {
        r.pushurl().ok().flatten()
    } else {
        None
    };
    push_url.or_else(|| r.url().ok()).map(str::to_string)
}

/// Runs the user's `git` with extra environment variables. Returns stderr
/// on success (git reports progress there) and stderr/stdout on failure.
pub(crate) fn git_cli_env(repo_path: &Path, args: &[&str], env: &[(&str, &str)]) -> Result<String> {
    let mut cmd = Command::new("git");
    cmd.arg("-C").arg(repo_path).args(args);
    cmd.env("GIT_TERMINAL_PROMPT", "0");
    for (k, v) in env {
        cmd.env(k, v);
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    let out = cmd
        .output()
        .map_err(|e| format!("could not run git: {e}"))?;
    if out.status.success() {
        Ok(String::from_utf8_lossy(&out.stderr).trim().to_string())
    } else {
        let mut msg = String::from_utf8_lossy(&out.stderr).trim().to_string();
        if msg.is_empty() {
            msg = String::from_utf8_lossy(&out.stdout).trim().to_string();
        }
        Err(if msg.is_empty() {
            "git command failed".into()
        } else {
            msg
        })
    }
}

/// Remote for the current branch's upstream, else "origin", else the first.
pub(crate) fn pick_remote(repo: &Repository) -> Result<String> {
    if let Ok(head) = repo.head()
        && let Ok(refname) = head.name()
        && let Ok(buf) = repo.branch_upstream_remote(refname)
        && let Ok(s) = buf.as_str()
    {
        return Ok(s.to_string());
    }
    let remotes = repo.remotes().map_err(err)?;
    if remotes.iter().flatten().any(|r| r == "origin") {
        return Ok("origin".into());
    }
    remotes
        .iter()
        .flatten()
        .next()
        .map(str::to_string)
        .ok_or_else(|| "This repository has no remote".to_string())
}

fn fetch_native(
    repo: &Repository,
    remote_name: &str,
    progress: Progress,
) -> std::result::Result<(), git2::Error> {
    let mut remote = repo.find_remote(remote_name)?;
    let mut fo = FetchOptions::new();
    fo.remote_callbacks(callbacks(repo.workdir().or(Some(repo.path())), progress));
    fo.download_tags(git2::AutotagOption::Auto);
    fo.prune(git2::FetchPrune::On);
    let refspecs: [&str; 0] = [];
    remote.fetch(&refspecs, Some(&mut fo), None)
}

pub fn fetch(repo_path: &Path, progress: Progress) -> Result<String> {
    let repo = Repository::open(repo_path).map_err(err)?;
    let remote = pick_remote(&repo)?;
    progress(format!("Fetching {remote}…"));
    match fetch_native(&repo, &remote, progress) {
        Ok(()) => Ok(format!("Fetched {remote}")),
        Err(e) if should_fallback(&e) => {
            progress(format!("Retrying fetch with git CLI ({})", e.message()));
            let url = remote_url(&repo, &remote, false);
            git_cli_net(repo_path, url.as_deref(), &["fetch", "--prune", &remote])
                .map(|_| format!("Fetched {remote} (git CLI)"))
        }
        Err(e) => Err(err(e)),
    }
}

pub fn pull(repo_path: &Path, progress: Progress) -> Result<String> {
    let repo = Repository::open(repo_path).map_err(err)?;
    let head = repo.head().map_err(err)?;
    if !head.is_branch() {
        return Err("Cannot pull with a detached HEAD".into());
    }
    let branch_name = head.shorthand().unwrap_or_default().to_string();
    let branch = repo
        .find_branch(&branch_name, BranchType::Local)
        .map_err(err)?;
    if branch.upstream().is_err() {
        return Err(format!(
            "{branch_name} has no upstream branch; push it first"
        ));
    }
    let remote = pick_remote(&repo)?;
    progress(format!("Fetching {remote}…"));
    if let Err(e) = fetch_native(&repo, &remote, progress) {
        if should_fallback(&e) {
            progress("Native fetch failed, pulling with git CLI…".into());
            let url = remote_url(&repo, &remote, false);
            return git_cli_net(
                repo_path,
                url.as_deref(),
                &["pull", "--rebase", "--no-autostash"],
            )
            .map(|_| format!("Pulled {branch_name} (git CLI)"));
        }
        return Err(err(e));
    }
    merge_upstream(&repo, &branch_name, progress)
}

/// Brings the fetched upstream into the current branch: fast-forward when
/// there are no local commits, else rebase them on top (Patrick's choice,
/// 2026-12-21: no merge commits from pull). Local only: fetch first.
/// A rebase that stops on conflicts is an `Err`, so sync never pushes a
/// half-finished rebase; the conflict panel takes over from there.
pub(crate) fn merge_upstream(
    repo: &Repository,
    branch_name: &str,
    progress: Progress,
) -> Result<String> {
    // Re-resolve upstream after fetch updated it.
    let branch = repo
        .find_branch(branch_name, BranchType::Local)
        .map_err(err)?;
    let upstream = branch.upstream().map_err(err)?;
    let up_ref = upstream.into_reference();
    let their = repo.reference_to_annotated_commit(&up_ref).map_err(err)?;
    let (analysis, _pref) = repo.merge_analysis(&[&their]).map_err(err)?;

    if analysis.is_up_to_date() {
        return Ok(format!("{branch_name} is up to date"));
    }
    if analysis.is_fast_forward() {
        let target = their.id();
        let obj = repo.find_object(target, None).map_err(err)?;
        let mut co = git2::build::CheckoutBuilder::new();
        co.safe();
        repo.checkout_tree(&obj, Some(&mut co)).map_err(|e| {
            if e.code() == ErrorCode::Conflict {
                "Local changes would be overwritten by pull. Commit or discard them first."
                    .to_string()
            } else {
                err(e)
            }
        })?;
        let mut r = repo
            .find_reference(&format!("refs/heads/{branch_name}"))
            .map_err(err)?;
        r.set_target(target, "gitrust: pull fast-forward")
            .map_err(err)?;
        return Ok(format!("Fast-forwarded {branch_name}"));
    }

    // Both sides moved: replay our commits on top of the upstream.
    let onto = up_ref.shorthand().unwrap_or("upstream").to_string();
    progress(format!("Rebasing {branch_name} onto {onto}…"));
    let workdir = repo
        .workdir()
        .ok_or_else(|| "Cannot pull into a bare repository".to_string())?;
    let msg = crate::branch_ops::rebase_onto(workdir, &onto)?;
    if matches!(
        Repository::open(workdir).map(|r| r.state()),
        Ok(git2::RepositoryState::Rebase
            | git2::RepositoryState::RebaseInteractive
            | git2::RepositoryState::RebaseMerge)
    ) {
        return Err(msg);
    }
    Ok(msg)
}

pub fn push(repo_path: &Path, progress: Progress) -> Result<String> {
    let repo = Repository::open(repo_path).map_err(err)?;
    let head = repo.head().map_err(err)?;
    if !head.is_branch() {
        return Err("Cannot push a detached HEAD".into());
    }
    let branch_name = head.shorthand().unwrap_or_default().to_string();
    let remote_name = pick_remote(&repo)?;
    let mut branch = repo
        .find_branch(&branch_name, BranchType::Local)
        .map_err(err)?;
    let has_upstream = branch.upstream().is_ok();

    // Push to the upstream branch name if one is set, else same name.
    let dest = if has_upstream {
        let up = branch.upstream().map_err(err)?;
        let full = up.name().ok().unwrap_or_default().to_string();
        full.strip_prefix(&format!("{remote_name}/"))
            .map(str::to_string)
            .unwrap_or_else(|| branch_name.clone())
    } else {
        branch_name.clone()
    };
    let refspec = format!("refs/heads/{branch_name}:refs/heads/{dest}");

    progress(format!("Pushing {branch_name} to {remote_name}…"));
    let native = (|| -> std::result::Result<(), git2::Error> {
        let mut remote = repo.find_remote(&remote_name)?;
        let mut cbs = callbacks(repo.workdir().or(Some(repo.path())), progress);
        // Server-side rejections (non-fast-forward, protected branch) arrive here.
        let rejected = std::rc::Rc::new(std::cell::RefCell::new(None::<String>));
        let rej = rejected.clone();
        cbs.push_update_reference(move |refname, status| {
            if let Some(msg) = status {
                *rej.borrow_mut() = Some(format!("{refname}: {msg}"));
            }
            Ok(())
        });
        let mut po = PushOptions::new();
        po.remote_callbacks(cbs);
        remote.push(&[&refspec], Some(&mut po))?;
        if let Some(msg) = rejected.borrow().clone() {
            return Err(git2::Error::from_str(&format!(
                "Push rejected ({msg}). Pull first, then push again."
            )));
        }
        Ok(())
    })();

    match native {
        Ok(()) => {}
        Err(e) if should_fallback(&e) && !e.message().starts_with("Push rejected") => {
            progress("Native push failed, retrying with git CLI…".into());
            let spec = format!("{branch_name}:{dest}");
            let mut args = vec!["push"];
            if !has_upstream {
                args.push("-u");
            }
            args.push(&remote_name);
            args.push(&spec);
            let url = remote_url(&repo, &remote_name, true);
            git_cli_net(repo_path, url.as_deref(), &args)?;
            return Ok(format!("Pushed {branch_name} (git CLI)"));
        }
        Err(e) => return Err(e.message().to_string()),
    }

    if !has_upstream {
        branch
            .set_upstream(Some(&format!("{remote_name}/{dest}")))
            .map_err(err)?;
    }
    Ok(format!("Pushed {branch_name} to {remote_name}"))
}

// ---------------------------------------------------------------------------
// History
// ---------------------------------------------------------------------------

/// Commits reachable from HEAD, newest first.
pub(crate) fn commit_info(c: &git2::Commit) -> CommitInfo {
    let author = c.author();
    CommitInfo {
        id: c.id().to_string(),
        summary: c.summary().ok().flatten().unwrap_or("").to_string(),
        message: c.message().ok().unwrap_or("").to_string(),
        author: author.name().ok().unwrap_or("").to_string(),
        email: author.email().ok().unwrap_or("").to_string(),
        time: author.when().seconds(),
        parents: c.parent_count(),
    }
}

pub fn history(repo_path: &Path, limit: usize) -> Result<Vec<CommitInfo>> {
    let repo = Repository::open(repo_path).map_err(err)?;
    let mut walk = repo.revwalk().map_err(err)?;
    if walk.push_head().is_err() {
        return Ok(Vec::new()); // unborn branch
    }
    walk.set_sorting(git2::Sort::TOPOLOGICAL | git2::Sort::TIME)
        .map_err(err)?;
    let mut out = Vec::with_capacity(limit.min(4096));
    for oid in walk.take(limit) {
        let oid = oid.map_err(err)?;
        let c = repo.find_commit(oid).map_err(err)?;
        out.push(commit_info(&c));
    }
    Ok(out)
}

fn commit_diff<'r>(repo: &'r Repository, id: &str, file: Option<&str>) -> Result<git2::Diff<'r>> {
    let oid = git2::Oid::from_str(id).map_err(err)?;
    let commit = repo.find_commit(oid).map_err(err)?;
    let tree = commit.tree().map_err(err)?;
    let parent_tree = match commit.parent(0) {
        Ok(p) => Some(p.tree().map_err(err)?),
        Err(_) => None,
    };
    let mut opts = DiffOptions::new();
    opts.context_lines(3);
    if let Some(f) = file {
        opts.pathspec(f).map_err(err)?.disable_pathspec_match(true);
    }
    repo.diff_tree_to_tree(parent_tree.as_ref(), Some(&tree), Some(&mut opts))
        .map_err(err)
}

/// Files changed by a commit (against its first parent).
pub fn commit_files(repo_path: &Path, id: &str) -> Result<Vec<FileChange>> {
    let repo = Repository::open(repo_path).map_err(err)?;
    let diff = commit_diff(&repo, id, None)?;
    let mut out = Vec::new();
    for d in diff.deltas() {
        let kind = match d.status() {
            Delta::Added | Delta::Copied => ChangeKind::Added,
            Delta::Deleted => ChangeKind::Deleted,
            Delta::Renamed => ChangeKind::Renamed,
            Delta::Typechange => ChangeKind::TypeChange,
            Delta::Conflicted => ChangeKind::Conflicted,
            _ => ChangeKind::Modified,
        };
        let file = d.new_file().path().or_else(|| d.old_file().path());
        if let Some(p) = file {
            out.push(FileChange {
                path: p.to_string_lossy().replace('\\', "/"),
                kind,
            });
        }
    }
    Ok(out)
}

pub fn commit_file_diff(repo_path: &Path, id: &str, file: &str) -> Result<FileDiff> {
    let repo = Repository::open(repo_path).map_err(err)?;
    let diff = commit_diff(&repo, id, Some(file))?;
    render_diff(&diff, file)
}

/// Undoes the HEAD commit but keeps its changes in the work tree
/// (a soft reset). Returns the undone commit's message so the UI can
/// put it back in the commit box.
pub fn undo_last_commit(repo_path: &Path) -> Result<String> {
    let snap = snapshot(repo_path)?;
    if snap.head_pushed {
        return Err(
            "The last commit is already pushed; undoing it would rewrite shared history".into(),
        );
    }
    let repo = Repository::open(repo_path).map_err(err)?;
    if repo.state() != git2::RepositoryState::Clean {
        return Err("Finish the merge or rebase first".into());
    }
    let head = repo.head().and_then(|h| h.peel_to_commit()).map_err(err)?;
    let message = head.message().ok().unwrap_or("").to_string();
    match head.parent(0) {
        Ok(parent) => {
            repo.reset(parent.as_object(), git2::ResetType::Soft, None)
                .map_err(err)?;
        }
        Err(_) => {
            // Undoing the very first commit: delete the branch ref so HEAD
            // is unborn again; files and index stay as they are.
            let mut r = repo.head().map_err(err)?;
            r.delete().map_err(err)?;
        }
    }
    Ok(message)
}

// ---------------------------------------------------------------------------
// Stash
// ---------------------------------------------------------------------------

/// True when refs live in reftable (`extensions.refStorage = reftable`, Git
/// 2.45+, and the default in newer Git). libgit2 2.0 reads and updates refs
/// there fine, but its reftable backend has no ref locking, so stash drop/pop
/// fail, and its `ensure_log` check is inverted, so a first stash gets no
/// reflog entry. Stash goes through the user's `git` for these repos; anyone
/// with a reftable repo has a Git new enough to handle it.
fn uses_reftable(repo: &Repository) -> bool {
    repo.config()
        .and_then(|c| c.get_string("extensions.refstorage"))
        .is_ok_and(|v| v.eq_ignore_ascii_case("reftable"))
}

fn stash_cli(repo_path: &Path, args: &[&str]) -> Result<()> {
    git_cli(repo_path, args).map(|_| ()).map_err(|e| {
        if e.contains("No local changes to save") {
            "No local changes to stash".to_string()
        } else if e.contains("would be overwritten") || e.contains("already exists, no checkout") {
            "Restoring would overwrite local changes. Commit or stash them first.".to_string()
        } else {
            e
        }
    })
}

pub fn stash_save(repo_path: &Path) -> Result<String> {
    let mut repo = Repository::open(repo_path).map_err(err)?;
    let sig = repo
        .signature()
        .map_err(|_| "Set user.name and user.email in your git config first".to_string())?;
    let branch = repo
        .head()
        .ok()
        .and_then(|h| h.shorthand().ok().map(str::to_string))
        .unwrap_or_else(|| "HEAD".into());
    let msg = format!("gitrust: stash on {branch}");
    if uses_reftable(&repo) {
        let before = repo.refname_to_id("refs/stash").ok();
        stash_cli(
            repo_path,
            &["stash", "push", "--include-untracked", "-m", &msg],
        )?;
        // `git stash` exits 0 when there is nothing to stash.
        let after = Repository::open(repo_path)
            .and_then(|r| r.refname_to_id("refs/stash"))
            .ok();
        if after.is_none() || after == before {
            return Err("No local changes to stash".into());
        }
        return Ok("Stashed all changes".into());
    }
    repo.stash_save(&sig, &msg, Some(git2::StashFlags::INCLUDE_UNTRACKED))
        .map_err(|e| {
            if e.code() == ErrorCode::NotFound {
                "No local changes to stash".to_string()
            } else {
                err(e)
            }
        })?;
    Ok("Stashed all changes".into())
}

pub fn stash_pop(repo_path: &Path, index: usize) -> Result<String> {
    let mut repo = Repository::open(repo_path).map_err(err)?;
    if uses_reftable(&repo) {
        let entry = format!("stash@{{{index}}}");
        return stash_cli(repo_path, &["stash", "pop", "--index", &entry])
            .map(|()| "Restored stashed changes".into());
    }
    let mut opts = git2::StashApplyOptions::new();
    opts.reinstantiate_index();
    repo.stash_pop(index, Some(&mut opts)).map_err(|e| {
        if e.code() == ErrorCode::Conflict {
            "Restoring would overwrite local changes. Commit or stash them first.".to_string()
        } else {
            err(e)
        }
    })?;
    Ok("Restored stashed changes".into())
}

pub fn stash_drop(repo_path: &Path, index: usize) -> Result<String> {
    let mut repo = Repository::open(repo_path).map_err(err)?;
    if uses_reftable(&repo) {
        let entry = format!("stash@{{{index}}}");
        return stash_cli(repo_path, &["stash", "drop", &entry]).map(|()| "Discarded stash".into());
    }
    repo.stash_drop(index).map_err(err)?;
    Ok("Discarded stash".into())
}

// ---------------------------------------------------------------------------
// Clone
// ---------------------------------------------------------------------------

/// Folder name a clone of `url` would get ("https://x/y/repo.git" -> "repo").
pub fn repo_name_from_url(url: &str) -> String {
    let trimmed = url.trim().trim_end_matches('/');
    let last = trimmed.rsplit(['/', ':']).next().unwrap_or(trimmed);
    last.strip_suffix(".git").unwrap_or(last).to_string()
}

/// Accepts full URLs, scp-style SSH (`git@host:o/r.git`) and GitHub
/// shorthand (`owner/repo`), which expands to an HTTPS GitHub URL.
pub fn normalize_clone_url(input: &str) -> String {
    let s = input.trim();
    let is_shorthand = !s.contains(':')
        && !s.starts_with('/')
        && !s.starts_with('.')
        && s.split('/').count() == 2
        && s.split('/').all(|p| {
            !p.is_empty()
                && p.chars()
                    .all(|c| c.is_ascii_alphanumeric() || "-_.".contains(c))
        });
    if is_shorthand {
        format!("https://github.com/{}.git", s.trim_end_matches(".git"))
    } else {
        s.to_string()
    }
}

pub fn clone(url: &str, dest: &Path, progress: Progress) -> Result<PathBuf> {
    let url = url.trim();
    if url.is_empty() {
        return Err("Enter a repository URL".into());
    }
    if dest.exists()
        && dest
            .read_dir()
            .map(|mut d| d.next().is_some())
            .unwrap_or(true)
    {
        return Err(format!(
            "{} already exists and is not empty",
            dest.display()
        ));
    }
    progress(format!("Cloning {url}…"));

    // No repository yet: ask helpers from the destination's parent folder.
    let parent = dest.parent().filter(|p| p.is_dir());
    let mut fo = FetchOptions::new();
    fo.remote_callbacks(callbacks(parent, progress));
    let native = git2::build::RepoBuilder::new()
        .fetch_options(fo)
        .clone(url, dest);

    match native {
        Ok(repo) => repo
            .workdir()
            .map(Path::to_path_buf)
            .ok_or_else(|| "clone produced a bare repository".into()),
        Err(e) if should_fallback(&e) => {
            progress("Native clone failed, retrying with git CLI…".into());
            // libgit2 may have left a partial directory behind.
            let _ = std::fs::remove_dir_all(dest);
            let parent = dest.parent().unwrap_or(Path::new("."));
            let dest_s = dest.to_string_lossy().to_string();
            git_cli_net(parent, Some(url), &["clone", url, &dest_s])?;
            Ok(dest.to_path_buf())
        }
        Err(e) => {
            let _ = std::fs::remove_dir_all(dest);
            Err(err(e))
        }
    }
}

// ---------------------------------------------------------------------------
// Tests: real repositories in temp dirs, including a local "remote".
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn noop(_: String) {}

    #[test]
    fn line_cols_counts_tabs_as_four() {
        assert_eq!(line_cols("abc"), 3);
        assert_eq!(line_cols("\tx"), 5);
        assert_eq!(line_cols("\t\t"), 8);
    }

    fn new_repo(dir: &Path) -> PathBuf {
        let root = init(dir).unwrap();
        let repo = Repository::open(&root).unwrap();
        let mut cfg = repo.config().unwrap();
        cfg.set_str("user.name", "Test").unwrap();
        cfg.set_str("user.email", "test@example.com").unwrap();
        root
    }

    fn write(root: &Path, rel: &str, body: &str) {
        let p = root.join(rel);
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(p, body).unwrap();
    }

    /// Stored logins come back from `git credential fill`; with nothing
    /// stored it answers `None` instead of prompting or hanging.
    #[test]
    fn credential_fill_reads_helpers_without_prompting() {
        let tmp = tempfile::tempdir().unwrap();
        let root = new_repo(tmp.path());
        assert_eq!(
            credential_fill(Some(&root), "https://nobody.invalid/x.git", None),
            None
        );
        Repository::open(&root)
            .unwrap()
            .config()
            .unwrap()
            .set_str(
                "credential.helper",
                "!f() { test \"$1\" = get && echo username=alice && echo password=placeholder; }; f",
            )
            .unwrap();
        assert_eq!(
            credential_fill(Some(&root), "https://git.example.com/x.git", None),
            Some(("alice".into(), "placeholder".into()))
        );
    }

    /// Everyday commit/branch/history/undo on a repo whose refs live in
    /// reftable (`extensions.refStorage`). libgit2 1.9 refused to open these.
    fn exercise_reftable(root: &Path) {
        write(root, "a.txt", "a\n");
        commit(root, &["a.txt".into()], "first", false).unwrap();
        create_branch(root, "feature", true).unwrap();
        write(root, "a.txt", "a\nb\n");
        commit(root, &["a.txt".into()], "second", false).unwrap();
        let snap = snapshot(root).unwrap();
        assert_eq!(snap.head_branch.as_deref(), Some("feature"));
        assert!(snap.branches.iter().any(|b| b.name == "feature"));
        assert_eq!(history(root, 10).unwrap().len(), 2);
        undo_last_commit(root).unwrap();
        assert_eq!(history(root, 10).unwrap().len(), 1);
        checkout_branch(root, "master", false)
            .or_else(|_| checkout_branch(root, "main", false))
            .unwrap();
    }

    #[test]
    fn reftable_repo_opens_and_works() {
        let tmp = tempfile::tempdir().unwrap();
        let mut opts = git2::RepositoryInitOptions::new();
        opts.ref_format(git2::RefFormat::Reftable);
        let repo = Repository::init_opts(tmp.path(), &opts).unwrap();
        let mut cfg = repo.config().unwrap();
        cfg.set_str("user.name", "Test").unwrap();
        cfg.set_str("user.email", "test@example.com").unwrap();
        assert!(uses_reftable(&repo));
        drop(repo);
        let root = discover(tmp.path()).unwrap();
        exercise_reftable(&root);
    }

    /// Same, on a repo made by the user's `git` (skipped when it is older
    /// than 2.45), plus stash, which goes through the CLI for reftable. Ends
    /// with `git fsck` so we know real git still reads what libgit2 wrote.
    #[test]
    fn reftable_repo_from_git_cli() {
        let tmp = tempfile::tempdir().unwrap();
        let made = Command::new("git")
            .args(["init", "-q", "--ref-format=reftable"])
            .arg(tmp.path())
            .stderr(Stdio::null())
            .status();
        if !made.is_ok_and(|s| s.success()) {
            eprintln!("skipping: git has no reftable support");
            return;
        }
        let root = discover(tmp.path()).unwrap();
        git_cli(&root, &["config", "user.name", "Test"]).unwrap();
        git_cli(&root, &["config", "user.email", "test@example.com"]).unwrap();
        exercise_reftable(&root);

        write(&root, "a.txt", "dirty\n");
        write(&root, "new.txt", "untracked\n");
        stash_save(&root).unwrap();
        assert!(snapshot(&root).unwrap().changes.is_empty());
        assert_eq!(stash_save(&root).unwrap_err(), "No local changes to stash");
        write(&root, "a.txt", "dirty again\n");
        stash_save(&root).unwrap();
        let snap = snapshot(&root).unwrap();
        assert_eq!(snap.stashes.len(), 2);
        assert!(snap.stashes[0].message.contains("gitrust: stash on"));
        stash_drop(&root, 0).unwrap();
        stash_pop(&root, 0).unwrap();
        let snap = snapshot(&root).unwrap();
        assert!(snap.stashes.is_empty());
        assert_eq!(snap.changes.len(), 2);

        git_cli(&root, &["fsck", "--strict"]).unwrap();
        let out = Command::new("git")
            .arg("-C")
            .arg(&root)
            .args(["for-each-ref", "--format=%(refname)"])
            .output()
            .unwrap();
        let refs = String::from_utf8_lossy(&out.stdout);
        assert!(refs.contains("refs/heads/feature"), "{refs}");
    }

    #[test]
    fn commit_only_includes_checked_files() {
        let tmp = tempfile::tempdir().unwrap();
        let root = new_repo(tmp.path());
        write(&root, "a.txt", "a\n");
        write(&root, "dir/b.txt", "b\n");

        let snap = snapshot(&root).unwrap();
        assert_eq!(snap.changes.len(), 2);
        assert!(snap.changes.iter().all(|c| c.kind == ChangeKind::Added));

        commit(&root, &["a.txt".into()], "first", false).unwrap();
        let snap = snapshot(&root).unwrap();
        assert_eq!(snap.changes.len(), 1);
        assert_eq!(snap.changes[0].path, "dir/b.txt");

        // Modify + delete, commit both.
        write(&root, "a.txt", "a\nmore\n");
        commit(&root, &["dir/b.txt".into()], "second", false).unwrap();
        fs::remove_file(root.join("a.txt")).unwrap();
        let snap = snapshot(&root).unwrap();
        assert_eq!(snap.changes[0].kind, ChangeKind::Deleted);
        commit(&root, &["a.txt".into()], "third", false).unwrap();
        assert!(snapshot(&root).unwrap().changes.is_empty());
    }

    #[test]
    fn diff_shows_added_and_removed_lines() {
        let tmp = tempfile::tempdir().unwrap();
        let root = new_repo(tmp.path());
        write(&root, "f.rs", "one\ntwo\nthree\n");
        commit(&root, &["f.rs".into()], "init", false).unwrap();
        write(&root, "f.rs", "one\n2\nthree\n");
        let d = file_diff(&root, "f.rs").unwrap();
        assert!(!d.binary);
        assert!(
            d.lines
                .iter()
                .any(|l| l.kind == LineKind::Removed && l.text == "two")
        );
        assert!(
            d.lines
                .iter()
                .any(|l| l.kind == LineKind::Added && l.text == "2")
        );

        // Untracked files show their full content.
        write(&root, "new.txt", "hello\n");
        let d = file_diff(&root, "new.txt").unwrap();
        assert!(
            d.lines
                .iter()
                .any(|l| l.kind == LineKind::Added && l.text == "hello")
        );
    }

    #[test]
    fn discard_restores_and_deletes() {
        let tmp = tempfile::tempdir().unwrap();
        let root = new_repo(tmp.path());
        write(&root, "keep.txt", "orig\n");
        commit(&root, &["keep.txt".into()], "init", false).unwrap();
        write(&root, "keep.txt", "changed\n");
        write(&root, "junk.txt", "junk\n");
        discard(&root, &["keep.txt".into(), "junk.txt".into()]).unwrap();
        assert_eq!(fs::read_to_string(root.join("keep.txt")).unwrap(), "orig\n");
        assert!(!root.join("junk.txt").exists());
        assert!(snapshot(&root).unwrap().changes.is_empty());
    }

    #[test]
    fn branches_create_and_switch() {
        let tmp = tempfile::tempdir().unwrap();
        let root = new_repo(tmp.path());
        write(&root, "x.txt", "x\n");
        commit(&root, &["x.txt".into()], "init", false).unwrap();
        let main = snapshot(&root).unwrap().head_branch.unwrap();

        create_branch(&root, "feature", true).unwrap();
        assert_eq!(
            snapshot(&root).unwrap().head_branch.as_deref(),
            Some("feature")
        );
        write(&root, "y.txt", "y\n");
        commit(&root, &["y.txt".into()], "feature work", false).unwrap();

        checkout_branch(&root, &main, false).unwrap();
        assert!(!root.join("y.txt").exists());

        // Commit time and last checkout (HEAD reflog) feed the branch list.
        let snap = snapshot(&root).unwrap();
        let get = |n: &str| snap.branches.iter().find(|b| b.name == n).unwrap();
        assert!(get("feature").commit_time.is_some());
        assert!(get("feature").last_checkout.is_some(), "moved to feature");
        assert!(get(&main).last_checkout.is_some(), "moved back to main");
        // Same second, but the reflog order still says main is newer.
        assert_eq!(get(&main).checkout_rank, Some(0));
        assert_eq!(get("feature").checkout_rank, Some(1));
        assert!(create_branch(&root, "bad name", false).is_err());

        // Dirty change that conflicts with the target branch blocks the switch.
        write(&root, "y.txt", "local\n");
        assert!(checkout_branch(&root, "feature", false).is_err());
    }

    #[test]
    fn unpushed_commits_follow_push_and_other_remote_branches() {
        let tmp = tempfile::tempdir().unwrap();
        let remote_dir = tmp.path().join("remote.git");
        Repository::init_bare(&remote_dir).unwrap();
        let a = new_repo(&tmp.path().join("a"));

        // No remote: nothing is marked.
        write(&a, "f.txt", "1\n");
        commit(&a, &["f.txt".into()], "c1", false).unwrap();
        let s = snapshot(&a).unwrap();
        assert!(s.unpushed.remote.is_none() && s.unpushed.ids.is_empty());

        // Remote added but never pushed: every commit is unpushed.
        Repository::open(&a)
            .unwrap()
            .remote("origin", remote_dir.to_str().unwrap())
            .unwrap();
        let head = |p: &Path| snapshot(p).unwrap().head_oid.unwrap();
        let first = head(&a);
        let s = snapshot(&a).unwrap();
        assert_eq!(s.unpushed.remote.as_deref(), Some("origin"));
        assert!(s.unpushed.contains(&first));

        push(&a, &noop).unwrap();
        assert!(snapshot(&a).unwrap().unpushed.ids.is_empty());

        write(&a, "f.txt", "1\n2\n");
        commit(&a, &["f.txt".into()], "c2", false).unwrap();
        let second = head(&a);
        let s = snapshot(&a).unwrap();
        assert_eq!(s.unpushed.ids.len(), 1);
        assert!(s.unpushed.contains(&second) && !s.unpushed.contains(&first));
        assert!(!s.unpushed.capped);

        // A new branch off it: c2 is still unpushed (on no origin branch).
        create_branch(&a, "topic", true).unwrap();
        write(&a, "g.txt", "g\n");
        commit(&a, &["g.txt".into()], "c3", false).unwrap();
        let s = snapshot(&a).unwrap();
        assert_eq!(s.unpushed.ids.len(), 2);

        // Publish topic, then start "mine" from it without an upstream: only
        // the new commit counts, the ones already on origin/topic don't.
        push(&a, &noop).unwrap();
        assert!(snapshot(&a).unwrap().unpushed.ids.is_empty());
        create_branch(&a, "mine", true).unwrap();
        write(&a, "h.txt", "h\n");
        commit(&a, &["h.txt".into()], "c4", false).unwrap();
        let s = snapshot(&a).unwrap();
        assert!(s.upstream.is_none());
        assert_eq!(s.unpushed.ids.len(), 1);
        assert!(s.unpushed.contains(&head(&a)));

        // The cap bounds the walk.
        let repo = Repository::open(&a).unwrap();
        let capped = unpushed_commits(&repo, None, 0);
        assert!(capped.capped && capped.ids.is_empty());
    }

    #[test]
    fn push_fetch_pull_via_local_remote() {
        let tmp = tempfile::tempdir().unwrap();
        let remote_dir = tmp.path().join("remote.git");
        Repository::init_bare(&remote_dir).unwrap();
        let url = remote_dir.to_str().unwrap();

        // Clone A: first commit, publish branch.
        let a = new_repo(&tmp.path().join("a"));
        Repository::open(&a).unwrap().remote("origin", url).unwrap();
        write(&a, "f.txt", "1\n");
        commit(&a, &["f.txt".into()], "c1", false).unwrap();
        let s = snapshot(&a).unwrap();
        assert!(s.upstream.is_none());
        push(&a, &noop).unwrap();
        let s = snapshot(&a).unwrap();
        assert!(s.upstream.is_some(), "publish sets upstream");
        let branch = s.head_branch.unwrap();

        // Clone B from the remote.
        let b_dir = tmp.path().join("b");
        Repository::clone(url, &b_dir).unwrap();
        let b = b_dir.clone();
        {
            let repo = Repository::open(&b).unwrap();
            let mut cfg = repo.config().unwrap();
            cfg.set_str("user.name", "B").unwrap();
            cfg.set_str("user.email", "b@example.com").unwrap();
        }

        // A pushes again; B fetches, sees behind=1, pulls (fast-forward).
        write(&a, "f.txt", "1\n2\n");
        commit(&a, &["f.txt".into()], "c2", false).unwrap();
        assert_eq!(snapshot(&a).unwrap().ahead, 1);
        push(&a, &noop).unwrap();
        assert_eq!(snapshot(&a).unwrap().ahead, 0);

        fetch(&b, &noop).unwrap();
        assert_eq!(snapshot(&b).unwrap().behind, 1);
        pull(&b, &noop).unwrap();
        assert_eq!(fs::read_to_string(b.join("f.txt")).unwrap(), "1\n2\n");
        assert_eq!(snapshot(&b).unwrap().behind, 0);

        // Diverge: both commit different files; B's push is rejected, pull merges.
        write(&a, "a.txt", "a\n");
        commit(&a, &["a.txt".into()], "a only", false).unwrap();
        push(&a, &noop).unwrap();
        write(&b, "b.txt", "b\n");
        commit(&b, &["b.txt".into()], "b only", false).unwrap();
        assert!(push(&b, &noop).is_err(), "non-fast-forward push must fail");
        let msg = pull(&b, &noop).unwrap();
        assert!(msg.contains("Rebased 1 commit"), "{msg}");
        let parents = Repository::open(&b)
            .unwrap()
            .head()
            .unwrap()
            .peel_to_commit()
            .unwrap()
            .parent_count();
        assert_eq!(parents, 1, "rebase, not a merge commit");
        assert!(b.join("a.txt").exists() && b.join("b.txt").exists());
        push(&b, &noop).unwrap();

        // Checking out a remote branch creates a tracking local branch.
        create_branch(&a, "topic", true).unwrap();
        push(&a, &noop).unwrap();
        fetch(&b, &noop).unwrap();
        checkout_branch(&b, "origin/topic", true).unwrap();
        let s = snapshot(&b).unwrap();
        assert_eq!(s.head_branch.as_deref(), Some("topic"));
        assert_eq!(s.upstream.as_deref(), Some("origin/topic"));
        let _ = branch;
    }

    #[test]
    fn sync_publishes_then_pulls_and_pushes_in_one_go() {
        use crate::sync::{SyncAction, sync};
        let tmp = tempfile::tempdir().unwrap();
        let remote_dir = tmp.path().join("remote.git");
        Repository::init_bare(&remote_dir).unwrap();
        let url = remote_dir.to_str().unwrap();

        // Unpublished branch: sync publishes it.
        let a = new_repo(&tmp.path().join("a"));
        Repository::open(&a).unwrap().remote("origin", url).unwrap();
        write(&a, "f.txt", "1\n");
        commit(&a, &["f.txt".into()], "c1", false).unwrap();
        assert_eq!(
            SyncAction::for_snapshot(&snapshot(&a).unwrap()),
            SyncAction::Publish
        );
        sync(&a, &noop).unwrap();
        assert!(snapshot(&a).unwrap().upstream.is_some());

        let b = tmp.path().join("b");
        Repository::clone(url, &b).unwrap();
        {
            let mut cfg = Repository::open(&b).unwrap().config().unwrap();
            cfg.set_str("user.name", "B").unwrap();
            cfg.set_str("user.email", "b@example.com").unwrap();
        }

        // Both sides commit. B has not fetched, so it only knows it's ahead;
        // the "Push" button still pulls A's commit first, then pushes.
        write(&a, "a.txt", "a\n");
        commit(&a, &["a.txt".into()], "a only", false).unwrap();
        push(&a, &noop).unwrap();
        write(&b, "b.txt", "b\n");
        commit(&b, &["b.txt".into()], "b only", false).unwrap();
        assert_eq!(
            SyncAction::for_snapshot(&snapshot(&b).unwrap()),
            SyncAction::Push { ahead: 1 }
        );
        let msg = sync(&b, &noop).unwrap();
        assert!(msg.starts_with("Pulled 1, pushed 1"), "{msg}");
        let s = snapshot(&b).unwrap();
        assert_eq!((s.ahead, s.behind), (0, 0));
        assert!(b.join("a.txt").exists() && b.join("b.txt").exists());

        // A is now behind: sync pulls (fast-forward) and has nothing to push.
        let msg = sync(&a, &noop).unwrap();
        assert!(msg.starts_with("Pulled 1 on"), "{msg}");
        assert!(a.join("b.txt").exists());

        // Nothing moved: up to date.
        let msg = sync(&a, &noop).unwrap();
        assert!(msg.ends_with("is up to date"), "{msg}");

        // Same line changed on both sides: the rebase stops, nothing is
        // pushed, and the repo is left mid-rebase for the conflict panel.
        write(&a, "f.txt", "from a\n");
        commit(&a, &["f.txt".into()], "a edits f", false).unwrap();
        push(&a, &noop).unwrap();
        write(&b, "f.txt", "from b\n");
        commit(&b, &["f.txt".into()], "b edits f", false).unwrap();
        let before = Repository::open(&remote_dir)
            .unwrap()
            .head()
            .unwrap()
            .target();
        let e = sync(&b, &noop).unwrap_err();
        assert!(e.contains("Rebase stopped"), "{e}");
        assert_eq!(
            Repository::open(&remote_dir)
                .unwrap()
                .head()
                .unwrap()
                .target(),
            before,
            "nothing pushed"
        );
        assert!(snapshot(&b).unwrap().in_progress.is_some());
    }

    #[test]
    fn history_and_commit_diff() {
        let tmp = tempfile::tempdir().unwrap();
        let root = new_repo(tmp.path());
        assert!(
            history(&root, 10).unwrap().is_empty(),
            "unborn repo has no history"
        );
        write(&root, "a.txt", "1\n");
        commit(&root, &["a.txt".into()], "first", false).unwrap();
        write(&root, "a.txt", "1\n2\n");
        write(&root, "b.txt", "b\n");
        commit(
            &root,
            &["a.txt".into(), "b.txt".into()],
            "second\n\nbody text",
            false,
        )
        .unwrap();

        let h = history(&root, 10).unwrap();
        assert_eq!(h.len(), 2);
        assert_eq!(h[0].summary, "second");
        assert!(h[0].message.contains("body text"));
        assert_eq!(h[0].author, "Test");
        assert_eq!(history(&root, 1).unwrap().len(), 1, "limit respected");

        let files = commit_files(&root, &h[0].id).unwrap();
        let mut paths: Vec<_> = files.iter().map(|f| (f.path.as_str(), f.kind)).collect();
        paths.sort_by_key(|p| p.0);
        assert_eq!(
            paths,
            vec![
                ("a.txt", ChangeKind::Modified),
                ("b.txt", ChangeKind::Added)
            ]
        );
        let d = commit_file_diff(&root, &h[0].id, "a.txt").unwrap();
        assert!(
            d.lines
                .iter()
                .any(|l| l.kind == LineKind::Added && l.text == "2")
        );
        // Root commit diffs against the empty tree.
        let files = commit_files(&root, &h[1].id).unwrap();
        assert_eq!(files.len(), 1);
        assert_eq!(files[0].kind, ChangeKind::Added);
    }

    #[test]
    fn undo_and_amend() {
        let tmp = tempfile::tempdir().unwrap();
        let root = new_repo(tmp.path());
        write(&root, "a.txt", "1\n");
        commit(&root, &["a.txt".into()], "first", false).unwrap();
        write(&root, "b.txt", "b\n");
        commit(&root, &["b.txt".into()], "add b\n\ndetails", false).unwrap();

        // Undo keeps the changes and returns the message.
        let msg = undo_last_commit(&root).unwrap();
        assert!(msg.starts_with("add b"));
        assert_eq!(history(&root, 10).unwrap().len(), 1);
        let snap = snapshot(&root).unwrap();
        assert_eq!(snap.changes.len(), 1);
        assert_eq!(snap.changes[0].path, "b.txt");
        assert!(root.join("b.txt").exists());

        // Amend: add b.txt into "first" with a new message.
        commit(&root, &["b.txt".into()], "first, amended", true).unwrap();
        let h = history(&root, 10).unwrap();
        assert_eq!(h.len(), 1);
        assert_eq!(h[0].summary, "first, amended");
        assert_eq!(commit_files(&root, &h[0].id).unwrap().len(), 2);
        // Message-only amend with nothing selected.
        commit(&root, &[], "renamed", true).unwrap();
        assert_eq!(history(&root, 10).unwrap()[0].summary, "renamed");
        assert!(snapshot(&root).unwrap().changes.is_empty());

        // Undoing the very first commit leaves an unborn branch with files intact.
        undo_last_commit(&root).unwrap();
        assert!(history(&root, 10).unwrap().is_empty());
        assert_eq!(snapshot(&root).unwrap().changes.len(), 2);
        assert!(commit(&root, &[], "x", true).is_err(), "nothing to amend");
    }

    #[test]
    fn undo_refuses_pushed_commit() {
        let tmp = tempfile::tempdir().unwrap();
        let remote_dir = tmp.path().join("remote.git");
        Repository::init_bare(&remote_dir).unwrap();
        let a = new_repo(&tmp.path().join("a"));
        Repository::open(&a)
            .unwrap()
            .remote("origin", remote_dir.to_str().unwrap())
            .unwrap();
        write(&a, "f.txt", "1\n");
        commit(&a, &["f.txt".into()], "c1", false).unwrap();
        assert!(!snapshot(&a).unwrap().head_pushed);
        push(&a, &noop).unwrap();
        assert!(snapshot(&a).unwrap().head_pushed);
        assert!(undo_last_commit(&a).is_err());
    }

    #[test]
    fn stash_roundtrip() {
        let tmp = tempfile::tempdir().unwrap();
        let root = new_repo(tmp.path());
        write(&root, "a.txt", "1\n");
        commit(&root, &["a.txt".into()], "init", false).unwrap();
        assert!(stash_save(&root).is_err(), "nothing to stash");

        write(&root, "a.txt", "changed\n");
        write(&root, "new.txt", "new\n");
        stash_save(&root).unwrap();
        let snap = snapshot(&root).unwrap();
        assert!(snap.changes.is_empty(), "stash includes untracked files");
        assert_eq!(snap.stashes.len(), 1);
        assert!(!root.join("new.txt").exists());

        stash_pop(&root, 0).unwrap();
        assert_eq!(fs::read_to_string(root.join("a.txt")).unwrap(), "changed\n");
        assert!(root.join("new.txt").exists());
        assert!(snapshot(&root).unwrap().stashes.is_empty());

        stash_save(&root).unwrap();
        stash_drop(&root, 0).unwrap();
        let snap = snapshot(&root).unwrap();
        assert!(snap.stashes.is_empty() && snap.changes.is_empty());
    }

    #[test]
    fn clone_and_url_helpers() {
        assert_eq!(
            normalize_clone_url(" rust-lang/rust "),
            "https://github.com/rust-lang/rust.git"
        );
        assert_eq!(normalize_clone_url("o/r.git"), "https://github.com/o/r.git");
        assert_eq!(
            normalize_clone_url("git@gitlab.example.com:team/app.git"),
            "git@gitlab.example.com:team/app.git"
        );
        assert_eq!(
            normalize_clone_url("https://x.com/a/b"),
            "https://x.com/a/b"
        );
        assert_eq!(normalize_clone_url("/abs/path"), "/abs/path");
        assert_eq!(repo_name_from_url("https://github.com/o/repo.git"), "repo");
        assert_eq!(repo_name_from_url("git@github.com:o/repo.git"), "repo");
        assert_eq!(repo_name_from_url("https://host/group/sub/proj/"), "proj");

        let tmp = tempfile::tempdir().unwrap();
        let src = new_repo(&tmp.path().join("src"));
        write(&src, "f.txt", "hi\n");
        commit(&src, &["f.txt".into()], "init", false).unwrap();
        let dest = tmp.path().join("out").join("copy");
        fs::create_dir_all(dest.parent().unwrap()).unwrap();
        let path = clone(src.to_str().unwrap(), &dest, &noop).unwrap();
        assert_eq!(fs::read_to_string(path.join("f.txt")).unwrap(), "hi\n");
        assert!(
            clone(src.to_str().unwrap(), &dest, &noop).is_err(),
            "non-empty destination"
        );
    }
}
