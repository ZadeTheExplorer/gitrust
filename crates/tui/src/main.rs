//! gitrust-tui: a terminal git client you can drive with the mouse.

mod app;
mod input;
mod theme;
mod ui;

#[cfg(test)]
mod tests;

use std::io::{self, Stdout};
use std::path::PathBuf;
use std::time::{Duration, Instant};

use gitrust_core::logging::{self, FrameStats};
use gitrust_core::state::{AppState, default_path};
use ratatui::Terminal;
use ratatui::backend::CrosstermBackend;
use ratatui::crossterm::event::{
    self, DisableBracketedPaste, DisableFocusChange, DisableMouseCapture, EnableBracketedPaste,
    EnableFocusChange, EnableMouseCapture, Event,
};
use ratatui::crossterm::execute;
use ratatui::crossterm::terminal::{
    EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode,
};

use crate::app::App;

type Term = Terminal<CrosstermBackend<Stdout>>;

const USAGE: &str = "\
gitrust-tui: terminal git client with mouse support

USAGE:
    gitrust-tui [PATH]        open the repository containing PATH (default: current folder)
    gitrust-tui --repos       start in the repository browser

LOGGING (performance timings):
    --log-dir <DIR>           write logs to DIR (or set GITRUST_LOG_DIR)
    --no-log                  turn logging off (or set GITRUST_LOG=off)
    Default folder: %LOCALAPPDATA%\\gitrust\\logs on Windows,
    ~/.local/state/gitrust/logs on Linux, ~/Library/Logs/gitrust on macOS.

If PATH is not inside a git repository, gitrust asks whether to open your
last repository or the repository browser (the choice can be remembered).
";

fn setup() -> io::Result<Term> {
    enable_raw_mode()?;
    let mut out = io::stdout();
    execute!(
        out,
        EnterAlternateScreen,
        EnableMouseCapture,
        EnableBracketedPaste,
        EnableFocusChange
    )?;
    Terminal::new(CrosstermBackend::new(out))
}

fn restore() {
    let _ = disable_raw_mode();
    let _ = execute!(
        io::stdout(),
        DisableFocusChange,
        DisableBracketedPaste,
        DisableMouseCapture,
        LeaveAlternateScreen,
        ratatui::crossterm::cursor::Show
    );
}

fn main() -> io::Result<()> {
    let mut target: Option<PathBuf> = None;
    let mut force_browser = false;
    let mut args: Vec<String> = std::env::args().skip(1).collect();
    let log_opts = logging::Options::from_args(&mut args);
    for arg in args {
        match arg.as_str() {
            "-h" | "--help" => {
                print!("{USAGE}");
                return Ok(());
            }
            "-V" | "--version" => {
                println!("gitrust-tui {}", env!("CARGO_PKG_VERSION"));
                return Ok(());
            }
            "--repos" => force_browser = true,
            _ => target = Some(PathBuf::from(arg)),
        }
    }
    // Declared before the app so it is dropped (and flushed) last.
    let (_log, log_dir, log_err) = logging::init("tui", &log_opts);
    let cwd = std::env::current_dir()?;
    let target = target.map(|t| cwd.join(t)).unwrap_or(cwd);

    let state_path = default_path();
    let state = state_path
        .as_deref()
        .map(AppState::load)
        .unwrap_or_default();
    let mut app = App::new(state, state_path);
    app.log_dir = log_dir;
    app.start_in(&target, force_browser);
    if let Some(e) = log_err {
        app.notify(format!("Logging off: {e}"), true);
    }

    // Leave the terminal usable even if we panic.
    let hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        restore();
        hook(info);
    }));

    let mut term = setup()?;
    let res = run(&mut term, &mut app);
    restore();
    res
}

fn run(term: &mut Term, app: &mut App) -> io::Result<()> {
    let mut dirty = true;
    let mut last_tick = Instant::now();
    // Slow = over one 60 Hz frame; summary once a minute.
    let mut frames = FrameStats::new(Duration::from_millis(16), Duration::from_secs(60));
    while !app.quit {
        if app.pump() {
            dirty = true;
        }
        if last_tick.elapsed() >= Duration::from_millis(250) {
            last_tick = Instant::now();
            dirty |= app.tick();
        }
        if dirty {
            let t = Instant::now();
            term.draw(|f| ui::draw(f, app))?;
            frames.frame(t.elapsed());
            dirty = false;
        }
        // Crossterm's poll can't be woken by the worker, so while a job is
        // in flight wait in short slices; otherwise its result would sit
        // unseen until the 50 ms idle timeout (measured: ~49 ms per job).
        let wait = if app.jobs_active() {
            Duration::from_millis(1)
        } else {
            Duration::from_millis(50)
        };
        if event::poll(wait)? {
            // Handle everything queued before the next draw (fast wheel scrolls).
            loop {
                match event::read()? {
                    Event::Key(k) => app.on_key(k),
                    Event::Mouse(m) => app.on_mouse(m),
                    Event::Paste(s) => app.on_paste(&s),
                    Event::FocusGained => app.do_action(app::Action::Refresh),
                    Event::Resize(..) | Event::FocusLost => {}
                }
                dirty = true;
                if app.quit || !event::poll(Duration::ZERO)? {
                    break;
                }
            }
        }
        if let Some(launch) = app.pending_launch.take() {
            run_terminal_editor(term, app, launch)?;
            dirty = true;
        }
    }
    Ok(())
}

/// Suspends the TUI, runs vim/helix/etc. in this terminal, then resumes.
fn run_terminal_editor(
    term: &mut Term,
    app: &mut App,
    mut launch: gitrust_core::ide::Launch,
) -> io::Result<()> {
    restore();
    let result = launch.command.status();
    *term = setup()?;
    term.clear()?;
    match result {
        Ok(s) if s.success() => app.notify(format!("Closed {}", launch.label), false),
        Ok(s) => app.notify(format!("{} exited with {s}", launch.label), true),
        Err(e) => app.notify(format!("Could not run `{}`: {e}", launch.label), true),
    }
    app.do_action(app::Action::Refresh);
    Ok(())
}
