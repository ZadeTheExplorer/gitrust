//! Importing existing repositories in bulk. (Cloning is `git_ops::clone`.)

use std::path::{Path, PathBuf};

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
    use crate::git_ops::{clone, commit, init};
    use std::fs;

    fn noop(_: String) {}

    #[test]
    fn clone_from_local_path_and_scan() {
        let tmp = tempfile::tempdir().unwrap();
        let src = init(&tmp.path().join("src")).unwrap();
        let repo = git2::Repository::open(&src).unwrap();
        let mut cfg = repo.config().unwrap();
        cfg.set_str("user.name", "T").unwrap();
        cfg.set_str("user.email", "t@e.com").unwrap();
        fs::write(src.join("f.txt"), "hi\n").unwrap();
        commit(&src, &["f.txt".into()], "init", false).unwrap();

        let dest = tmp.path().join("work").join("clone");
        let root = clone(src.to_str().unwrap(), &dest, &noop).unwrap();
        assert_eq!(fs::read_to_string(root.join("f.txt")).unwrap(), "hi\n");

        // Refuses a non-empty destination.
        assert!(clone(src.to_str().unwrap(), &dest, &noop).is_err());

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
