//! Optional per-call timing, switched on with BMCP_PROFILE=1 in Blender's
//! environment. Each mark records the time since the previous one.

use std::cell::RefCell;
use std::sync::OnceLock;
use std::time::Instant;

/// When the last mark was taken, and the marks so far.
type Marks = (Instant, Vec<(&'static str, f64)>);

thread_local! {
    static MARKS: RefCell<Option<Marks>> = const { RefCell::new(None) };
}

fn enabled() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("BMCP_PROFILE").is_some())
}

/// Starts a call; waited is how long the job sat in the queue.
pub fn begin(waited_ms: f64) {
    if enabled() {
        MARKS.with(|m| *m.borrow_mut() = Some((Instant::now(), vec![("queue", waited_ms)])));
    }
}

pub fn mark(label: &'static str) {
    if !enabled() {
        return;
    }
    MARKS.with(|m| {
        if let Some((last, marks)) = m.borrow_mut().as_mut() {
            marks.push((label, last.elapsed().as_secs_f64() * 1000.0));
            *last = Instant::now();
        }
    });
}

/// The marks of the call as one line, when profiling is on.
pub fn finish() -> Option<String> {
    let (_, marks) = MARKS.with(|m| m.borrow_mut().take())?;
    let parts: Vec<String> = marks.iter().map(|(l, ms)| format!("{l} {ms:.2}")).collect();
    Some(format!("timing (ms): {}", parts.join(", ")))
}
