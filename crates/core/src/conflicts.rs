//! Operations that can stop half-way on conflicts (merge, rebase,
//! cherry-pick, revert): what is in progress, which files conflict, and
//! continue / abort. Shared by every feature that can leave the repository
//! in such a state, so both UIs show one conflict panel.
//!
//! Resolution itself happens in the user's IDE (see [`crate::ide`]);
//! gitrust only lists the files and drives `--continue` / `--abort`.

use std::path::Path;

use git2::{Repository, RepositoryState};

use crate::git_ops::{Result, git_cli_env};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InProgress {
    Merge,
    Rebase,
    CherryPick,
    Revert,
}

impl InProgress {
    pub fn label(self) -> &'static str {
        match self {
            InProgress::Merge => "Merge",
            InProgress::Rebase => "Rebase",
            InProgress::CherryPick => "Cherry-pick",
            InProgress::Revert => "Revert",
        }
    }

    fn git_command(self) -> &'static str {
        match self {
            InProgress::Merge => "merge",
            InProgress::Rebase => "rebase",
            InProgress::CherryPick => "cherry-pick",
            InProgress::Revert => "revert",
        }
    }

    fn from_state(state: RepositoryState) -> Option<Self> {
        Some(match state {
            RepositoryState::Merge => InProgress::Merge,
            RepositoryState::Rebase
            | RepositoryState::RebaseInteractive
            | RepositoryState::RebaseMerge => InProgress::Rebase,
            RepositoryState::CherryPick | RepositoryState::CherryPickSequence => {
                InProgress::CherryPick
            }
            RepositoryState::Revert | RepositoryState::RevertSequence => InProgress::Revert,
            _ => return None,
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ConflictKind {
    /// Both sides changed the file; git wrote conflict markers.
    Content,
    /// One side changed the file, the other deleted it. No markers are
    /// written, so the user must say when it is resolved.
    DeletedByOne,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConflictFile {
    /// Repository-relative path with `/` separators.
    pub path: String,
    pub kind: ConflictKind,
    /// A content conflict whose work-tree file no longer has markers.
    /// Continue stages it as it is. Always false for `DeletedByOne` until
    /// the user marks it resolved (see [`mark_resolved`]).
    pub resolved: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConflictState {
    pub op: InProgress,
    /// Files still conflicted in the index, sorted. Empty means the stop
    /// was not caused by a conflict (or everything is staged) and the
    /// operation can continue.
    pub files: Vec<ConflictFile>,
}

impl ConflictState {
    pub fn unresolved(&self) -> usize {
        self.files.iter().filter(|f| !f.resolved).count()
    }
}

/// What is in progress, from an already open repository. Cheap: reads the
/// repository state and the index conflict entries only, so the snapshot
/// can call it on every refresh.
pub fn conflict_state_of(repo: &Repository) -> Option<ConflictState> {
    let op = InProgress::from_state(repo.state())?;
    let workdir = repo.workdir();
    let files = conflicted_paths(repo)
        .into_iter()
        .map(|(path, kind)| ConflictFile {
            resolved: kind == ConflictKind::Content
                && workdir.is_none_or(|w| !has_markers(&w.join(&path))),
            path,
            kind,
        })
        .collect();
    Some(ConflictState { op, files })
}

pub fn conflict_state(repo_path: &Path) -> Result<Option<ConflictState>> {
    let repo = Repository::open(repo_path).map_err(|e| e.to_string())?;
    Ok(conflict_state_of(&repo))
}

fn conflicted_paths(repo: &Repository) -> Vec<(String, ConflictKind)> {
    let Ok(index) = repo.index() else {
        return Vec::new();
    };
    if !index.has_conflicts() {
        return Vec::new();
    }
    let mut out: Vec<(String, ConflictKind)> = index
        .conflicts()
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|c| {
            let kind = if c.our.is_some() && c.their.is_some() {
                ConflictKind::Content
            } else {
                ConflictKind::DeletedByOne
            };
            let entry = c.our.or(c.their).or(c.ancestor)?;
            Some((
                String::from_utf8_lossy(&entry.path).replace('\\', "/"),
                kind,
            ))
        })
        .collect();
    out.sort_by(|a, b| a.0.cmp(&b.0));
    out.dedup_by(|a, b| a.0 == b.0);
    out
}

/// Files bigger than this are not scanned for markers (treated as resolved),
/// so one huge generated file cannot stall a refresh.
const MAX_SCAN_BYTES: u64 = 16 * 1024 * 1024;

/// True when a work-tree file still has conflict markers. Streams the file
/// line by line and stops at the first marker.
fn has_markers(path: &Path) -> bool {
    use std::io::{BufRead, BufReader};
    let Ok(file) = std::fs::File::open(path) else {
        return false; // deleted: resolved as a deletion
    };
    if file
        .metadata()
        .map(|m| m.len() > MAX_SCAN_BYTES)
        .unwrap_or(false)
    {
        return false;
    }
    let mut reader = BufReader::new(file);
    let mut line = Vec::new();
    loop {
        line.clear();
        match reader.read_until(b'\n', &mut line) {
            Ok(0) | Err(_) => return false,
            Ok(_) => {
                if line.starts_with(b"<<<<<<<") || line.starts_with(b">>>>>>>") {
                    let rest = &line[7..];
                    if rest.is_empty() || matches!(rest[0], b' ' | b'\n' | b'\r') {
                        return true;
                    }
                }
            }
        }
    }
}

/// Marks the conflicted files resolved (staging them as they are in the
/// work tree) and continues the operation. Refuses while any file still has
/// conflict markers, so an unedited file is never committed by accident.
pub fn continue_op(repo_path: &Path) -> Result<String> {
    let repo = Repository::open(repo_path).map_err(|e| e.to_string())?;
    let Some(state) = conflict_state_of(&repo) else {
        return Err("Nothing to continue".into());
    };
    let workdir = repo
        .workdir()
        .ok_or_else(|| "Bare repositories are not supported".to_string())?;
    let unresolved: Vec<&str> = state
        .files
        .iter()
        .filter(|f| !f.resolved)
        .map(|f| f.path.as_str())
        .collect();
    if !unresolved.is_empty() {
        return Err(format!(
            "Still has conflict markers: {}",
            unresolved.join(", ")
        ));
    }
    if !state.files.is_empty() {
        let mut index = repo.index().map_err(|e| e.to_string())?;
        for f in &state.files {
            let p = Path::new(&f.path);
            if workdir.join(p).exists() {
                index.add_path(p).map_err(|e| e.to_string())?;
            } else {
                index.remove_path(p).map_err(|e| e.to_string())?;
            }
        }
        index.write().map_err(|e| e.to_string())?;
    }
    drop(repo);
    // Older git has no `merge --continue`; committing finishes a merge.
    let args: &[&str] = match state.op {
        InProgress::Merge => &["commit", "--no-edit"],
        op => &[op.git_command(), "--continue"],
    };
    match git_cli_env(repo_path, args, &[("GIT_EDITOR", "true")]) {
        Ok(_) => Ok(format!("{} continued", state.op.label())),
        Err(e) => {
            // Stopping again on the next conflicting commit is not an error.
            if let Ok(Some(next)) = conflict_state(repo_path)
                && !next.files.is_empty()
            {
                Ok(format!(
                    "{} stopped again: {} conflicted file(s)",
                    next.op.label(),
                    next.files.len()
                ))
            } else {
                Err(e)
            }
        }
    }
}

/// Stages one conflicted file as it is in the work tree (or as deleted if
/// it is gone), which tells git it is resolved. Needed for modify/delete
/// conflicts, and as an override when marker detection is wrong.
pub fn mark_resolved(repo_path: &Path, path: &str) -> Result<String> {
    let repo = Repository::open(repo_path).map_err(|e| e.to_string())?;
    let workdir = repo
        .workdir()
        .ok_or_else(|| "Bare repositories are not supported".to_string())?
        .to_path_buf();
    let mut index = repo.index().map_err(|e| e.to_string())?;
    let p = Path::new(path);
    let kept = workdir.join(p).exists();
    if kept {
        index.add_path(p).map_err(|e| e.to_string())?;
    } else {
        index.remove_path(p).map_err(|e| e.to_string())?;
    }
    index.write().map_err(|e| e.to_string())?;
    Ok(format!(
        "Marked {path} resolved ({})",
        if kept { "kept" } else { "deleted" }
    ))
}

/// Aborts the operation and puts the branch back where it started.
pub fn abort_op(repo_path: &Path) -> Result<String> {
    let Some(state) = conflict_state(repo_path)? else {
        return Err("Nothing to abort".into());
    };
    git_cli_env(
        repo_path,
        &[state.op.git_command(), "--abort"],
        &[("GIT_EDITOR", "true")],
    )?;
    Ok(format!("{} aborted", state.op.label()))
}
