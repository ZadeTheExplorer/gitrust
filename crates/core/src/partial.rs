//! Line and hunk selection for commits.
//!
//! gitrust follows the checkbox model: the user picks what goes into the
//! next commit, and the index is only written at commit time. A file can be
//! fully included, left out, or partly included (some changed lines
//! unchecked). Picking lines is pure UI state here: no git work runs on a
//! click. At commit time [`build_partial_blob`] re-diffs only the partly
//! included files and writes the chosen lines straight into the index.
//!
//! A partial selection is tied to a fingerprint of the file (HEAD blob plus
//! work-tree content). If the file changed since the lines were picked, the
//! commit refuses rather than commit lines the user never saw.

use std::collections::{HashMap, HashSet};
use std::path::Path;

use git2::{ObjectType, Oid, Repository};

use crate::git_ops::{DiffLine, FileChange, FileDiff, LineKind, Result};

/// A changed line, by its line number on the side it lives on.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum LineRef {
    /// A removed line, by its line number in HEAD.
    Old(u32),
    /// An added line, by its line number in the work tree.
    New(u32),
}

impl DiffLine {
    /// The selectable identity of this line; `None` for context/meta lines.
    pub fn line_ref(&self) -> Option<LineRef> {
        match self.kind {
            LineKind::Added => self.new_no.map(LineRef::New),
            LineKind::Removed => self.old_no.map(LineRef::Old),
            _ => None,
        }
    }
}

impl FileDiff {
    /// Whether single lines of this diff can be picked for a commit.
    pub fn lines_selectable(&self) -> bool {
        !self.binary && !self.truncated && self.fingerprint.is_some()
    }

    /// Index range `(header, end)` of the hunk containing line `idx`:
    /// `lines[header]` is the `@@` line, `end` is exclusive.
    pub fn hunk_bounds(&self, idx: usize) -> Option<(usize, usize)> {
        if idx >= self.lines.len() {
            return None;
        }
        let start = (0..=idx)
            .rev()
            .find(|&i| self.lines[i].kind == LineKind::Hunk)?;
        let end = (start + 1..self.lines.len())
            .find(|&i| self.lines[i].kind == LineKind::Hunk)
            .unwrap_or(self.lines.len());
        Some((start, end))
    }
}

/// What a file contributes to the commit.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Check {
    All,
    Partial,
    None,
}

impl Check {
    /// `[x]`, `[-]` or `[ ]`.
    pub fn boxed(self) -> &'static str {
        match self {
            Check::All => "[x]",
            Check::Partial => "[-]",
            Check::None => "[ ]",
        }
    }
}

/// A partly included file, handed to the commit job.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PartialFile {
    pub path: String,
    /// [`fingerprint`] of the file when the lines were picked.
    pub fingerprint: String,
    /// Changed lines left out of the commit.
    pub excluded: Vec<LineRef>,
}

#[derive(Clone, Debug)]
struct Partial {
    fingerprint: String,
    excluded: HashSet<LineRef>,
}

/// What the user picked for the next commit. Shared by both UIs.
#[derive(Clone, Debug, Default)]
pub struct Selection {
    excluded_files: HashSet<String>,
    partial: HashMap<String, Partial>,
    /// Bumped on every change, so views can cache work derived from it
    /// (see [`crate::filter::FilteredChanges`]).
    rev: u64,
}

/// What [`Selection::diff_loaded`] did.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Reload {
    Kept,
    /// The file changed since lines were picked; it is now left out.
    Reset,
}

impl Selection {
    /// Changes whenever any pick changes.
    pub fn revision(&self) -> u64 {
        self.rev
    }

    fn bump(&mut self) {
        self.rev = self.rev.wrapping_add(1);
    }

    pub fn clear(&mut self) {
        self.bump();
        self.excluded_files.clear();
        self.partial.clear();
    }

    /// Drops line picks (e.g. after a commit) but keeps unchecked files.
    pub fn clear_partials(&mut self) {
        self.bump();
        self.partial.clear();
    }

    pub fn file(&self, path: &str) -> Check {
        if self.excluded_files.contains(path) {
            Check::None
        } else if self.partial.contains_key(path) {
            Check::Partial
        } else {
            Check::All
        }
    }

    /// Checkbox click on a file: partial or unchecked → all, all → none.
    pub fn toggle_file(&mut self, path: &str) {
        self.bump();
        let was_all = self.file(path) == Check::All;
        self.partial.remove(path);
        if was_all {
            self.excluded_files.insert(path.to_string());
        } else {
            self.excluded_files.remove(path);
        }
    }

    /// Select-all checkbox: any file not fully in → include everything.
    pub fn toggle_all(&mut self, changes: &[FileChange]) {
        self.bump();
        let everything = self.partial.is_empty() && self.excluded_files.is_empty();
        self.partial.clear();
        if everything {
            self.excluded_files = changes.iter().map(|c| c.path.clone()).collect();
        } else {
            self.excluded_files.clear();
        }
    }

    /// Select-all checkbox over a subset (a filtered list): if every file in
    /// it is fully in, leave them all out; otherwise include them all.
    /// Files outside the subset keep their picks.
    pub fn toggle_files<'a>(&mut self, files: impl IntoIterator<Item = &'a FileChange> + Clone) {
        let everything = files
            .clone()
            .into_iter()
            .all(|c| self.file(&c.path) == Check::All);
        self.bump();
        for c in files {
            self.partial.remove(&c.path);
            if everything {
                self.excluded_files.insert(c.path.clone());
            } else {
                self.excluded_files.remove(&c.path);
            }
        }
    }

    /// Tri-state of the select-all box over a subset.
    pub fn files_state<'a>(&self, files: impl IntoIterator<Item = &'a FileChange>) -> Check {
        let (mut any, mut all_in, mut all_out) = (false, true, true);
        for c in files {
            any = true;
            match self.file(&c.path) {
                Check::All => all_out = false,
                Check::None => all_in = false,
                Check::Partial => {
                    all_in = false;
                    all_out = false;
                }
            }
        }
        match (any, all_in, all_out) {
            (false, ..) => Check::None,
            (_, true, _) => Check::All,
            (_, _, true) => Check::None,
            _ => Check::Partial,
        }
    }

    pub fn all_state(&self, changes: &[FileChange]) -> Check {
        if changes.is_empty() {
            return Check::None;
        }
        if self.partial.is_empty() && self.excluded_files.is_empty() {
            Check::All
        } else if self.partial.is_empty() && self.excluded_files.len() >= changes.len() {
            Check::None
        } else {
            Check::Partial
        }
    }

    /// Forgets files that no longer have changes.
    pub fn retain(&mut self, changes: &[FileChange]) {
        if self.excluded_files.is_empty() && self.partial.is_empty() {
            return;
        }
        self.bump();
        let paths: HashSet<&str> = changes.iter().map(|c| c.path.as_str()).collect();
        self.excluded_files.retain(|p| paths.contains(p.as_str()));
        self.partial.retain(|p, _| paths.contains(p.as_str()));
    }

    /// Files that go into the commit (fully or partly).
    pub fn included_count(&self, changes: &[FileChange]) -> usize {
        changes.len() - self.excluded_files.len().min(changes.len())
    }

    pub fn partial_count(&self) -> usize {
        self.partial.len()
    }

    /// Call when a fresh diff for `diff.path` arrives. If lines were picked
    /// against different content, the picks are dropped and the file is
    /// left out, so nothing the user did not see gets committed.
    pub fn diff_loaded(&mut self, diff: &FileDiff) -> Reload {
        let Some(p) = self.partial.get(&diff.path) else {
            return Reload::Kept;
        };
        if diff.fingerprint.as_deref() == Some(p.fingerprint.as_str()) {
            return Reload::Kept;
        }
        self.bump();
        self.partial.remove(&diff.path);
        self.excluded_files.insert(diff.path.clone());
        Reload::Reset
    }

    pub fn line_included(&self, path: &str, line: LineRef) -> bool {
        if self.excluded_files.contains(path) {
            return false;
        }
        self.partial
            .get(path)
            .is_none_or(|p| !p.excluded.contains(&line))
    }

    /// Included state of the hunk containing line `idx`.
    pub fn hunk_state(&self, diff: &FileDiff, idx: usize) -> Check {
        let Some((s, e)) = diff.hunk_bounds(idx) else {
            return Check::None;
        };
        let file = self.file(&diff.path);
        if file != Check::Partial {
            return file;
        }
        let (mut on, mut off) = (0, 0);
        for r in diff.lines[s..e].iter().filter_map(DiffLine::line_ref) {
            if self.line_included(&diff.path, r) {
                on += 1;
            } else {
                off += 1;
            }
        }
        match (on, off) {
            (_, 0) => Check::All,
            (0, _) => Check::None,
            _ => Check::Partial,
        }
    }

    /// Toggles one changed line. Returns false if the line can't be picked.
    pub fn toggle_line(&mut self, diff: &FileDiff, idx: usize) -> bool {
        let Some(r) = diff.lines.get(idx).and_then(DiffLine::line_ref) else {
            return false;
        };
        if !diff.lines_selectable() {
            return false;
        }
        let on = !self.line_included(&diff.path, r);
        self.set_lines(diff, &[r], on);
        true
    }

    /// Toggles every changed line in the hunk containing line `idx`:
    /// fully included → left out, otherwise → fully included.
    pub fn toggle_hunk(&mut self, diff: &FileDiff, idx: usize) -> bool {
        if !diff.lines_selectable() {
            return false;
        }
        let Some((s, e)) = diff.hunk_bounds(idx) else {
            return false;
        };
        let refs: Vec<LineRef> = diff.lines[s..e]
            .iter()
            .filter_map(DiffLine::line_ref)
            .collect();
        if refs.is_empty() {
            return false;
        }
        let on = self.hunk_state(diff, idx) != Check::All;
        self.set_lines(diff, &refs, on);
        true
    }

    fn set_lines(&mut self, diff: &FileDiff, refs: &[LineRef], on: bool) {
        self.bump();
        let path = diff.path.as_str();
        let mut excluded: HashSet<LineRef> = match self.file(path) {
            Check::All => HashSet::new(),
            Check::Partial => self.partial.remove(path).unwrap().excluded,
            Check::None => diff.lines.iter().filter_map(DiffLine::line_ref).collect(),
        };
        for r in refs {
            if on {
                excluded.remove(r);
            } else {
                excluded.insert(*r);
            }
        }
        self.excluded_files.remove(path);
        let total = diff.lines.iter().filter(|l| l.line_ref().is_some()).count();
        if excluded.is_empty() {
            // Fully included again.
        } else if excluded.len() >= total {
            self.excluded_files.insert(path.to_string());
        } else {
            self.partial.insert(
                path.to_string(),
                Partial {
                    fingerprint: diff.fingerprint.clone().unwrap_or_default(),
                    excluded,
                },
            );
        }
    }

    /// Splits the selection into whole files and partly included files.
    pub fn commit_payload(&self, changes: &[FileChange]) -> (Vec<String>, Vec<PartialFile>) {
        let mut include = Vec::new();
        let mut partial = Vec::new();
        for c in changes {
            match self.file(&c.path) {
                Check::None => {}
                Check::All => include.push(c.path.clone()),
                Check::Partial => {
                    let p = &self.partial[&c.path];
                    partial.push(PartialFile {
                        path: c.path.clone(),
                        fingerprint: p.fingerprint.clone(),
                        excluded: p.excluded.iter().copied().collect(),
                    });
                }
            }
        }
        (include, partial)
    }
}

// ---------------------------------------------------------------------------
// Git side
// ---------------------------------------------------------------------------

/// Identifies the exact content a diff was made from: the HEAD blob and the
/// work-tree bytes. Cheap next to the diff itself (one extra file hash).
pub fn fingerprint(repo: &Repository, file: &str) -> String {
    let head = repo
        .head()
        .ok()
        .and_then(|h| h.peel_to_tree().ok())
        .and_then(|t| t.get_path(Path::new(file)).ok().map(|e| e.id()))
        .map(|o| o.to_string())
        .unwrap_or_else(|| "-".into());
    let work = repo
        .workdir()
        .and_then(|w| Oid::hash_file(ObjectType::Blob, w.join(file)).ok())
        .map(|o| o.to_string())
        .unwrap_or_else(|| "-".into());
    format!("{head}:{work}")
}

/// Builds the content to stage for a partly included file: HEAD plus the
/// picked changes. Re-diffs only this one file, with the same options the
/// UI's diff used, so line numbers match.
pub fn build_partial_blob(repo: &Repository, part: &PartialFile) -> Result<Vec<u8>> {
    if fingerprint(repo, &part.path) != part.fingerprint {
        return Err(format!(
            "{} changed since you picked lines. Review it and pick again.",
            part.path
        ));
    }
    let old: Vec<u8> = match repo
        .head()
        .ok()
        .and_then(|h| h.peel_to_tree().ok())
        .and_then(|t| t.get_path(Path::new(&part.path)).ok())
    {
        Some(entry) => repo
            .find_blob(entry.id())
            .map_err(|e| e.to_string())?
            .content()
            .to_vec(),
        None => Vec::new(),
    };
    let old_lines: Vec<&[u8]> = old.split_inclusive(|&b| b == b'\n').collect();

    let diff = crate::git_ops::workdir_diff(repo, &part.path)?;
    let patch = match git2::Patch::from_diff(&diff, 0).map_err(|e| e.to_string())? {
        Some(p) => p,
        None => return Err(format!("{}: no text diff to pick lines from", part.path)),
    };
    let excluded: HashSet<LineRef> = part.excluded.iter().copied().collect();

    let mut out: Vec<u8> = Vec::with_capacity(old.len() + 1024);
    let push = |out: &mut Vec<u8>, bytes: &[u8]| {
        // Keep lines apart if a kept old last line had no trailing newline.
        if !out.is_empty() && out.last() != Some(&b'\n') {
            out.push(b'\n');
        }
        out.extend_from_slice(bytes);
    };
    // Number of old lines already copied or consumed.
    let mut cursor = 0usize;
    let copy_until = |out: &mut Vec<u8>, cursor: &mut usize, upto: usize| {
        while *cursor < upto.min(old_lines.len()) {
            push(out, old_lines[*cursor]);
            *cursor += 1;
        }
    };

    for h in 0..patch.num_hunks() {
        let (hunk, n) = patch.hunk(h).map_err(|e| e.to_string())?;
        let before = if hunk.old_lines() == 0 {
            hunk.old_start() as usize
        } else {
            (hunk.old_start() as usize).saturating_sub(1)
        };
        copy_until(&mut out, &mut cursor, before);
        for l in 0..n {
            let line = patch.line_in_hunk(h, l).map_err(|e| e.to_string())?;
            match line.origin() {
                ' ' => {
                    let no = line.old_lineno().unwrap_or(0) as usize;
                    copy_until(&mut out, &mut cursor, no.saturating_sub(1));
                    push(&mut out, line.content());
                    cursor = cursor.max(no);
                }
                '-' => {
                    let no = line.old_lineno().unwrap_or(0);
                    copy_until(&mut out, &mut cursor, (no as usize).saturating_sub(1));
                    if excluded.contains(&LineRef::Old(no)) {
                        // Removal not picked: keep the old line.
                        push(&mut out, line.content());
                    }
                    cursor = cursor.max(no as usize);
                }
                '+' => {
                    let no = line.new_lineno().unwrap_or(0);
                    if !excluded.contains(&LineRef::New(no)) {
                        push(&mut out, line.content());
                    }
                }
                _ => {} // "\ No newline at end of file" markers
            }
        }
    }
    copy_until(&mut out, &mut cursor, old_lines.len());
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::git_ops::{commit, commit_partial, file_diff, init, snapshot};
    use std::fs;
    use std::path::PathBuf;

    fn new_repo(dir: &Path) -> PathBuf {
        let root = init(dir).unwrap();
        let repo = Repository::open(&root).unwrap();
        let mut cfg = repo.config().unwrap();
        cfg.set_str("user.name", "Test").unwrap();
        cfg.set_str("user.email", "test@example.com").unwrap();
        root
    }

    fn write(root: &Path, rel: &str, body: &str) {
        fs::write(root.join(rel), body).unwrap();
    }

    fn head_file(root: &Path, rel: &str) -> String {
        let repo = Repository::open(root).unwrap();
        let tree = repo.head().unwrap().peel_to_tree().unwrap();
        let id = tree.get_path(Path::new(rel)).unwrap().id();
        String::from_utf8(repo.find_blob(id).unwrap().content().to_vec()).unwrap()
    }

    fn numbered(n: usize) -> String {
        (1..=n).map(|i| format!("line {i}\n")).collect()
    }

    fn idx_of(diff: &FileDiff, kind: LineKind, text: &str) -> usize {
        diff.lines
            .iter()
            .position(|l| l.kind == kind && l.text == text)
            .unwrap_or_else(|| panic!("no {kind:?} line {text:?}"))
    }

    /// Picks with `pick`, commits, and returns the committed file.
    fn commit_with(root: &Path, file: &str, pick: impl Fn(&mut Selection, &FileDiff)) -> String {
        let diff = file_diff(root, file).unwrap();
        assert!(diff.lines_selectable(), "{diff:?}");
        let mut sel = Selection::default();
        pick(&mut sel, &diff);
        let snap = snapshot(root).unwrap();
        let (include, partial) = sel.commit_payload(&snap.changes);
        commit_partial(root, &include, &partial, "partial", false).unwrap();
        head_file(root, file)
    }

    #[test]
    fn excluding_a_hunk_commits_only_the_other() {
        let tmp = tempfile::tempdir().unwrap();
        let root = new_repo(tmp.path());
        write(&root, "f.txt", &numbered(30));
        commit(&root, &["f.txt".into()], "base", false).unwrap();

        let work = numbered(30)
            .replace("line 2\n", "line 2 changed\n")
            .replace("line 25\n", "line 25 changed\n");
        write(&root, "f.txt", &work);

        let got = commit_with(&root, "f.txt", |sel, d| {
            let i = idx_of(d, LineKind::Added, "line 25 changed");
            assert!(sel.toggle_hunk(d, i));
            assert_eq!(sel.file("f.txt"), Check::Partial);
            assert_eq!(sel.hunk_state(d, i), Check::None);
            assert_eq!(sel.hunk_state(d, 1), Check::All);
        });
        assert_eq!(got, numbered(30).replace("line 2\n", "line 2 changed\n"));
        // Work tree untouched and the rest still shows as a change.
        assert_eq!(fs::read_to_string(root.join("f.txt")).unwrap(), work);
        let snap = snapshot(&root).unwrap();
        assert_eq!(snap.changes.len(), 1);
        // Index == HEAD and the work tree still counts as modified, even
        // though the staged blob differs from the file on disk.
        let repo = Repository::open(&root).unwrap();
        let st = repo.status_file(Path::new("f.txt")).unwrap();
        assert_eq!(st, git2::Status::WT_MODIFIED);
        let left = file_diff(&root, "f.txt").unwrap();
        assert!(left.lines.iter().any(|l| l.text == "line 25 changed"));
        assert!(!left.lines.iter().any(|l| l.text == "line 2 changed"));
    }

    #[test]
    fn single_lines_inside_a_hunk() {
        let tmp = tempfile::tempdir().unwrap();
        let root = new_repo(tmp.path());
        write(&root, "f.txt", "a\nb\nc\nd\n");
        commit(&root, &["f.txt".into()], "base", false).unwrap();
        write(&root, "f.txt", "a\nB\nc\nx\ny\nd\n");

        // Take the new "B" but keep the old "b" too, and only "y" of x/y.
        let got = commit_with(&root, "f.txt", |sel, d| {
            assert!(sel.toggle_line(d, idx_of(d, LineKind::Removed, "b")));
            assert!(sel.toggle_line(d, idx_of(d, LineKind::Added, "x")));
            // Context lines can't be picked.
            assert!(!sel.toggle_line(d, idx_of(d, LineKind::Context, "a")));
        });
        assert_eq!(got, "a\nb\nB\nc\ny\nd\n");
    }

    #[test]
    fn new_file_and_deleted_file() {
        let tmp = tempfile::tempdir().unwrap();
        let root = new_repo(tmp.path());
        write(&root, "gone.txt", "1\n2\n3\n");
        commit(&root, &["gone.txt".into()], "base", false).unwrap();

        write(&root, "new.txt", "keep\ndebug\nkeep2\n");
        let got = commit_with(&root, "new.txt", |sel, d| {
            sel.toggle_line(d, idx_of(d, LineKind::Added, "debug"));
        });
        assert_eq!(got, "keep\nkeep2\n");

        fs::remove_file(root.join("gone.txt")).unwrap();
        let got = commit_with(&root, "gone.txt", |sel, d| {
            sel.toggle_line(d, idx_of(d, LineKind::Removed, "2"));
        });
        assert_eq!(got, "2\n");
    }

    #[test]
    fn missing_trailing_newline() {
        let tmp = tempfile::tempdir().unwrap();
        let root = new_repo(tmp.path());
        write(&root, "f.txt", "a\nb");
        commit(&root, &["f.txt".into()], "base", false).unwrap();
        write(&root, "f.txt", "a\nb\nc\nd");

        let got = commit_with(&root, "f.txt", |sel, d| {
            sel.toggle_line(d, idx_of(d, LineKind::Added, "d"));
        });
        assert_eq!(got, "a\nb\nc\n");
    }

    #[test]
    fn stale_pick_is_refused_and_reset_on_reload() {
        let tmp = tempfile::tempdir().unwrap();
        let root = new_repo(tmp.path());
        write(&root, "f.txt", "a\nb\n");
        commit(&root, &["f.txt".into()], "base", false).unwrap();
        write(&root, "f.txt", "a\nb\nc\nd\n");

        let d = file_diff(&root, "f.txt").unwrap();
        let mut sel = Selection::default();
        sel.toggle_line(&d, idx_of(&d, LineKind::Added, "d"));
        write(&root, "f.txt", "a\nb\nc\nd\ne\n");

        let snap = snapshot(&root).unwrap();
        let (include, partial) = sel.commit_payload(&snap.changes);
        let err = commit_partial(&root, &include, &partial, "x", false).unwrap_err();
        assert!(err.contains("changed since"), "{err}");
        assert_eq!(head_file(&root, "f.txt"), "a\nb\n");

        let fresh = file_diff(&root, "f.txt").unwrap();
        assert_eq!(sel.diff_loaded(&fresh), Reload::Reset);
        assert_eq!(sel.file("f.txt"), Check::None);
    }

    #[test]
    fn selection_states() {
        let d = FileDiff {
            path: "f".into(),
            fingerprint: Some("fp".into()),
            lines: vec![
                DiffLine {
                    kind: LineKind::Hunk,
                    old_no: None,
                    new_no: None,
                    text: "@@".into(),
                },
                DiffLine {
                    kind: LineKind::Removed,
                    old_no: Some(1),
                    new_no: None,
                    text: "a".into(),
                },
                DiffLine {
                    kind: LineKind::Added,
                    old_no: None,
                    new_no: Some(1),
                    text: "b".into(),
                },
            ],
            ..Default::default()
        };
        let changes = vec![FileChange {
            path: "f".into(),
            kind: crate::git_ops::ChangeKind::Modified,
        }];
        let mut sel = Selection::default();
        assert_eq!(sel.all_state(&changes), Check::All);
        sel.toggle_line(&d, 1);
        assert_eq!(sel.file("f"), Check::Partial);
        assert_eq!(sel.all_state(&changes), Check::Partial);
        sel.toggle_line(&d, 2);
        // Every changed line out → the file is simply unchecked.
        assert_eq!(sel.file("f"), Check::None);
        assert_eq!(sel.included_count(&changes), 0);
        // Picking one line of an unchecked file includes just that line.
        sel.toggle_line(&d, 2);
        assert_eq!(sel.file("f"), Check::Partial);
        assert!(sel.line_included("f", LineRef::New(1)));
        assert!(!sel.line_included("f", LineRef::Old(1)));
        // File checkbox on a partial file includes all of it.
        sel.toggle_file("f");
        assert_eq!(sel.file("f"), Check::All);
        // Same fingerprint keeps picks.
        sel.toggle_line(&d, 1);
        assert_eq!(sel.diff_loaded(&d), Reload::Kept);
        assert_eq!(sel.file("f"), Check::Partial);
        sel.toggle_hunk(&d, 0);
        assert_eq!(sel.file("f"), Check::All);
    }

    /// Pseudo-random edits: picking every line reproduces the work tree,
    /// picking none reproduces HEAD.
    #[test]
    fn all_or_nothing_round_trips() {
        let mut seed = 0x9e3779b97f4a7c15u64;
        let mut rnd = |n: u64| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed % n
        };
        for round in 0..40 {
            let tmp = tempfile::tempdir().unwrap();
            let root = new_repo(tmp.path());
            let mut base: Vec<String> = (0..20 + rnd(40)).map(|i| format!("b{i}")).collect();
            let mut text = base.join("\n");
            if rnd(2) == 0 {
                text.push('\n');
            }
            write(&root, "f.txt", &text);
            commit(&root, &["f.txt".into()], "base", false).unwrap();
            let head = text.clone();
            for _ in 0..1 + rnd(8) {
                let at = rnd(base.len() as u64 + 1) as usize;
                match rnd(3) {
                    0 if at < base.len() => {
                        base.remove(at);
                    }
                    1 if at < base.len() => base[at] = format!("chg{round}-{at}"),
                    _ => base.insert(at, format!("new{round}-{at}")),
                }
            }
            let mut work = base.join("\n");
            if rnd(2) == 0 {
                work.push('\n');
            }
            if work == head {
                continue;
            }
            write(&root, "f.txt", &work);
            let d = file_diff(&root, "f.txt").unwrap();
            let refs: Vec<LineRef> = d.lines.iter().filter_map(DiffLine::line_ref).collect();
            let repo = Repository::open(&root).unwrap();
            let fp = d.fingerprint.clone().unwrap();
            let all = PartialFile {
                path: "f.txt".into(),
                fingerprint: fp.clone(),
                excluded: vec![],
            };
            let none = PartialFile {
                path: "f.txt".into(),
                fingerprint: fp,
                excluded: refs,
            };
            assert_eq!(
                String::from_utf8(build_partial_blob(&repo, &all).unwrap()).unwrap(),
                work,
                "round {round}"
            );
            assert_eq!(
                String::from_utf8(build_partial_blob(&repo, &none).unwrap()).unwrap(),
                head,
                "round {round}"
            );
        }
    }
}
