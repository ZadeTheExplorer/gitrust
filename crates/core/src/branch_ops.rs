//! Bringing another branch into the current one (merge, rebase) and
//! managing local branches (rename, delete).
//!
//! Merge runs natively through libgit2. Rebase shells out to the user's
//! `git`, because libgit2's rebase skips hooks, `rebase.*` config and
//! already-applied commits, and leaving a half-done rebase in a state that
//! `git rebase --continue` understands matters more than saving a process
//! spawn. When either stops on conflicts the repository is left in the
//! normal git merge/rebase state, so the conflict list, continue and abort
//! (see `conflicts.rs`) and a terminal all see the same thing.

use std::path::Path;

use git2::{BranchType, ErrorCode, Repository, RepositoryState, Status, StatusOptions};

use crate::git_ops::{Result, git_cli};

fn err<E: std::fmt::Display>(e: E) -> String {
    e.to_string()
}

/// Current branch name, refusing detached/unborn HEADs and repos that are
/// already in the middle of a merge, rebase, cherry-pick or revert.
fn ready_branch(repo: &Repository, verb: &str) -> Result<String> {
    if repo.state() != RepositoryState::Clean {
        return Err(format!(
            "Finish or abort the operation in progress before you {verb}"
        ));
    }
    let head = repo
        .head()
        .map_err(|_| "Make a first commit before merging or rebasing".to_string())?;
    if !head.is_branch() {
        return Err(format!("Check out a branch before you {verb}"));
    }
    Ok(head.shorthand().unwrap_or("HEAD").to_string())
}

/// True when tracked files have staged or unstaged changes. Untracked files
/// are fine: git refuses on its own if one would be overwritten.
fn has_tracked_changes(repo: &Repository) -> Result<bool> {
    let mut opts = StatusOptions::new();
    opts.include_untracked(false)
        .include_ignored(false)
        .exclude_submodules(true);
    let statuses = repo.statuses(Some(&mut opts)).map_err(err)?;
    Ok(statuses.iter().any(|e| {
        e.status().intersects(
            Status::INDEX_NEW
                | Status::INDEX_MODIFIED
                | Status::INDEX_DELETED
                | Status::INDEX_RENAMED
                | Status::INDEX_TYPECHANGE
                | Status::WT_MODIFIED
                | Status::WT_DELETED
                | Status::WT_RENAMED
                | Status::WT_TYPECHANGE
                | Status::CONFLICTED,
        )
    }))
}

/// Resolves a local or remote-tracking branch name to its reference.
fn find_any_branch<'r>(repo: &'r Repository, name: &str) -> Result<git2::Reference<'r>> {
    repo.find_branch(name, BranchType::Local)
        .or_else(|_| repo.find_branch(name, BranchType::Remote))
        .map(|b| b.into_reference())
        .map_err(|_| format!("Branch '{name}' not found"))
}

fn conflict_count(repo: &Repository) -> usize {
    repo.index()
        .ok()
        .and_then(|i| i.conflicts().ok().map(|c| c.count()))
        .unwrap_or(0)
}

fn files(n: usize) -> String {
    format!("{n} conflicted file{}", if n == 1 { "" } else { "s" })
}

// ---------------------------------------------------------------------------
// Merge
// ---------------------------------------------------------------------------

/// Merges `name` (local or remote-tracking) into the current branch:
/// fast-forward when possible, otherwise a merge commit. On conflicts the
/// merge is left in progress and `Ok` explains what to do next.
pub fn merge_branch(repo_path: &Path, name: &str) -> Result<String> {
    let repo = Repository::open(repo_path).map_err(err)?;
    let current = ready_branch(&repo, "merge")?;
    if name == current {
        return Err("A branch cannot be merged into itself".into());
    }
    if has_tracked_changes(&repo)? {
        return Err("Commit or stash your changes before merging".into());
    }
    let their_ref = find_any_branch(&repo, name)?;
    let is_remote = their_ref.is_remote();
    let their = repo
        .reference_to_annotated_commit(&their_ref)
        .map_err(err)?;
    let (analysis, _) = repo.merge_analysis(&[&their]).map_err(err)?;

    if analysis.is_up_to_date() {
        return Ok(format!("{current} already contains {name}"));
    }
    if analysis.is_fast_forward() {
        let obj = repo.find_object(their.id(), None).map_err(err)?;
        let mut co = git2::build::CheckoutBuilder::new();
        co.safe();
        repo.checkout_tree(&obj, Some(&mut co)).map_err(|e| {
            if e.code() == ErrorCode::Conflict {
                "Untracked files would be overwritten by the merge. Move or delete them first."
                    .to_string()
            } else {
                err(e)
            }
        })?;
        repo.find_reference(&format!("refs/heads/{current}"))
            .and_then(|mut r| {
                r.set_target(their.id(), &format!("gitrust: merge {name} (fast-forward)"))
            })
            .map_err(err)?;
        return Ok(format!("Fast-forwarded {current} to {name}"));
    }

    let mut co = git2::build::CheckoutBuilder::new();
    co.safe().allow_conflicts(true).conflict_style_merge(true);
    repo.merge(&[&their], None, Some(&mut co)).map_err(err)?;
    let mut index = repo.index().map_err(err)?;
    if index.has_conflicts() {
        return Ok(format!(
            "Merge stopped with {}. Resolve them, then continue.",
            files(conflict_count(&repo))
        ));
    }
    let tree = repo
        .find_tree(index.write_tree().map_err(err)?)
        .map_err(err)?;
    let sig = repo
        .signature()
        .map_err(|_| "Set user.name and user.email in your git config first".to_string())?;
    let ours = repo.head().and_then(|h| h.peel_to_commit()).map_err(err)?;
    let theirs = repo.find_commit(their.id()).map_err(err)?;
    let kind = if is_remote {
        "remote-tracking branch"
    } else {
        "branch"
    };
    let msg = format!("Merge {kind} '{name}' into {current}");
    repo.commit(Some("HEAD"), &sig, &sig, &msg, &tree, &[&ours, &theirs])
        .map_err(err)?;
    repo.cleanup_state().map_err(err)?;
    Ok(format!("Merged {name} into {current}"))
}

// ---------------------------------------------------------------------------
// Rebase
// ---------------------------------------------------------------------------

/// Replays the current branch's own commits on top of `onto`. On conflicts
/// the rebase is left in progress and `Ok` explains what to do next.
pub fn rebase_onto(repo_path: &Path, onto: &str) -> Result<String> {
    let repo = Repository::open(repo_path).map_err(err)?;
    let current = ready_branch(&repo, "rebase")?;
    if onto == current {
        return Err("A branch cannot be rebased onto itself".into());
    }
    // No status scan here (it costs ~100 ms on a 20k-file repo): git
    // refuses a dirty tree itself and that error is translated below.
    let target = find_any_branch(&repo, onto)?
        .peel_to_commit()
        .map_err(err)?
        .id();
    let head = repo
        .head()
        .and_then(|h| h.peel_to_commit())
        .map_err(err)?
        .id();
    let (ahead, behind) = repo.graph_ahead_behind(head, target).map_err(err)?;
    if behind == 0 {
        return Ok(format!("{current} is already based on {onto}"));
    }
    drop(repo);

    // A full ref name (refs/...) can never be mistaken for an option.
    let refname = full_refname(repo_path, onto)?;
    let result = git_cli(repo_path, &["rebase", "--no-autostash", &refname]);
    let repo = Repository::open(repo_path).map_err(err)?;
    if is_rebasing(repo.state()) {
        let n = conflict_count(&repo);
        return Ok(format!(
            "Rebase stopped with {}. Resolve them, then continue.",
            files(n)
        ));
    }
    match result {
        Ok(_) => Ok(format!(
            "Rebased {ahead} commit{} of {current} onto {onto}",
            if ahead == 1 { "" } else { "s" }
        )),
        Err(e) if e.contains("unstaged changes") || e.contains("uncommitted changes") => {
            Err("Commit or stash your changes before rebasing".into())
        }
        Err(e) if e.starts_with("could not run git") => {
            Err(format!("Rebase needs git installed and on your PATH ({e})"))
        }
        Err(e) => Err(e),
    }
}

fn full_refname(repo_path: &Path, name: &str) -> Result<String> {
    let repo = Repository::open(repo_path).map_err(err)?;
    let r = find_any_branch(&repo, name)?;
    r.name()
        .map(str::to_string)
        .map_err(|_| "Branch name is not valid UTF-8".to_string())
}

fn is_rebasing(s: RepositoryState) -> bool {
    matches!(
        s,
        RepositoryState::Rebase
            | RepositoryState::RebaseInteractive
            | RepositoryState::RebaseMerge
            | RepositoryState::ApplyMailboxOrRebase
    )
}

// ---------------------------------------------------------------------------
// Rename / delete
// ---------------------------------------------------------------------------

pub fn rename_branch(repo_path: &Path, old: &str, new: &str) -> Result<String> {
    let new = new.trim();
    if new == old {
        return Ok(format!("{old} is already called that"));
    }
    if !git2::Branch::name_is_valid(new).unwrap_or(false) {
        return Err(format!("'{new}' is not a valid branch name"));
    }
    let repo = Repository::open(repo_path).map_err(err)?;
    if repo.find_branch(new, BranchType::Local).is_ok() {
        return Err(format!("A branch named '{new}' already exists"));
    }
    let mut branch = repo
        .find_branch(old, BranchType::Local)
        .map_err(|_| format!("Local branch '{old}' not found"))?;
    branch.rename(new, false).map_err(err)?;
    Ok(format!("Renamed {old} to {new}"))
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DeleteOutcome {
    Deleted(String),
    /// The branch has commits that are on neither the current branch nor
    /// its own upstream. Nothing was deleted; ask, then retry with `force`.
    Unmerged {
        name: String,
        commits: usize,
    },
}

/// Deletes a local branch. Without `force`, refuses (with
/// [`DeleteOutcome::Unmerged`]) if that would lose commits.
pub fn delete_branch(repo_path: &Path, name: &str, force: bool) -> Result<DeleteOutcome> {
    let repo = Repository::open(repo_path).map_err(err)?;
    let mut branch = repo
        .find_branch(name, BranchType::Local)
        .map_err(|_| format!("Local branch '{name}' not found"))?;
    if branch.is_head() {
        return Err("You can't delete the branch you have checked out".into());
    }
    if !force && let Some(tip) = branch.get().target() {
        let safe_in = |other: Option<git2::Oid>| {
            other.is_some_and(|o| o == tip || repo.graph_descendant_of(o, tip).unwrap_or(false))
        };
        let head = repo.head().ok().and_then(|h| h.target());
        let upstream = branch.upstream().ok().and_then(|u| u.get().target());
        if !safe_in(head) && !safe_in(upstream) {
            let commits = head
                .and_then(|h| repo.graph_ahead_behind(tip, h).ok())
                .map_or(0, |(a, _)| a);
            return Ok(DeleteOutcome::Unmerged {
                name: name.to_string(),
                commits,
            });
        }
    }
    branch.delete().map_err(err)?;
    Ok(DeleteOutcome::Deleted(format!("Deleted branch {name}")))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::git_ops::{checkout_branch, commit, create_branch, snapshot};
    use std::path::PathBuf;

    fn new_repo(dir: &Path) -> PathBuf {
        let repo = Repository::init(dir).unwrap();
        let mut cfg = repo.config().unwrap();
        cfg.set_str("user.name", "Test").unwrap();
        cfg.set_str("user.email", "test@example.com").unwrap();
        cfg.set_str("init.defaultBranch", "main").unwrap();
        cfg.set_bool("commit.gpgsign", false).unwrap();
        dir.to_path_buf()
    }

    fn write(root: &Path, rel: &str, body: &str) {
        let p = root.join(rel);
        if let Some(parent) = p.parent() {
            std::fs::create_dir_all(parent).unwrap();
        }
        std::fs::write(p, body).unwrap();
    }

    fn commit_file(root: &Path, rel: &str, body: &str, msg: &str) {
        write(root, rel, body);
        commit(root, &[rel.to_string()], msg, false).unwrap();
    }

    /// main: a.txt=base; feature branched off with its own commit.
    fn fork(root: &Path) -> String {
        commit_file(root, "a.txt", "base\n", "base");
        let main = snapshot(root).unwrap().head_branch.unwrap();
        create_branch(root, "feature", true).unwrap();
        commit_file(root, "f.txt", "feature\n", "feature work");
        checkout_branch(root, &main, false).unwrap();
        main
    }

    fn head_parents(root: &Path) -> usize {
        let repo = Repository::open(root).unwrap();
        repo.head()
            .unwrap()
            .peel_to_commit()
            .unwrap()
            .parent_count()
    }

    #[test]
    fn merge_fast_forwards_then_reports_up_to_date() {
        let t = tempfile::tempdir().unwrap();
        let root = new_repo(t.path());
        fork(&root);
        let msg = merge_branch(&root, "feature").unwrap();
        assert!(msg.starts_with("Fast-forwarded"), "{msg}");
        assert!(root.join("f.txt").exists());
        assert!(
            merge_branch(&root, "feature")
                .unwrap()
                .contains("already contains")
        );
    }

    #[test]
    fn merge_creates_merge_commit_when_diverged() {
        let t = tempfile::tempdir().unwrap();
        let root = new_repo(t.path());
        let main = fork(&root);
        commit_file(&root, "m.txt", "main\n", "main work");
        let msg = merge_branch(&root, "feature").unwrap();
        assert_eq!(msg, format!("Merged feature into {main}"));
        assert_eq!(head_parents(&root), 2);
        let repo = Repository::open(&root).unwrap();
        assert_eq!(repo.state(), RepositoryState::Clean);
    }

    #[test]
    fn merge_conflict_leaves_merge_in_progress() {
        let t = tempfile::tempdir().unwrap();
        let root = new_repo(t.path());
        let main = fork(&root);
        checkout_branch(&root, "feature", false).unwrap();
        commit_file(&root, "a.txt", "feature side\n", "feature edits a");
        checkout_branch(&root, &main, false).unwrap();
        commit_file(&root, "a.txt", "main side\n", "main edits a");

        let msg = merge_branch(&root, "feature").unwrap();
        assert!(msg.contains("1 conflicted file"), "{msg}");
        let repo = Repository::open(&root).unwrap();
        assert_eq!(repo.state(), RepositoryState::Merge);
        let body = std::fs::read_to_string(root.join("a.txt")).unwrap();
        assert!(
            body.contains("<<<<<<<") && body.contains(">>>>>>>"),
            "{body}"
        );
        // A second merge is refused while this one is open.
        assert!(merge_branch(&root, "feature").is_err());
    }

    #[test]
    fn merge_refuses_dirty_tree_and_self() {
        let t = tempfile::tempdir().unwrap();
        let root = new_repo(t.path());
        let main = fork(&root);
        assert!(merge_branch(&root, &main).is_err());
        write(&root, "a.txt", "dirty\n");
        let e = merge_branch(&root, "feature").unwrap_err();
        assert!(e.contains("Commit or stash"), "{e}");
    }

    #[test]
    fn rebase_replays_commits_onto_branch() {
        let t = tempfile::tempdir().unwrap();
        let root = new_repo(t.path());
        let main = fork(&root);
        commit_file(&root, "m.txt", "main\n", "main work");
        checkout_branch(&root, "feature", false).unwrap();

        let msg = rebase_onto(&root, &main).unwrap();
        assert_eq!(msg, format!("Rebased 1 commit of feature onto {main}"));
        assert_eq!(head_parents(&root), 1);
        assert!(root.join("m.txt").exists() && root.join("f.txt").exists());
        assert!(
            rebase_onto(&root, &main)
                .unwrap()
                .contains("already based on")
        );
        commit_file(&root, "f.txt", "more\n", "more feature");
        checkout_branch(&root, &main, false).unwrap();
        commit_file(&root, "m.txt", "main 2\n", "more main");
        checkout_branch(&root, "feature", false).unwrap();
        write(&root, "f.txt", "dirty\n");
        let e = rebase_onto(&root, &main).unwrap_err();
        assert!(e.contains("Commit or stash"), "{e}");
    }

    #[test]
    fn rebase_conflict_leaves_rebase_in_progress() {
        let t = tempfile::tempdir().unwrap();
        let root = new_repo(t.path());
        let main = fork(&root);
        commit_file(&root, "a.txt", "main side\n", "main edits a");
        checkout_branch(&root, "feature", false).unwrap();
        commit_file(&root, "a.txt", "feature side\n", "feature edits a");

        let msg = rebase_onto(&root, &main).unwrap();
        assert!(msg.contains("1 conflicted file"), "{msg}");
        let repo = Repository::open(&root).unwrap();
        assert!(is_rebasing(repo.state()), "{:?}", repo.state());
        git_cli(&root, &["rebase", "--abort"]).unwrap();
    }

    #[test]
    fn rename_and_delete_branches() {
        let t = tempfile::tempdir().unwrap();
        let root = new_repo(t.path());
        let main = fork(&root);

        assert!(rename_branch(&root, "feature", "bad name").is_err());
        assert!(rename_branch(&root, "feature", &main).is_err());
        rename_branch(&root, "feature", "topic").unwrap();
        let names: Vec<_> = snapshot(&root)
            .unwrap()
            .branches
            .into_iter()
            .map(|b| b.name)
            .collect();
        assert!(names.contains(&"topic".to_string()) && !names.contains(&"feature".to_string()));

        // Current branch can't be deleted.
        assert!(delete_branch(&root, &main, true).is_err());
        // topic has a commit main doesn't: ask first.
        assert_eq!(
            delete_branch(&root, "topic", false).unwrap(),
            DeleteOutcome::Unmerged {
                name: "topic".into(),
                commits: 1
            }
        );
        assert!(matches!(
            delete_branch(&root, "topic", true).unwrap(),
            DeleteOutcome::Deleted(_)
        ));

        // A merged branch goes without asking.
        create_branch(&root, "merged", false).unwrap();
        assert!(matches!(
            delete_branch(&root, "merged", false).unwrap(),
            DeleteOutcome::Deleted(_)
        ));
    }
}
