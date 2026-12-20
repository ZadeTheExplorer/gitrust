//! Cloning and importing repositories.

use std::path::{Path, PathBuf};

use git2::{FetchOptions, build::RepoBuilder};

use crate::git_ops::{Progress, Result, callbacks, git_cli, should_fallback};

/// Folder name git would pick for `url` (`https://host/a/b.git` → `b`).
pub fn repo_name_from_url(url: &str) -> String {
    let trimmed = url.trim().trim_end_matches('/');
    let last = trimmed.rsplit(['/', ':', '\\']).next().unwrap_or(trimmed);
    let name = last.strip_suffix(".git").unwrap_or(last);
    if name.is_empty() {
        "repo".into()
    } else {
        name.to_string()
    }
}

/// Clones `url` into `dest` (which must not exist or be empty) and returns
/// the work-tree root. Falls back to the `git` CLI on auth/network errors,
/// so credential managers and SSH configs that libgit2 can't use still work.
pub fn clone_repo(url: &str, dest: &Path, progress: Progress) -> Result<PathBuf> {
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
    let mut fo = FetchOptions::new();
    fo.remote_callbacks(callbacks(git2::Config::open_default().ok(), progress));
    match RepoBuilder::new().fetch_options(fo).clone(url, dest) {
        Ok(repo) => Ok(repo
            .workdir()
            .map(Path::to_path_buf)
            .unwrap_or_else(|| dest.to_path_buf())),
        Err(e) if should_fallback(&e) => {
            progress(format!("Retrying clone with git CLI ({})", e.message()));
            // libgit2 may have left a partial checkout behind.
            let _ = std::fs::remove_dir_all(dest);
            let parent = dest.parent().unwrap_or(Path::new("."));
            std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
            let dest_s = dest.to_string_lossy();
            git_cli(parent, &["clone", "--", url, &dest_s])?;
            Ok(dest.to_path_buf())
        }
        Err(e) => {
            let _ = std::fs::remove_dir_all(dest);
            Err(e.message().to_string())
        }
    }
}

/// Finds git work trees under `root`, up to `max_depth` folders deep.
/// Does not descend into a repository once found, or into hidden folders,
/// `node_modules` or `target`.
pub fn scan_for_repos(root: &Path, max_depth: usize) -> Vec<PathBuf> {
    fn walk(dir: &Path, depth: usize, max: usize, out: &mut Vec<PathBuf>) {
        if dir.join(".git").exists() {
            out.push(dir.to_path_buf());
            return;
        }
        if depth >= max {
            return;
        }
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        let mut dirs: Vec<PathBuf> = entries
            .flatten()
            .filter(|e| e.file_type().map(|t| t.is_dir()).unwrap_or(false))
            .filter(|e| {
                let n = e.file_name();
                let n = n.to_string_lossy();
                !n.starts_with('.') && n != "node_modules" && n != "target"
            })
            .map(|e| e.path())
            .collect();
        dirs.sort();
        for d in dirs {
            walk(&d, depth + 1, max, out);
        }
    }
    let mut out = Vec::new();
    walk(root, 0, max_depth, &mut out);
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::git_ops::{commit, init};
    use std::fs;

    fn noop(_: String) {}

    #[test]
    fn names_from_urls() {
        assert_eq!(repo_name_from_url("https://github.com/a/b.git"), "b");
        assert_eq!(
            repo_name_from_url("git@github.com:a/my-repo.git"),
            "my-repo"
        );
        assert_eq!(
            repo_name_from_url("https://gitlab.example.com/g/sub/proj/"),
            "proj"
        );
        assert_eq!(repo_name_from_url("/tmp/x/bare.git"), "bare");
    }

    #[test]
    fn clone_from_local_path_and_scan() {
        let tmp = tempfile::tempdir().unwrap();
        let src = init(&tmp.path().join("src")).unwrap();
        let repo = git2::Repository::open(&src).unwrap();
        let mut cfg = repo.config().unwrap();
        cfg.set_str("user.name", "T").unwrap();
        cfg.set_str("user.email", "t@e.com").unwrap();
        fs::write(src.join("f.txt"), "hi\n").unwrap();
        commit(&src, &["f.txt".into()], "init").unwrap();

        let dest = tmp.path().join("work").join("clone");
        let root = clone_repo(src.to_str().unwrap(), &dest, &noop).unwrap();
        assert_eq!(fs::read_to_string(root.join("f.txt")).unwrap(), "hi\n");

        // Refuses a non-empty destination.
        assert!(clone_repo(src.to_str().unwrap(), &dest, &noop).is_err());

        fs::create_dir_all(tmp.path().join("work/node_modules/x/.git")).unwrap();
        let found = scan_for_repos(tmp.path(), 3);
        assert!(
            found.contains(&src.canonicalize().unwrap_or(src.clone()))
                || found.contains(&tmp.path().join("src"))
        );
        assert!(found.contains(&tmp.path().join("work/clone")));
        assert_eq!(found.len(), 2, "{found:?}");
    }
}
