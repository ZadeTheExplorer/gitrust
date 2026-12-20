//! Times branch comparison on a real repository (read-only).
//!
//!     cargo run --release -p gitrust-core --example compare_bench -- <repo> <base> <head>...
//!
//! Each `<head>` is compared against `<base>`, e.g. `main~10 main~200 main~2000`
//! for small, medium and large spreads. Every case runs 3 times; the first
//! run includes a cold object cache.

use std::path::PathBuf;
use std::time::Instant;

use gitrust_core::compare;

fn main() {
    let mut args = std::env::args().skip(1);
    let repo = PathBuf::from(args.next().expect("repo path"));
    let base = args.next().expect("base ref");
    let heads: Vec<String> = args.collect();
    assert!(!heads.is_empty(), "give at least one head ref");

    for head in &heads {
        let mut times = Vec::new();
        let mut last = None;
        for _ in 0..3 {
            let t = Instant::now();
            let c = compare::compare(&repo, &base, head).unwrap();
            times.push(t.elapsed().as_secs_f64() * 1e3);
            last = Some(c);
        }
        let c = last.unwrap();
        let biggest = c
            .files
            .iter()
            .filter(|f| !f.binary)
            .max_by_key(|f| f.additions + f.deletions);
        let diff_ms = biggest.map(|f| {
            let t = Instant::now();
            let d = compare::compare_file_diff(&repo, &base, head, &f.path, f.old_path.as_deref())
                .unwrap();
            (
                t.elapsed().as_secs_f64() * 1e3,
                f.path.clone(),
                d.lines.len(),
            )
        });
        println!(
            "{base}...{head}: {} ahead, {} behind, {} files (+{} -{}) | compare {:.0} / {:.0} / {:.0} ms",
            c.ahead.len(),
            c.behind.len(),
            c.files.len(),
            c.additions,
            c.deletions,
            times[0],
            times[1],
            times[2],
        );
        if let Some((ms, path, lines)) = diff_ms {
            println!("    largest file diff {path} ({lines} lines): {ms:.0} ms");
        }
    }
}
