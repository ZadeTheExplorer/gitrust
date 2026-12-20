//! Performance log: timings for git jobs, UI actions and frames, written to a
//! rotating text file so slowdowns can be investigated after the fact.
//!
//! Cost on the calling thread is one atomic load when logging is off, and a
//! `format!` plus a non-blocking channel send when it is on. File I/O happens
//! on a dedicated writer thread. If the writer falls behind, lines are dropped
//! (and counted) rather than slowing the UI down.
//!
//! Log line format (tab separated, one line per record):
//!
//! ```text
//! 2026-12-20T16:41:39.123Z  job  snapshot  12.4  run=11.9 wait=0.3 handle=0.2 ok repo=gitrust files=14
//! <UTC time>                <category> <name> <ms or -> <details>
//! ```
//!
//! Where the file goes, in order of precedence:
//! 1. `--log-dir <path>` on the command line,
//! 2. `GITRUST_LOG_DIR`,
//! 3. [`default_dir`] (`%LOCALAPPDATA%\gitrust\logs` on Windows).
//!
//! `--no-log` or `GITRUST_LOG=off` turns logging off.

use std::fmt::{self, Display};
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufWriter, Write};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crossbeam_channel::{Receiver, RecvTimeoutError, Sender, TrySendError, bounded};

/// Rotate when the current file reaches this size.
pub const MAX_FILE_BYTES: u64 = 5 * 1024 * 1024;
/// Rotated files kept next to the current one (`<app>.1.log` … `<app>.N.log`).
pub const KEEP_FILES: usize = 4;
/// Lines buffered between the UI and the writer thread before dropping.
const QUEUE: usize = 16 * 1024;

static ENABLED: AtomicBool = AtomicBool::new(false);
static DROPPED: AtomicU64 = AtomicU64::new(0);
static SINK: OnceLock<Sender<Msg>> = OnceLock::new();
static START: OnceLock<Instant> = OnceLock::new();

enum Msg {
    Line(SystemTime, String),
    Flush(Sender<()>),
    Stop,
}

/// Command line / environment settings for the log.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Options {
    pub dir: Option<PathBuf>,
    pub disabled: bool,
}

impl Options {
    /// Removes `--log-dir <path>`, `--log-dir=<path>` and `--no-log` from
    /// `args` (so the app's own parsing never sees them) and reads the
    /// environment.
    pub fn from_args(args: &mut Vec<String>) -> Self {
        let mut opts = Options {
            dir: std::env::var_os("GITRUST_LOG_DIR")
                .filter(|v| !v.is_empty())
                .map(PathBuf::from),
            disabled: std::env::var("GITRUST_LOG")
                .map(|v| {
                    matches!(
                        v.to_ascii_lowercase().as_str(),
                        "off" | "0" | "false" | "no"
                    )
                })
                .unwrap_or(false),
        };
        let mut i = 0;
        while i < args.len() {
            let a = &args[i];
            if a == "--no-log" {
                opts.disabled = true;
                args.remove(i);
            } else if a == "--log-dir" && i + 1 < args.len() {
                opts.dir = Some(PathBuf::from(args.remove(i + 1)));
                args.remove(i);
            } else if let Some(v) = a.strip_prefix("--log-dir=") {
                opts.dir = Some(PathBuf::from(v));
                args.remove(i);
            } else {
                i += 1;
            }
        }
        opts
    }

    /// The folder the log will be written to, or `None` when logging is off
    /// or no folder can be determined.
    pub fn resolved_dir(&self) -> Option<PathBuf> {
        if self.disabled {
            return None;
        }
        self.dir.clone().or_else(default_dir)
    }
}

/// `%LOCALAPPDATA%\gitrust\logs` on Windows, `~/Library/Logs/gitrust` on
/// macOS, `$XDG_STATE_HOME/gitrust/logs` (`~/.local/state/…`) on Linux.
///
/// Deliberately not the install folder (`%LOCALAPPDATA%\Programs\gitrust-tui`):
/// the portable exes and the GUI never live there, and an install folder is
/// owned by the installer (upgrades and uninstalls should not have to care
/// about user data).
pub fn default_dir() -> Option<PathBuf> {
    #[cfg(target_os = "macos")]
    {
        dirs::home_dir().map(|h| h.join("Library").join("Logs").join("gitrust"))
    }
    #[cfg(not(target_os = "macos"))]
    {
        dirs::state_dir()
            .or_else(dirs::data_local_dir)
            .map(|d| d.join("gitrust").join("logs"))
    }
}

/// Flushes and closes the log when dropped. Keep it alive in `main`.
pub struct Guard {
    writer: Option<JoinHandle<()>>,
    started: Instant,
}

impl Guard {
    fn noop() -> Self {
        Guard {
            writer: None,
            started: Instant::now(),
        }
    }
}

impl Drop for Guard {
    fn drop(&mut self) {
        let Some(handle) = self.writer.take() else {
            return;
        };
        let dropped = DROPPED.load(Ordering::Relaxed);
        record(
            "session",
            "end",
            Some(self.started.elapsed()),
            format_args!("dropped_lines={dropped}"),
        );
        ENABLED.store(false, Ordering::Release);
        if let Some(tx) = SINK.get() {
            let _ = tx.send(Msg::Stop);
        }
        let _ = handle.join();
    }
}

/// Starts logging for `app` (`"gui"` or `"tui"`, used as the file name).
/// Never fails the app: if the folder can't be created, logging stays off
/// and the error is returned alongside a no-op guard.
pub fn init(app: &str, opts: &Options) -> (Guard, Option<PathBuf>, Option<io::Error>) {
    let started = *START.get_or_init(Instant::now);
    let Some(dir) = opts.resolved_dir() else {
        return (Guard::noop(), None, None);
    };
    match open(&dir, app) {
        Ok(file) => {
            let (tx, rx) = bounded(QUEUE);
            if SINK.set(tx).is_err() {
                // Already initialised (tests); keep the first sink.
                return (Guard::noop(), Some(dir), None);
            }
            let path = dir.join(format!("gitrust-{app}.log"));
            let writer = thread::Builder::new()
                .name("gitrust-log".into())
                .spawn(move || write_loop(rx, file, path))
                .ok();
            ENABLED.store(writer.is_some(), Ordering::Release);
            record(
                "session",
                "start",
                None,
                format_args!(
                    "app={app} version={} pid={} os={} arch={} dir={}",
                    env!("CARGO_PKG_VERSION"),
                    std::process::id(),
                    std::env::consts::OS,
                    std::env::consts::ARCH,
                    dir.display()
                ),
            );
            (Guard { writer, started }, Some(dir), None)
        }
        Err(e) => (Guard::noop(), Some(dir), Some(e)),
    }
}

fn open(dir: &Path, app: &str) -> io::Result<File> {
    fs::create_dir_all(dir)?;
    OpenOptions::new()
        .create(true)
        .append(true)
        .open(dir.join(format!("gitrust-{app}.log")))
}

/// True when records are being written. Check this before building
/// expensive details.
#[inline]
pub fn enabled() -> bool {
    ENABLED.load(Ordering::Relaxed)
}

/// Time since the process started logging (≈ process start).
pub fn since_start() -> Duration {
    START.get_or_init(Instant::now).elapsed()
}

/// Writes one record. `dur` goes in its own column, in milliseconds.
pub fn record(category: &str, name: &str, dur: Option<Duration>, details: impl Display) {
    if !enabled() {
        return;
    }
    let Some(tx) = SINK.get() else { return };
    let line = match dur {
        Some(d) => format!("{category}\t{name}\t{}\t{details}", Ms(d)),
        None => format!("{category}\t{name}\t-\t{details}"),
    };
    match tx.try_send(Msg::Line(SystemTime::now(), line)) {
        Ok(()) => {}
        Err(TrySendError::Full(_)) | Err(TrySendError::Disconnected(_)) => {
            DROPPED.fetch_add(1, Ordering::Relaxed);
        }
    }
}

/// Blocks until everything recorded so far is on disk (tests, crash paths).
pub fn flush() {
    if let Some(tx) = SINK.get() {
        let (ack_tx, ack_rx) = bounded(1);
        if tx.send(Msg::Flush(ack_tx)).is_ok() {
            let _ = ack_rx.recv_timeout(Duration::from_secs(2));
        }
    }
}

/// Times a scope; records on drop if it took at least `min`.
pub struct Span {
    category: &'static str,
    name: String,
    start: Instant,
    min: Duration,
    details: String,
}

/// Starts a [`Span`] that always records.
pub fn span(category: &'static str, name: impl Into<String>) -> Option<Span> {
    span_over(category, name, Duration::ZERO)
}

/// Starts a [`Span`] that records only if the scope takes `min` or longer
/// (for frequent things like key presses where only slow ones matter).
/// Returns `None` (no allocation, no clock read) when logging is off.
pub fn span_over(category: &'static str, name: impl Into<String>, min: Duration) -> Option<Span> {
    enabled().then(|| Span {
        category,
        name: name.into(),
        start: Instant::now(),
        min,
        details: String::new(),
    })
}

impl Span {
    pub fn detail(&mut self, d: impl Display) {
        use std::fmt::Write as _;
        if !self.details.is_empty() {
            self.details.push(' ');
        }
        let _ = write!(self.details, "{d}");
    }
}

impl Drop for Span {
    fn drop(&mut self) {
        let took = self.start.elapsed();
        if took >= self.min {
            record(self.category, &self.name, Some(took), &self.details);
        }
    }
}

/// Frame timing for a UI loop: records frames slower than `slow` one by one,
/// and every `every` a summary (count, mean, p50, p95, max).
pub struct FrameStats {
    samples: Vec<u32>, // microseconds
    since: Instant,
    every: Duration,
    slow: Duration,
    first_logged: bool,
}

impl FrameStats {
    pub fn new(slow: Duration, every: Duration) -> Self {
        FrameStats {
            samples: Vec::with_capacity(1024),
            since: Instant::now(),
            every,
            slow,
            first_logged: false,
        }
    }

    /// Call once per frame with how long building/drawing it took.
    pub fn frame(&mut self, took: Duration) {
        if !enabled() {
            return;
        }
        if !self.first_logged {
            self.first_logged = true;
            record(
                "startup",
                "first_frame",
                Some(since_start()),
                format_args!("frame={}", Ms(took)),
            );
        }
        if took >= self.slow {
            record("frame", "slow", Some(took), "");
        }
        self.samples
            .push(took.as_micros().min(u32::MAX as u128) as u32);
        if self.since.elapsed() >= self.every {
            self.summarise();
        }
    }

    fn summarise(&mut self) {
        let window = self.since.elapsed();
        self.since = Instant::now();
        if self.samples.is_empty() {
            return;
        }
        self.samples.sort_unstable();
        let n = self.samples.len();
        let pct = |p: usize| self.samples[((n * p).div_ceil(100)).saturating_sub(1).min(n - 1)];
        let mean = self.samples.iter().map(|&s| s as u64).sum::<u64>() / n as u64;
        let us = |v: u64| Ms(Duration::from_micros(v));
        record(
            "frame",
            "summary",
            None,
            format_args!(
                "frames={n} window_s={:.0} mean={} p50={} p95={} max={}",
                window.as_secs_f64(),
                us(mean),
                us(pct(50) as u64),
                us(pct(95) as u64),
                us(self.samples[n - 1] as u64),
            ),
        );
        self.samples.clear();
    }
}

impl Drop for FrameStats {
    fn drop(&mut self) {
        if enabled() {
            self.summarise();
        }
    }
}

/// Milliseconds with one decimal, e.g. `12.4`.
pub struct Ms(pub Duration);

impl Display for Ms {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:.1}", self.0.as_secs_f64() * 1000.0)
    }
}

// ------------------------------------------------------------------ writer

fn write_loop(rx: Receiver<Msg>, file: File, path: PathBuf) {
    let mut size = file.metadata().map(|m| m.len()).unwrap_or(0);
    let mut out = BufWriter::with_capacity(64 * 1024, file);
    loop {
        // Flush once the burst is over, so a crash loses at most ~1 s.
        let msg = match rx.recv_timeout(Duration::from_secs(1)) {
            Ok(m) => m,
            Err(RecvTimeoutError::Timeout) => {
                let _ = out.flush();
                continue;
            }
            Err(RecvTimeoutError::Disconnected) => break,
        };
        match msg {
            Msg::Line(at, line) => {
                let mut buf = utc_timestamp(at);
                buf.push('\t');
                buf.push_str(&line);
                buf.push('\n');
                if size + buf.len() as u64 > MAX_FILE_BYTES && size > 0 {
                    let _ = out.flush();
                    drop(out);
                    rotate(&path, KEEP_FILES);
                    let Ok(f) = OpenOptions::new().create(true).append(true).open(&path) else {
                        ENABLED.store(false, Ordering::Release);
                        return;
                    };
                    out = BufWriter::with_capacity(64 * 1024, f);
                    size = 0;
                }
                if out.write_all(buf.as_bytes()).is_ok() {
                    size += buf.len() as u64;
                }
            }
            Msg::Flush(ack) => {
                let _ = out.flush();
                let _ = ack.send(());
            }
            Msg::Stop => break,
        }
    }
    let _ = out.flush();
}

/// `x.log` → `x.1.log` → … → `x.<keep>.log` (the oldest is deleted).
fn rotate(path: &Path, keep: usize) {
    let numbered = |n: usize| {
        let stem = path.file_stem().unwrap_or_default().to_string_lossy();
        path.with_file_name(format!("{stem}.{n}.log"))
    };
    if keep == 0 {
        let _ = fs::remove_file(path);
        return;
    }
    let _ = fs::remove_file(numbered(keep));
    for n in (1..keep).rev() {
        let _ = fs::rename(numbered(n), numbered(n + 1));
    }
    let _ = fs::rename(path, numbered(1));
}

/// RFC 3339 UTC with milliseconds, without pulling in a date crate.
fn utc_timestamp(t: SystemTime) -> String {
    let d = t.duration_since(UNIX_EPOCH).unwrap_or_default();
    let secs = d.as_secs() as i64;
    let (days, rem) = (secs.div_euclid(86_400), secs.rem_euclid(86_400));
    let (y, m, day) = civil_from_days(days);
    format!(
        "{y:04}-{m:02}-{day:02}T{:02}:{:02}:{:02}.{:03}Z",
        rem / 3600,
        rem % 3600 / 60,
        rem % 60,
        d.subsec_millis()
    )
}

/// Howard Hinnant's days-to-civil algorithm.
fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (if m <= 2 { y + 1 } else { y }, m, d)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn timestamps() {
        assert_eq!(utc_timestamp(UNIX_EPOCH), "1970-01-01T00:00:00.000Z");
        let t = UNIX_EPOCH + Duration::from_millis(1_797_784_899_123);
        assert_eq!(utc_timestamp(t), "2026-12-20T16:41:39.123Z");
        let leap = UNIX_EPOCH + Duration::from_secs(951_782_400); // 2000-02-29
        assert_eq!(utc_timestamp(leap), "2000-02-29T00:00:00.000Z");
    }

    #[test]
    fn args_are_taken_out() {
        let mut args: Vec<String> = ["--log-dir", "/tmp/x", "repo", "--no-log", "--log-dir=/y"]
            .into_iter()
            .map(String::from)
            .collect();
        let o = Options::from_args(&mut args);
        assert_eq!(args, vec!["repo".to_string()]);
        assert!(o.disabled);
        assert_eq!(o.dir, Some(PathBuf::from("/y")));
        assert_eq!(o.resolved_dir(), None);
    }

    #[test]
    fn rotation_keeps_n_files() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("gitrust-tui.log");
        for i in 0..6 {
            fs::write(&p, format!("gen{i}")).unwrap();
            rotate(&p, 3);
        }
        let read = |n: usize| fs::read_to_string(dir.path().join(format!("gitrust-tui.{n}.log")));
        assert_eq!(read(1).unwrap(), "gen5");
        assert_eq!(read(2).unwrap(), "gen4");
        assert_eq!(read(3).unwrap(), "gen3");
        assert!(read(4).is_err());
        assert!(!p.exists());
    }

    /// The only test that turns logging on (it is process-global).
    #[test]
    fn writes_records_and_measures_overhead() {
        let dir = tempfile::tempdir().unwrap();
        let opts = Options {
            dir: Some(dir.path().to_path_buf()),
            disabled: false,
        };
        let (guard, d, err) = init("test", &opts);
        assert!(err.is_none());
        assert_eq!(d.as_deref(), Some(dir.path()));
        record(
            "job",
            "snapshot",
            Some(Duration::from_micros(12_345)),
            "ok files=3",
        );
        {
            let mut s = span("ui", "action:Refresh").unwrap();
            s.detail("key=F5");
        }
        drop(span_over("ui", "key", Duration::from_secs(60))); // fast: not recorded

        let n = 20_000u32;
        let t = Instant::now();
        for i in 0..n {
            record(
                "bench",
                "line",
                Some(Duration::from_micros(i as u64)),
                format_args!("i={i}"),
            );
        }
        let per = t.elapsed() / n;
        eprintln!("record() cost: {per:?} per line");
        // Generous bound so slow CI machines pass; the real figure is ~1 µs.
        assert!(
            per < Duration::from_micros(50),
            "record() too slow: {per:?}"
        );

        flush();
        let text = fs::read_to_string(dir.path().join("gitrust-test.log")).unwrap();
        let lines: Vec<&str> = text.lines().collect();
        assert!(lines[0].contains("\tsession\tstart\t-\tapp=test"));
        assert!(
            lines[1].ends_with("\tjob\tsnapshot\t12.3\tok files=3"),
            "{}",
            lines[1]
        );
        assert!(lines[2].contains("\tui\taction:Refresh\t"));
        assert!(lines[2].ends_with("key=F5"));
        assert!(!text.contains("\tui\tkey\t"));
        drop(guard);
        let text = fs::read_to_string(dir.path().join("gitrust-test.log")).unwrap();
        assert!(text.lines().last().unwrap().contains("\tsession\tend\t"));
    }
}
