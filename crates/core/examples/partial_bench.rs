//! Times line/hunk picking on a real repository.
//!
//!     cargo run --release -p gitrust-core --example partial_bench -- <repo> <file>...
//!
//! WARNING: edits the given files and makes (then undoes) commits. Use a
//! scratch clone.

use std::path::PathBuf;
use std::time::Instant;

use gitrust_core::git_ops::{self, LineKind};
use gitrust_core::partial::Selection;

fn ms(t: Instant) -> String {
    format!("{:.1} ms", t.elapsed().as_secs_f64() * 1e3)
}

fn main() {
    let mut args = std::env::args().skip(1);
    let repo = PathBuf::from(args.next().expect("repo path"));
    let files: Vec<String> = args.collect();
    assert!(!files.is_empty(), "give at least one file");

    let t = Instant::now();
    let snap = git_ops::snapshot(&repo).unwrap();
    println!(
        "snapshot, clean tree ({} changes): {}",
        snap.changes.len(),
        ms(t)
    );

    // Edit every 50th line of each file → many hunks.
    for f in &files {
        let p = repo.join(f);
        let body = std::fs::read_to_string(&p).unwrap();
        let edited: String = body
            .lines()
            .enumerate()
            .map(|(i, l)| {
                if i % 50 == 10 {
                    format!("{l} // edited\n")
                } else {
                    format!("{l}\n")
                }
            })
            .collect();
        std::fs::write(&p, edited).unwrap();
    }

    let t = Instant::now();
    let snap = git_ops::snapshot(&repo).unwrap();
    println!("snapshot, {} changed files: {}", snap.changes.len(), ms(t));

    let mut sel = Selection::default();
    for f in &files {
        let t = Instant::now();
        let d = git_ops::file_diff(&repo, f).unwrap();
        let diff_ms = ms(t);
        let hunks: Vec<usize> = (0..d.lines.len())
            .filter(|&i| d.lines[i].kind == LineKind::Hunk)
            .collect();
        println!(
            "file_diff {f}: {} lines, {} hunks: {diff_ms}",
            d.lines.len(),
            hunks.len()
        );

        let r = git2::Repository::open(&repo).unwrap();
        let t = Instant::now();
        std::hint::black_box(gitrust_core::partial::fingerprint(&r, f));
        println!("  of which fingerprint: {}", ms(t));

        // Leave out every other hunk, and one line.
        let t = Instant::now();
        for &h in hunks.iter().step_by(2) {
            sel.toggle_hunk(&d, h);
        }
        let n = hunks.len().div_ceil(2);
        println!(
            "  toggle {n} hunks: {:.1} µs each",
            t.elapsed().as_secs_f64() * 1e6 / n as f64
        );
        let first_change = d.lines.iter().position(|l| l.line_ref().is_some()).unwrap();
        let t = Instant::now();
        sel.toggle_line(&d, first_change + 1);
        println!("  toggle 1 line: {:.1} µs", t.elapsed().as_secs_f64() * 1e6);

        // What a frame pays: checkbox state for ~60 visible rows.
        let t = Instant::now();
        let mut on = 0;
        for i in 0..60.min(d.lines.len()) {
            match d.lines[i].line_ref() {
                Some(r) => on += sel.line_included(f, r) as usize,
                None => on += (sel.hunk_state(&d, i) as u8) as usize,
            }
        }
        std::hint::black_box(on);
        println!(
            "  checkbox state for 60 visible rows: {:.1} µs",
            t.elapsed().as_secs_f64() * 1e6
        );
    }

    let changes = git_ops::snapshot(&repo).unwrap().changes;

    let t = Instant::now();
    git_ops::commit(&repo, &files, "bench whole", false).unwrap();
    println!("commit {} whole files: {}", files.len(), ms(t));
    git_ops::undo_last_commit(&repo).unwrap();

    let (include, partial) = sel.commit_payload(&changes);
    assert_eq!(partial.len(), files.len());
    let t = Instant::now();
    git_ops::commit_partial(&repo, &include, &partial, "bench partial", false).unwrap();
    println!("commit {} partly picked files: {}", partial.len(), ms(t));
    git_ops::undo_last_commit(&repo).unwrap();
}
