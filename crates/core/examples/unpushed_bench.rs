//! Times the unpushed-commit walk inside `snapshot` and the Changes filter.
//!
//! `cargo run --release -p gitrust-core --example unpushed_bench -- <repo> [runs]`
//!
//! Point it at a scratch clone: it only reads.

use std::path::PathBuf;
use std::time::Instant;

use gitrust_core::filter::{ChangeFilter, FilteredChanges, KindFilter, PickFilter};
use gitrust_core::git_ops::{self, ChangeKind, FileChange};
use gitrust_core::partial::Selection;

fn median(mut v: Vec<f64>) -> f64 {
    v.sort_by(f64::total_cmp);
    v[v.len() / 2]
}

fn main() {
    let mut args = std::env::args().skip(1);
    let repo = PathBuf::from(args.next().expect("repo path"));
    let runs: usize = args.next().map_or(15, |s| s.parse().unwrap());

    let _ = git_ops::snapshot(&repo).unwrap(); // warm the OS cache
    let (mut total, mut walk) = (Vec::new(), Vec::new());
    let mut last = None;
    for _ in 0..runs {
        let t = Instant::now();
        let s = git_ops::snapshot(&repo).unwrap();
        total.push(t.elapsed().as_secs_f64() * 1e3);
        walk.push(s.unpushed.micros as f64 / 1e3);
        last = Some(s);
    }
    let s = last.unwrap();
    println!(
        "snapshot: median {:.2} ms, unpushed walk median {:.3} ms ({} unpushed{}, remote {:?}, {} changes, {} branches)",
        median(total),
        median(walk),
        s.unpushed.ids.len(),
        if s.unpushed.capped { ", capped" } else { "" },
        s.unpushed.remote,
        s.changes.len(),
        s.branches.len(),
    );

    // Filter cost on a synthetic 100k-file change list.
    let kinds = [
        ChangeKind::Added,
        ChangeKind::Modified,
        ChangeKind::Deleted,
        ChangeKind::Renamed,
    ];
    let changes: Vec<FileChange> = (0..100_000)
        .map(|i| FileChange {
            path: format!("src/dir{}/file{i}.rs", i % 300),
            kind: kinds[i % 4],
        })
        .collect();
    let mut sel = Selection::default();
    for c in changes.iter().step_by(3) {
        sel.toggle_file(&c.path);
    }
    let mut cache = FilteredChanges::default();
    let mut f = ChangeFilter::default();
    f.toggle_kind(KindFilter::Deleted);
    f.picks = PickFilter::Excluded;
    let mut fresh = Vec::new();
    for _ in 0..runs {
        cache.invalidate();
        let t = Instant::now();
        let n = cache.rows(&changes, &sel, &f).len();
        fresh.push(t.elapsed().as_secs_f64() * 1e3);
        assert!(n > 0);
    }
    let t = Instant::now();
    for _ in 0..1000 {
        std::hint::black_box(cache.rows(&changes, &sel, &f).len());
    }
    let cached_us = t.elapsed().as_secs_f64() * 1e6 / 1000.0;
    println!(
        "filter 100k changes (Deleted + Left out): {:.2} ms when recomputed, {:.3} µs per frame when cached",
        median(fresh),
        cached_us
    );
}
