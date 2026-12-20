//! Times the branch list on a real repository (read-only).
//!
//!     cargo run --release -p gitrust-core --example branch_bench -- <repo>

use std::path::PathBuf;
use std::time::Instant;

use git2::{BranchType, Repository};
use gitrust_core::branch_list::{branch_rows, last_checkouts};
use gitrust_core::git_ops;

fn best<T>(runs: usize, mut f: impl FnMut() -> T) -> (f64, T) {
    let mut out = None;
    let mut min = f64::MAX;
    for _ in 0..runs {
        let t = Instant::now();
        let v = f();
        min = min.min(t.elapsed().as_secs_f64() * 1e3);
        out = Some(v);
    }
    (min, out.unwrap())
}

fn main() {
    let repo_path = PathBuf::from(std::env::args().nth(1).expect("repo path"));
    let repo = Repository::open(&repo_path).unwrap();

    // The first snapshot reads every branch tip from disk; later ones hit
    // the commit-time cache, like an app refreshing the same repo.
    let t = Instant::now();
    git_ops::snapshot(&repo_path).unwrap();
    println!("first snapshot: {:.2} ms", t.elapsed().as_secs_f64() * 1e3);
    let (ms, snap) = best(10, || git_ops::snapshot(&repo_path).unwrap());
    let local = snap.branches.iter().filter(|b| !b.is_remote).count();
    println!(
        "refresh snapshot ({local} local, {} remote branches): {ms:.2} ms",
        snap.branches.len() - local
    );

    let (ms, map) = best(10, || last_checkouts(&repo));
    println!(
        "  of which HEAD reflog scan ({} branches seen): {ms:.2} ms",
        map.len()
    );

    let (ms, n) = best(10, || {
        let mut n = 0;
        for ty in [BranchType::Local, BranchType::Remote] {
            for (b, _) in repo.branches(Some(ty)).unwrap().flatten() {
                n += b.get().peel_to_commit().map(|c| c.time().seconds()).is_ok() as usize;
            }
        }
        n
    });
    println!("tip commit times, warm odb, no cache ({n} commits): {ms:.2} ms");

    for q in ["", "topic-1", "zzz-no-match"] {
        let (ms, rows) = best(50, || branch_rows(&snap.branches, q));
        println!(
            "branch_rows(query {q:?}) -> {} rows: {ms:.3} ms",
            rows.len()
        );
    }
}
