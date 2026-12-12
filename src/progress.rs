//! Animated progress: one line, redrawn in place on stderr.
//!
//! Only active when stderr is a real terminal worth drawing on; pipes, CI
//! and redirects see nothing at all. Every method is a no-op on a disabled
//! progress, so callers never branch on it.

use std::io::{IsTerminal, Write};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const SPIN_UNICODE: [char; 10] = ['⠋', '⠙', '⠹', '⠸', '⠼', '⠴', '⠦', '⠧', '⠇', '⠏'];
const SPIN_ASCII: [char; 4] = ['|', '/', '-', '\\'];
/// Redraw at most this often. Phase changes and `finish` always draw.
const REDRAW_EVERY: Duration = Duration::from_millis(100);

#[derive(Debug)]
struct State {
    phase: String,
    detail: String,
    done: u64,
    /// 0 means unknown: the line then shows bytes without a percentage.
    total: u64,
    frame: usize,
    last: Instant,
    started: Instant,
    drawn: bool,
    /// The phase reached its total: the completing frame must always draw,
    /// so the line never freezes one tick short of 100%.
    complete: bool,
    unicode: bool,
    /// Characters of the frame now on screen, so the next one can blank
    /// what it does not overwrite.
    width: usize,
}

/// A handle to the progress line. Clones share one state; a disabled handle
/// does nothing, so it is safe (and cheap) to pass everywhere.
#[derive(Clone, Debug)]
pub struct Progress {
    state: Option<Arc<Mutex<State>>>,
    /// Set when the line is finished: the ticker thread then stops.
    stop: Option<Arc<AtomicBool>>,
}

impl Default for Progress {
    fn default() -> Self {
        Self::off()
    }
}

impl Progress {
    /// A progress that never draws.
    pub fn off() -> Self {
        Self {
            state: None,
            stop: None,
        }
    }

    /// A progress that draws when stderr is a terminal worth drawing on.
    /// A ticker thread redraws the line every [`REDRAW_EVERY`] while a phase
    /// is showing, so the spinner and clock keep moving even when the work
    /// itself reports nothing for a while (one long segment, say).
    pub fn auto() -> Self {
        let dumb = std::env::var("TERM").map(|t| t == "dumb").unwrap_or(false);
        if !std::io::stderr().is_terminal() || dumb {
            return Self::off();
        }
        let now = Instant::now();
        let state = Arc::new(Mutex::new(State {
            phase: String::new(),
            detail: String::new(),
            done: 0,
            total: 0,
            frame: 0,
            last: now,
            started: now,
            drawn: false,
            complete: false,
            unicode: utf8_locale(),
            width: 0,
        }));
        let stop = Arc::new(AtomicBool::new(false));
        {
            let state = Arc::clone(&state);
            let stop = Arc::clone(&stop);
            // If the thread cannot start, the line simply only updates on
            // events: a nicety, never a failure.
            let _ = std::thread::Builder::new()
                .name("sca-progress".to_string())
                .stack_size(128 * 1024)
                .spawn(move || {
                    while !stop.load(Ordering::Relaxed) {
                        std::thread::sleep(REDRAW_EVERY);
                        if stop.load(Ordering::Relaxed) {
                            break;
                        }
                        let mut s = state.lock().unwrap();
                        if s.drawn && !s.phase.is_empty() {
                            draw(&mut s);
                        }
                    }
                });
        }
        Self {
            state: Some(state),
            stop: Some(stop),
        }
    }

    /// Start a new phase: resets counters and detail, draws immediately.
    pub fn phase(&self, name: &str) {
        self.phase_with(name, 0);
    }

    /// Start a phase whose total is known right away, so the first frame
    /// already carries the percentage instead of a bare phase name.
    pub fn phase_total(&self, name: &str, total: u64) {
        self.phase_with(name, total);
    }

    fn phase_with(&self, name: &str, total: u64) {
        let Some(state) = &self.state else { return };
        let mut s = state.lock().unwrap();
        s.phase = name.to_string();
        s.detail.clear();
        s.done = 0;
        s.total = total;
        s.complete = false;
        s.drawn = true;
        draw(&mut s);
    }

    /// A short note about what is being worked on (file name, segment count).
    pub fn detail(&self, detail: &str) {
        let Some(state) = &self.state else { return };
        let mut s = state.lock().unwrap();
        if s.detail == detail {
            return;
        }
        s.detail = detail.to_string();
        maybe_draw(&mut s);
    }

    pub fn add(&self, bytes: u64) {
        let Some(state) = &self.state else { return };
        let mut s = state.lock().unwrap();
        s.done = s.done.saturating_add(bytes);
        if !s.complete && s.total > 0 && s.done >= s.total {
            s.complete = true;
            draw(&mut s);
        } else {
            maybe_draw(&mut s);
        }
    }

    /// Clear the line and stop the ticker. Also runs on drop, so an error
    /// path cannot leave the spinner behind.
    pub fn finish(&self) {
        let Some(state) = &self.state else { return };
        if let Some(stop) = &self.stop {
            stop.store(true, Ordering::Relaxed);
        }
        let mut s = state.lock().unwrap();
        if s.drawn {
            s.drawn = false;
            let _ = write_line("", s.width);
            s.width = 0;
        }
    }
}

impl Drop for Progress {
    fn drop(&mut self) {
        self.finish();
    }
}

fn maybe_draw(s: &mut State) {
    if s.last.elapsed() < REDRAW_EVERY {
        return;
    }
    draw(s);
}

fn draw(s: &mut State) {
    s.last = Instant::now();
    s.frame = s.frame.wrapping_add(1);
    let line = render(s);
    let _ = write_line(&line, s.width);
    s.width = line.chars().count();
}

fn write_line(line: &str, prev: usize) -> std::io::Result<()> {
    let mut err = std::io::stderr().lock();
    err.write_all(frame(line, prev, !cfg!(windows)).as_bytes())?;
    err.flush()
}

/// The bytes that replace the `prev`-character frame on screen with `line`.
/// The old frame is always fully gone, never appended to. With `ansi` that
/// is carriage return + clear-to-end-of-line; a Windows console may print
/// escape codes as text, so there the leftover is blanked with spaces.
fn frame(line: &str, prev: usize, ansi: bool) -> String {
    if ansi {
        return format!("\r\x1b[K{line}");
    }
    let pad = " ".repeat(prev.saturating_sub(line.chars().count()));
    if line.is_empty() {
        // Clearing: leave the cursor at the start for whatever prints next.
        format!("\r{pad}\r")
    } else {
        format!("\r{line}{pad}")
    }
}

/// The frame as drawn: spinner, phase, detail, counters, elapsed time.
fn render(s: &State) -> String {
    let spin = if s.unicode {
        SPIN_UNICODE[s.frame % SPIN_UNICODE.len()]
    } else {
        SPIN_ASCII[s.frame % SPIN_ASCII.len()]
    };
    let mut out = format!("{spin} {}", s.phase);
    if !s.detail.is_empty() {
        out.push_str("  ");
        out.push_str(&s.detail);
    }
    if s.done == 0 {
        // Nothing has finished yet: the size of the work, never a fake 0%.
        // A long single segment keeps the spinner and clock moving on this.
        if s.total > 0 {
            out.push_str(&format!("  {}", crate::human(s.total)));
        }
    } else if let Some(pct) = (100 * s.done).checked_div(s.total).map(|p| p.min(100)) {
        out.push_str(&format!(
            "  {} / {} ({}%)",
            crate::human(s.done),
            crate::human(s.total),
            pct
        ));
    } else {
        out.push_str(&format!("  {}", crate::human(s.done)));
    }
    out.push_str(&format!("  {:.1}s", s.started.elapsed().as_secs_f64()));
    truncate(&out, term_width().saturating_sub(1))
}

/// Cut at a character boundary so a multi-byte spinner or name never splits.
fn truncate(s: &str, max: usize) -> String {
    if s.len() <= max {
        return s.to_string();
    }
    let mut end = max;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    s[..end].to_string()
}

fn term_width() -> usize {
    #[cfg(unix)]
    {
        #[repr(C)]
        struct Winsize {
            row: u16,
            col: u16,
            xpixel: u16,
            ypixel: u16,
        }
        let mut ws = Winsize {
            row: 0,
            col: 0,
            xpixel: 0,
            ypixel: 0,
        };
        // SAFETY: TIOCGWINSZ fills the struct handed to it; stderr is a
        // terminal whenever a line is ever drawn.
        let rc = unsafe { libc::ioctl(libc::STDERR_FILENO, libc::TIOCGWINSZ, &mut ws) };
        if rc == 0 && ws.col > 0 {
            return ws.col as usize;
        }
    }
    std::env::var("COLUMNS")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(80)
}

/// Braille spinners need a UTF-8 terminal. An explicit non-UTF-8 locale gets
/// the ASCII set; no locale set at all means a modern terminal, assume UTF-8.
fn utf8_locale() -> bool {
    // Windows has no locale variables; only Windows Terminal is known to
    // have a font with the braille block.
    if cfg!(windows) {
        return std::env::var_os("WT_SESSION").is_some();
    }
    for key in ["LC_ALL", "LC_CTYPE", "LANG"] {
        if let Ok(v) = std::env::var(key) {
            let v = v.to_ascii_uppercase();
            return v.contains("UTF-8") || v.contains("UTF8");
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    fn state() -> State {
        State {
            phase: "compressing".into(),
            detail: "3/17 segments".into(),
            done: 24 << 20,
            total: 87 << 20,
            frame: 0,
            last: Instant::now(),
            started: Instant::now(),
            drawn: false,
            complete: false,
            unicode: true,
            width: 0,
        }
    }

    #[test]
    fn render_shows_phase_detail_counters_and_elapsed() {
        let s = state();
        let line = render(&s);
        assert!(SPIN_UNICODE.contains(&line.chars().next().unwrap()));
        assert!(line.contains("compressing"));
        assert!(line.contains("3/17 segments"));
        assert!(line.contains("24.00 MiB / 87.00 MiB"));
        assert!(line.contains("(27%)")); // floor: never overstate progress
        assert!(line.ends_with('s'));
    }

    #[test]
    fn render_before_any_work_shows_work_size_not_zero_percent() {
        let mut s = state();
        s.done = 0;
        let line = render(&s);
        assert!(line.contains("87.00 MiB"));
        assert!(!line.contains('%'));
        assert!(!line.contains("(0%)"));
    }

    #[test]
    fn render_without_total_shows_bytes_only() {
        let mut s = state();
        s.total = 0;
        s.detail.clear();
        let line = render(&s);
        assert!(line.contains("24.00 MiB"));
        assert!(!line.contains('%'));
    }

    #[test]
    fn render_caps_at_one_hundred_percent() {
        let mut s = state();
        s.done = s.total * 2;
        assert!(render(&s).contains("(100%)"));
    }

    #[test]
    fn truncate_respects_char_boundaries() {
        let s = "⠋ reading  🗂 files";
        let t = truncate(s, 5); // splits inside 🗂
        assert!(t.chars().all(|c| !c.is_control()));
        assert_eq!(truncate("ascii", 10), "ascii");
        assert_eq!(truncate("ascii", 3), "asc");
    }

    #[test]
    fn disabled_progress_is_inert() {
        let p = Progress::off();
        p.phase("x");
        p.phase_total("y", 10);
        p.detail("z");
        p.add(1);
        p.finish();
        // Drop runs finish again: must not panic.
    }

    #[test]
    fn spinner_frames_cycle() {
        let mut s = state();
        let mut seen = std::collections::HashSet::new();
        for _ in 0..SPIN_UNICODE.len() {
            s.frame += 1;
            seen.insert(render(&s).chars().next().unwrap());
        }
        assert_eq!(seen.len(), SPIN_UNICODE.len());
    }

    #[test]
    fn a_frame_always_replaces_the_one_before() {
        assert_eq!(frame("abc", 9, true), "\r\x1b[Kabc");
        // Without escape codes the leftover is blanked by hand.
        assert_eq!(frame("abc", 5, false), "\rabc  ");
        assert_eq!(frame("abcdef", 3, false), "\rabcdef");
        assert_eq!(frame("", 4, false), "\r    \r");
    }
}
