//! Interactive rebase of unpushed commits: reorder, squash, reword, drop.
//!
//! [`load_plan`] lists the commits on the current branch that are on no
//! remote (oldest first). The UI edits that list, then [`run_plan`] turns
//! it into a `git rebase -i` todo and runs the user's `git`. Using real
//! `git rebase` (not a private re-implementation) means a stop on conflicts
//! leaves the standard `.git/rebase-merge` state, so the user's IDE and
//! terminal understand it, and [`crate::conflicts`] can continue or abort.

use std::fmt::Write as _;
use std::path::Path;
use std::time::Instant;

use git2::{Oid, Repository, RepositoryState};

use crate::conflicts;
use crate::git_ops::{Result, git_cli_env};

/// How many unpushed commits the editor offers at most.
pub const MAX_PLAN: usize = 200;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Action {
    /// Keep the commit (with its message, which may be edited).
    Pick,
    /// Fold the commit's changes into the nearest kept commit above it in
    /// the list (older). Its message is appended to that commit's message.
    Squash,
    /// Remove the commit and its changes.
    Drop,
}

impl Action {
    pub fn label(self) -> &'static str {
        match self {
            Action::Pick => "pick",
            Action::Squash => "squash",
            Action::Drop => "drop",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PlanItem {
    pub id: String,
    pub action: Action,
    /// The commit's original message.
    pub original: String,
    /// Message to use for this commit. Ignored for `Squash` and `Drop`.
    pub message: String,
    pub author: String,
    pub time: i64,
}

impl PlanItem {
    pub fn summary(&self) -> &str {
        self.message.lines().next().unwrap_or("")
    }
    pub fn short_id(&self) -> &str {
        &self.id[..self.id.len().min(7)]
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RebasePlan {
    /// Branch being rewritten.
    pub branch: String,
    /// HEAD when the plan was loaded; the run refuses if it moved.
    pub head: String,
    /// Parent of the oldest item, or `None` when the oldest item is the
    /// repository's root commit.
    pub base: Option<String>,
    /// Oldest first, which is the order `git rebase` applies them in.
    pub items: Vec<PlanItem>,
    /// Why the list stops where it does, for the UI (e.g. a merge commit).
    pub limit_note: Option<String>,
    /// Time spent building the plan, in milliseconds.
    pub load_ms: u128,
}

impl RebasePlan {
    /// True when the plan would change nothing.
    pub fn is_noop(&self, original: &RebasePlan) -> bool {
        self.items == original.items
    }

    /// Checks the plan can run; returns a user-facing reason if not.
    pub fn validate(&self) -> Result<()> {
        match self.items.iter().find(|i| i.action != Action::Drop) {
            Some(first) if first.action == Action::Squash => Err(
                "The oldest kept commit cannot be squashed: there is nothing to squash it into"
                    .into(),
            ),
            _ => Ok(()),
        }
    }

    /// Marks `idx` as squashed into the commit above it and appends its
    /// message to that commit's message, the way `git rebase` would.
    pub fn squash(&mut self, idx: usize) {
        let Some(target) = (0..idx)
            .rev()
            .find(|&i| self.items[i].action == Action::Pick)
        else {
            return;
        };
        let msg = self.items[idx].message.trim_end().to_string();
        let into = &mut self.items[target].message;
        if !msg.is_empty() && !into.contains(&msg) {
            *into = format!("{}\n\n{}\n", into.trim_end(), msg);
        }
        self.items[idx].action = Action::Squash;
    }

    /// Moves an item one step; `up` means older (towards the base).
    pub fn move_item(&mut self, idx: usize, up: bool) -> Option<usize> {
        let to = if up { idx.checked_sub(1)? } else { idx + 1 };
        if to >= self.items.len() {
            return None;
        }
        self.items.swap(idx, to);
        Some(to)
    }
}

fn commit_message(c: &git2::Commit) -> String {
    String::from_utf8_lossy(c.message_bytes()).into_owned()
}

/// Lists the current branch's commits that are not on any remote branch,
/// oldest first, stopping at the first merge commit.
pub fn load_plan(repo_path: &Path) -> Result<RebasePlan> {
    let started = Instant::now();
    let repo = Repository::open(repo_path).map_err(|e| e.to_string())?;
    if repo.state() != RepositoryState::Clean {
        return Err("Finish the merge or rebase in progress first".into());
    }
    let head = repo.head().map_err(|e| e.to_string())?;
    if !head.is_branch() {
        return Err("Check out a branch first (HEAD is detached)".into());
    }
    let branch = head.shorthand().unwrap_or("HEAD").to_string();
    let head_oid = head.target().ok_or("HEAD has no commit")?;

    let mut walk = repo.revwalk().map_err(|e| e.to_string())?;
    walk.push(head_oid).map_err(|e| e.to_string())?;
    // Anything reachable from a remote branch is shared history.
    let _ = walk.hide_glob("refs/remotes/*");
    walk.simplify_first_parent().map_err(|e| e.to_string())?;
    walk.set_sorting(git2::Sort::TOPOLOGICAL)
        .map_err(|e| e.to_string())?;

    let mut newest_first = Vec::new();
    let mut limit_note = None;
    let mut base: Option<Oid> = None;
    for oid in walk {
        let oid = oid.map_err(|e| e.to_string())?;
        let c = repo.find_commit(oid).map_err(|e| e.to_string())?;
        if c.parent_count() > 1 {
            limit_note = Some(format!(
                "Stops at merge commit {}; older commits cannot be edited here",
                &oid.to_string()[..7]
            ));
            base = Some(oid);
            break;
        }
        if newest_first.len() == MAX_PLAN {
            limit_note = Some(format!("Showing the newest {MAX_PLAN} unpushed commits"));
            base = Some(oid);
            break;
        }
        base = c.parent_id(0).ok();
        let author = c.author();
        newest_first.push(PlanItem {
            id: oid.to_string(),
            action: Action::Pick,
            original: commit_message(&c),
            message: commit_message(&c),
            author: author.name().unwrap_or("").to_string(),
            time: author.when().seconds(),
        });
    }
    if newest_first.is_empty() && limit_note.is_none() {
        limit_note = Some("Every commit on this branch is already pushed".into());
    }
    newest_first.reverse();
    Ok(RebasePlan {
        branch,
        head: head_oid.to_string(),
        base: if newest_first.is_empty() {
            None
        } else {
            base.map(|o| o.to_string())
        },
        items: newest_first,
        limit_note,
        load_ms: started.elapsed().as_millis(),
    })
}

/// Builds the `git rebase -i` todo. Squashed commits become `fixup` lines
/// and any changed message is applied by an `exec git commit --amend` that
/// reads it from a file written next to the todo, so no editor ever opens
/// and messages never pass through shell quoting.
fn build_todo(plan: &RebasePlan, msg_dir: &str) -> (String, Vec<(String, String)>) {
    let mut todo = String::new();
    let mut messages = Vec::new();
    let items = &plan.items;
    let mut i = 0;
    while i < items.len() {
        let item = &items[i];
        match item.action {
            Action::Drop => {
                let _ = writeln!(todo, "drop {}", item.id);
                i += 1;
            }
            // Only reachable for a squash with no pick above it, which
            // `validate` rejects; keep it as a pick rather than lose it.
            Action::Pick | Action::Squash => {
                let _ = writeln!(todo, "pick {}", item.id);
                let mut squashed = false;
                let mut j = i + 1;
                while j < items.len() && items[j].action != Action::Pick {
                    let verb = if items[j].action == Action::Drop {
                        "drop"
                    } else {
                        "fixup"
                    };
                    squashed |= items[j].action == Action::Squash;
                    let _ = writeln!(todo, "{verb} {}", items[j].id);
                    j += 1;
                }
                if squashed || item.message != item.original {
                    let name = format!("msg-{}", messages.len());
                    let _ = writeln!(
                        todo,
                        "exec git commit --amend --allow-empty --no-verify --quiet --cleanup=strip -F \"$(git rev-parse --git-path {msg_dir}/{name})\""
                    );
                    messages.push((name, item.message.clone()));
                }
                i = j;
            }
        }
    }
    if todo.is_empty() {
        todo.push_str("noop\n");
    }
    (todo, messages)
}

/// Runs the plan. Returns a summary with the time taken. When git stops on
/// conflicts the result is still `Ok`, and the snapshot's `in_progress`
/// tells the UI to show the conflict list.
pub fn run_plan(repo_path: &Path, plan: &RebasePlan) -> Result<String> {
    let started = Instant::now();
    plan.validate()?;
    let repo = Repository::open(repo_path).map_err(|e| e.to_string())?;
    if repo.state() != RepositoryState::Clean {
        return Err("Finish the merge or rebase in progress first".into());
    }
    let head = repo
        .head()
        .ok()
        .and_then(|h| h.target())
        .map(|o| o.to_string());
    if head.as_deref() != Some(plan.head.as_str()) {
        return Err("The branch changed since the list was loaded; reload and try again".into());
    }

    const MSG_DIR: &str = "gitrust-rebase";
    let dir = repo.path().join(MSG_DIR);
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    let (todo, messages) = build_todo(plan, MSG_DIR);
    for (name, msg) in &messages {
        std::fs::write(dir.join(name), msg).map_err(|e| e.to_string())?;
    }
    let todo_path = dir.join("todo");
    std::fs::write(&todo_path, &todo).map_err(|e| e.to_string())?;
    drop(repo);

    // git calls the sequence editor as `<editor> <todo file>`; copying our
    // todo over git's file is the whole "edit". Forward slashes keep the
    // path intact inside sh on Windows too.
    let todo_str = todo_path.to_string_lossy().replace('\\', "/");
    let base = plan.base.clone();
    let mut args = vec![
        "-c",
        "rebase.abbreviateCommands=false",
        "-c",
        "rebase.missingCommitsCheck=ignore",
        "-c",
        "rebase.updateRefs=false",
        "rebase",
        "-i",
        "--autostash",
        "--no-rebase-merges",
    ];
    match &base {
        Some(b) => args.push(b),
        None => args.push("--root"),
    }
    let env = [
        ("GITRUST_TODO", todo_str.as_str()),
        ("GIT_SEQUENCE_EDITOR", "cp \"$GITRUST_TODO\""),
        ("GIT_EDITOR", "true"),
    ];
    let result = git_cli_env(repo_path, &args, &env);
    let ms = started.elapsed().as_millis();

    let stopped = conflicts::conflict_state(repo_path).ok().flatten();
    match (result, stopped) {
        (result, Some(state)) if state.op == conflicts::InProgress::Rebase => {
            if state.files.is_empty() {
                // Stopped for another reason (e.g. a failing commit hook).
                Err(format!(
                    "Rebase paused: {}. Continue or abort it",
                    result.err().unwrap_or_default()
                ))
            } else {
                Ok(format!(
                    "Rebase stopped: {} conflicted file(s). Resolve them, then continue ({ms} ms)",
                    state.files.len()
                ))
            }
        }
        (Ok(_), _) => {
            let _ = std::fs::remove_dir_all(&dir);
            let kept = plan
                .items
                .iter()
                .filter(|i| i.action == Action::Pick)
                .count();
            Ok(format!(
                "Rewrote {} commit(s) into {kept} in {ms} ms",
                plan.items.len()
            ))
        }
        (Err(e), _) => Err(e),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;

    fn git(dir: &Path, args: &[&str]) -> String {
        let out = Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(args)
            .env("GIT_AUTHOR_NAME", "T")
            .env("GIT_AUTHOR_EMAIL", "t@example.com")
            .env("GIT_COMMITTER_NAME", "T")
            .env("GIT_COMMITTER_EMAIL", "t@example.com")
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).into_owned()
    }

    fn setup(n: usize) -> tempfile::TempDir {
        let t = tempfile::tempdir().unwrap();
        let d = t.path();
        git(d, &["init", "-q", "-b", "main"]);
        git(d, &["config", "user.name", "T"]);
        git(d, &["config", "user.email", "t@example.com"]);
        for i in 0..n {
            std::fs::write(d.join(format!("f{i}.txt")), format!("{i}\n")).unwrap();
            git(d, &["add", "."]);
            git(d, &["commit", "-q", "-m", &format!("c{i}")]);
        }
        t
    }

    fn log(d: &Path) -> Vec<String> {
        git(d, &["log", "--format=%s", "--reverse"])
            .lines()
            .map(str::to_string)
            .collect()
    }

    #[test]
    fn plan_lists_unpushed_oldest_first_and_hides_remote() {
        let t = setup(4);
        let d = t.path();
        // Pretend c0..c1 are pushed.
        git(d, &["update-ref", "refs/remotes/origin/main", "HEAD~2"]);
        let plan = load_plan(d).unwrap();
        let subjects: Vec<_> = plan.items.iter().map(|i| i.summary().to_string()).collect();
        assert_eq!(subjects, ["c2", "c3"]);
        assert!(plan.base.is_some());
    }

    #[test]
    fn reorder_squash_reword_drop() {
        let t = setup(5);
        let d = t.path();
        git(d, &["update-ref", "refs/remotes/origin/main", "HEAD~4"]);
        let mut plan = load_plan(d).unwrap(); // c1 c2 c3 c4
        plan.items[0].message = "first, reworded\n".into();
        plan.squash(1); // c2 into c1
        plan.items[2].action = Action::Drop; // c3
        plan.move_item(3, true); // c4 above (dropped) c3
        run_plan(d, &plan).unwrap();
        assert_eq!(log(d), ["c0", "first, reworded", "c4"]);
        let body = git(d, &["log", "-1", "--format=%B", "HEAD~1"]);
        assert!(body.contains("c2"), "squashed message kept: {body}");
        // c2's file arrived via the squash, c3's is gone.
        assert!(d.join("f2.txt").exists());
        assert!(!d.join("f3.txt").exists());
        assert!(conflicts::conflict_state(d).unwrap().is_none());
        // Index and work tree match the new tip exactly.
        assert_eq!(git(d, &["status", "--porcelain"]), "");
        assert_eq!(git(d, &["rev-parse", "ORIG_HEAD"]).trim().len(), 40);
        assert_eq!(git(d, &["log", "-1", "--format=%an", "HEAD~1"]).trim(), "T");
    }

    #[test]
    fn whole_history_from_root_with_dirty_tree() {
        let t = setup(2);
        let d = t.path();
        std::fs::write(d.join("dirty.txt"), "wip").unwrap();
        std::fs::write(d.join("f0.txt"), "changed\n").unwrap();
        let mut plan = load_plan(d).unwrap();
        assert_eq!(plan.base, None);
        plan.move_item(1, true);
        run_plan(d, &plan).unwrap();
        assert_eq!(log(d), ["c1", "c0"]);
        assert_eq!(
            std::fs::read_to_string(d.join("f0.txt")).unwrap(),
            "changed\n"
        );
    }

    #[test]
    fn conflict_stops_then_abort_restores() {
        let t = setup(1);
        let d = t.path();
        for v in ["a", "b"] {
            std::fs::write(d.join("f0.txt"), format!("{v}\n")).unwrap();
            git(d, &["commit", "-q", "-am", v]);
        }
        let before = git(d, &["rev-parse", "HEAD"]);
        let mut plan = load_plan(d).unwrap(); // c0 a b
        let n = plan.items.len();
        plan.move_item(n - 1, true); // b before a: conflicts
        let msg = run_plan(d, &plan).unwrap();
        assert!(msg.contains("conflicted"), "{msg}");
        let state = conflicts::conflict_state(d).unwrap().unwrap();
        assert_eq!(state.op, conflicts::InProgress::Rebase);
        assert_eq!(state.files.len(), 1);
        assert!(!state.files[0].resolved);
        assert!(conflicts::continue_op(d).is_err(), "markers still present");
        conflicts::abort_op(d).unwrap();
        assert_eq!(git(d, &["rev-parse", "HEAD"]), before);
    }

    #[test]
    fn conflict_resolved_then_continue_finishes() {
        let t = setup(1);
        let d = t.path();
        for v in ["a", "b"] {
            std::fs::write(d.join("f0.txt"), format!("{v}\n")).unwrap();
            git(d, &["commit", "-q", "-am", v]);
        }
        let mut plan = load_plan(d).unwrap();
        let n = plan.items.len();
        plan.items[n - 1].message = "b2\n".into();
        plan.move_item(n - 1, true);
        run_plan(d, &plan).unwrap();
        // Resolve every stop by taking "resolved" until the rebase ends.
        for _ in 0..4 {
            let Some(state) = conflicts::conflict_state(d).unwrap() else {
                break;
            };
            for f in &state.files {
                std::fs::write(d.join(&f.path), "resolved\n").unwrap();
            }
            let st = conflicts::conflict_state(d).unwrap().unwrap();
            assert!(st.files.iter().all(|f| f.resolved));
            conflicts::continue_op(d).unwrap();
        }
        assert!(conflicts::conflict_state(d).unwrap().is_none());
        let subjects = log(d);
        assert_eq!(
            subjects[1], "b2",
            "reword survives a conflict stop: {subjects:?}"
        );
    }

    #[test]
    fn modify_delete_conflict_needs_mark_resolved() {
        let t = setup(1);
        let d = t.path();
        std::fs::write(d.join("new.txt"), "a\n").unwrap();
        git(d, &["add", "."]);
        git(d, &["commit", "-q", "-m", "add new"]);
        std::fs::write(d.join("new.txt"), "b\n").unwrap();
        git(d, &["commit", "-q", "-am", "edit new"]);
        let mut plan = load_plan(d).unwrap(); // c0, add new, edit new
        plan.items[1].action = Action::Drop; // edit applies to a missing file
        run_plan(d, &plan).unwrap();
        let st = conflicts::conflict_state(d).unwrap().unwrap();
        assert_eq!(st.files[0].kind, conflicts::ConflictKind::DeletedByOne);
        assert!(!st.files[0].resolved, "no markers, but not resolved yet");
        conflicts::mark_resolved(d, "new.txt").unwrap();
        conflicts::continue_op(d).unwrap();
        assert!(conflicts::conflict_state(d).unwrap().is_none());
        assert_eq!(std::fs::read_to_string(d.join("new.txt")).unwrap(), "b\n");
    }

    #[test]
    fn rejects_squash_without_target_and_stale_head() {
        let t = setup(2);
        let d = t.path();
        let mut plan = load_plan(d).unwrap();
        plan.items[0].action = Action::Squash;
        assert!(run_plan(d, &plan).is_err());
        let mut plan = load_plan(d).unwrap();
        plan.head = "0".repeat(40);
        plan.move_item(1, true);
        assert!(run_plan(d, &plan).is_err());
    }
}
