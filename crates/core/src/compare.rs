//! Branch comparison: commits on each side, changed files with line counts,
//! and per-file diffs between two refs.
//!
//! Like a pull request view, files are diffed from the merge base to the
//! compare ref ("three dot"), so changes that only landed on the base branch
//! do not show up as removals.

use std::path::Path;

use git2::{Delta, DiffFindOptions, DiffOptions, Oid, Repository, Sort};

use crate::git_ops::{ChangeKind, FileDiff, Result, collect_file_diff};

/// Commits listed per side are capped; `*_truncated` says when more exist.
pub const MAX_COMPARE_COMMITS: usize = 2_000;

#[derive(Clone, Debug)]
pub struct CommitInfo {
    pub id: String,
    pub short_id: String,
    pub summary: String,
    pub author: String,
    /// Seconds since the Unix epoch.
    pub time: i64,
}

#[derive(Clone, Debug)]
pub struct FileStat {
    pub path: String,
    /// Previous path for renames.
    pub old_path: Option<String>,
    pub kind: ChangeKind,
    pub additions: usize,
    pub deletions: usize,
    pub binary: bool,
}

#[derive(Clone, Debug, Default)]
pub struct Comparison {
    pub base: String,
    pub head: String,
    /// Short id of the merge base, if the branches share history.
    pub merge_base: Option<String>,
    /// Commits on `head` that are not on `base`, newest first.
    pub ahead: Vec<CommitInfo>,
    pub ahead_truncated: bool,
    /// Commits on `base` that are not on `head`, newest first.
    pub behind: Vec<CommitInfo>,
    pub behind_truncated: bool,
    pub files: Vec<FileStat>,
    pub additions: usize,
    pub deletions: usize,
}

fn err<E: std::fmt::Display>(e: E) -> String {
    e.to_string()
}

fn resolve(repo: &Repository, spec: &str) -> Result<Oid> {
    let obj = repo
        .revparse_single(spec)
        .map_err(|e| format!("Unknown ref `{spec}`: {}", e.message()))?;
    Ok(obj.peel_to_commit().map_err(err)?.id())
}

fn commits_between(repo: &Repository, include: Oid, hide: Oid) -> Result<(Vec<CommitInfo>, bool)> {
    let mut walk = repo.revwalk().map_err(err)?;
    walk.set_sorting(Sort::TOPOLOGICAL | Sort::TIME)
        .map_err(err)?;
    walk.push(include).map_err(err)?;
    walk.hide(hide).map_err(err)?;
    let mut out = Vec::new();
    for oid in walk {
        if out.len() >= MAX_COMPARE_COMMITS {
            return Ok((out, true));
        }
        let oid = oid.map_err(err)?;
        let c = repo.find_commit(oid).map_err(err)?;
        let id = oid.to_string();
        out.push(CommitInfo {
            short_id: id[..7.min(id.len())].to_string(),
            id,
            summary: c.summary().ok().flatten().unwrap_or("").to_string(),
            author: c.author().name().unwrap_or("").to_string(),
            time: c.time().seconds(),
        });
    }
    Ok((out, false))
}

/// The tree to diff from: the merge base when there is one, else `base`.
fn from_tree<'r>(
    repo: &'r Repository,
    base: Oid,
    head: Oid,
) -> Result<(git2::Tree<'r>, Option<Oid>)> {
    let mb = repo.merge_base(base, head).ok();
    let from = mb.unwrap_or(base);
    Ok((
        repo.find_commit(from).map_err(err)?.tree().map_err(err)?,
        mb,
    ))
}

fn kind_of(d: Delta) -> ChangeKind {
    match d {
        Delta::Added | Delta::Untracked | Delta::Copied => ChangeKind::Added,
        Delta::Deleted => ChangeKind::Deleted,
        Delta::Renamed => ChangeKind::Renamed,
        Delta::Typechange => ChangeKind::TypeChange,
        Delta::Conflicted => ChangeKind::Conflicted,
        _ => ChangeKind::Modified,
    }
}

/// Compares `head` against `base` (any revspec: branch, remote branch, tag, sha).
pub fn compare(repo_path: &Path, base: &str, head: &str) -> Result<Comparison> {
    let repo = Repository::open(repo_path).map_err(err)?;
    let base_id = resolve(&repo, base)?;
    let head_id = resolve(&repo, head)?;

    let (ahead, ahead_truncated) = commits_between(&repo, head_id, base_id)?;
    let (behind, behind_truncated) = commits_between(&repo, base_id, head_id)?;

    let (from, mb) = from_tree(&repo, base_id, head_id)?;
    let to = repo
        .find_commit(head_id)
        .map_err(err)?
        .tree()
        .map_err(err)?;
    let mut opts = DiffOptions::new();
    opts.context_lines(0);
    let mut diff = repo
        .diff_tree_to_tree(Some(&from), Some(&to), Some(&mut opts))
        .map_err(err)?;
    let mut find = DiffFindOptions::new();
    find.renames(true);
    diff.find_similar(Some(&mut find)).map_err(err)?;

    let mut files = Vec::with_capacity(diff.deltas().len());
    let (mut additions, mut deletions) = (0, 0);
    for idx in 0..diff.deltas().len() {
        let delta = diff.get_delta(idx).expect("delta index in range");
        let new_path = delta
            .new_file()
            .path()
            .map(|p| p.to_string_lossy().into_owned());
        let old_path = delta
            .old_file()
            .path()
            .map(|p| p.to_string_lossy().into_owned());
        let path = new_path.clone().or(old_path.clone()).unwrap_or_default();
        let mut stat = FileStat {
            old_path: (delta.status() == Delta::Renamed).then(|| old_path.unwrap_or_default()),
            path,
            kind: kind_of(delta.status()),
            additions: 0,
            deletions: 0,
            binary: delta.flags().is_binary(),
        };
        if let Ok(Some(patch)) = git2::Patch::from_diff(&diff, idx) {
            if patch.delta().flags().is_binary() {
                stat.binary = true;
            } else if let Ok((_, a, d)) = patch.line_stats() {
                stat.additions = a;
                stat.deletions = d;
            }
        }
        additions += stat.additions;
        deletions += stat.deletions;
        files.push(stat);
    }

    Ok(Comparison {
        base: base.to_string(),
        head: head.to_string(),
        merge_base: mb.map(|o| o.to_string()[..7].to_string()),
        ahead,
        ahead_truncated,
        behind,
        behind_truncated,
        files,
        additions,
        deletions,
    })
}

/// Diff of one file between the merge base of `base`/`head` and `head`.
/// `old_path` should be given for renames so both sides are matched.
pub fn compare_file_diff(
    repo_path: &Path,
    base: &str,
    head: &str,
    path: &str,
    old_path: Option<&str>,
) -> Result<FileDiff> {
    let repo = Repository::open(repo_path).map_err(err)?;
    let base_id = resolve(&repo, base)?;
    let head_id = resolve(&repo, head)?;
    let (from, _) = from_tree(&repo, base_id, head_id)?;
    let to = repo
        .find_commit(head_id)
        .map_err(err)?
        .tree()
        .map_err(err)?;
    let mut opts = DiffOptions::new();
    opts.pathspec(path)
        .disable_pathspec_match(true)
        .context_lines(3);
    if let Some(old) = old_path {
        opts.pathspec(old);
    }
    let mut diff = repo
        .diff_tree_to_tree(Some(&from), Some(&to), Some(&mut opts))
        .map_err(err)?;
    if old_path.is_some() {
        let mut find = DiffFindOptions::new();
        find.renames(true);
        diff.find_similar(Some(&mut find)).map_err(err)?;
    }
    collect_file_diff(&diff, path)
}

/// A sensible default base branch: `origin/HEAD`'s target, else the first
/// of main/master/develop/trunk that exists locally or on origin.
pub fn default_base(repo_path: &Path) -> Option<String> {
    let repo = Repository::open(repo_path).ok()?;
    if let Ok(r) = repo.find_reference("refs/remotes/origin/HEAD")
        && let Ok(Some(t)) = r.symbolic_target()
    {
        return Some(t.trim_start_matches("refs/remotes/").to_string());
    }
    for name in ["main", "master", "develop", "trunk"] {
        if repo.find_branch(name, git2::BranchType::Local).is_ok() {
            return Some(name.to_string());
        }
        let remote = format!("origin/{name}");
        if repo.find_branch(&remote, git2::BranchType::Remote).is_ok() {
            return Some(remote);
        }
    }
    None
}

/// Commits reachable from HEAD, newest first (for a simple log view).
pub fn log(repo_path: &Path, limit: usize) -> Result<Vec<CommitInfo>> {
    let repo = Repository::open(repo_path).map_err(err)?;
    let head = match repo.head() {
        Ok(h) => h.peel_to_commit().map_err(err)?.id(),
        Err(_) => return Ok(Vec::new()),
    };
    let mut walk = repo.revwalk().map_err(err)?;
    walk.set_sorting(Sort::TOPOLOGICAL | Sort::TIME)
        .map_err(err)?;
    walk.push(head).map_err(err)?;
    let mut out = Vec::new();
    for oid in walk.take(limit) {
        let oid = oid.map_err(err)?;
        let c = repo.find_commit(oid).map_err(err)?;
        let id = oid.to_string();
        out.push(CommitInfo {
            short_id: id[..7].to_string(),
            id,
            summary: c.summary().ok().flatten().unwrap_or("").to_string(),
            author: c.author().name().unwrap_or("").to_string(),
            time: c.time().seconds(),
        });
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::git_ops::{checkout_branch, commit, create_branch, init};
    use std::fs;
    use std::path::PathBuf;

    fn repo_with_main(dir: &Path) -> PathBuf {
        let root = init(dir).unwrap();
        let repo = Repository::open(&root).unwrap();
        let mut cfg = repo.config().unwrap();
        cfg.set_str("user.name", "Test").unwrap();
        cfg.set_str("user.email", "t@example.com").unwrap();
        fs::write(root.join("a.txt"), "1\n2\n3\n").unwrap();
        fs::write(
            root.join("old.txt"),
            "keep this content around\nline two\nline three\n",
        )
        .unwrap();
        commit(&root, &["a.txt".into(), "old.txt".into()], "base").unwrap();
        root
    }

    fn head_name(root: &Path) -> String {
        Repository::open(root)
            .unwrap()
            .head()
            .unwrap()
            .shorthand()
            .unwrap()
            .to_string()
    }

    #[test]
    fn compare_counts_files_lines_and_commits() {
        let tmp = tempfile::tempdir().unwrap();
        let root = repo_with_main(tmp.path());
        let main = head_name(&root);

        create_branch(&root, "feature", true).unwrap();
        fs::write(root.join("a.txt"), "1\nTWO\n3\n4\n").unwrap();
        fs::write(root.join("new.txt"), "x\ny\n").unwrap();
        fs::rename(root.join("old.txt"), root.join("renamed.txt")).unwrap();
        commit(
            &root,
            &[
                "a.txt".into(),
                "new.txt".into(),
                "old.txt".into(),
                "renamed.txt".into(),
            ],
            "feature work",
        )
        .unwrap();

        // A commit only on main must not appear as a change in the files list.
        checkout_branch(&root, &main, false).unwrap();
        fs::write(root.join("main_only.txt"), "m\n").unwrap();
        commit(&root, &["main_only.txt".into()], "main work").unwrap();

        assert_eq!(default_base(&root).as_deref(), Some(main.as_str()));
        let cmp = compare(&root, &main, "feature").unwrap();
        assert_eq!(cmp.ahead.len(), 1);
        assert_eq!(cmp.ahead[0].summary, "feature work");
        assert_eq!(cmp.behind.len(), 1);
        assert_eq!(cmp.behind[0].summary, "main work");
        assert!(cmp.merge_base.is_some());

        let paths: Vec<_> = cmp.files.iter().map(|f| f.path.as_str()).collect();
        assert!(!paths.contains(&"main_only.txt"), "{paths:?}");
        let a = cmp.files.iter().find(|f| f.path == "a.txt").unwrap();
        assert_eq!((a.additions, a.deletions), (2, 1));
        let n = cmp.files.iter().find(|f| f.path == "new.txt").unwrap();
        assert_eq!(n.kind, ChangeKind::Added);
        let r = cmp.files.iter().find(|f| f.path == "renamed.txt").unwrap();
        assert_eq!(r.kind, ChangeKind::Renamed);
        assert_eq!(r.old_path.as_deref(), Some("old.txt"));
        assert_eq!(cmp.additions, 4);
        assert_eq!(cmp.deletions, 1);

        let d = compare_file_diff(&root, &main, "feature", "a.txt", None).unwrap();
        assert!(d.lines.iter().any(|l| l.text == "TWO"));
    }

    #[test]
    fn compare_rejects_unknown_ref() {
        let tmp = tempfile::tempdir().unwrap();
        let root = repo_with_main(tmp.path());
        assert!(compare(&root, "nope", "HEAD").unwrap_err().contains("nope"));
    }

    #[test]
    fn log_lists_newest_first() {
        let tmp = tempfile::tempdir().unwrap();
        let root = repo_with_main(tmp.path());
        fs::write(root.join("b.txt"), "b\n").unwrap();
        commit(&root, &["b.txt".into()], "second").unwrap();
        let l = log(&root, 10).unwrap();
        assert_eq!(
            l.iter().map(|c| c.summary.as_str()).collect::<Vec<_>>(),
            ["second", "base"]
        );
    }
}
