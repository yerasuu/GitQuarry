use std::io::Write;
use std::sync::{Arc, Mutex, Once};

#[derive(Clone, Default)]
struct Logs(Arc<Mutex<Vec<u8>>>);

impl Write for Logs {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// The warnings logged while `f` runs, one per line. Only what this thread
/// logs: work `f` hands to another thread isn't seen.
pub fn warnings(f: impl FnOnce()) -> String {
    lines_at(&["WARN"], f)
}

/// [`warnings`] with the errors too, for what is logged as one.
pub fn warnings_and_errors(f: impl FnOnce()) -> String {
    lines_at(&["WARN", "ERROR"], f)
}

fn lines_at(levels: &[&str], f: impl FnOnce()) -> String {
    // tracing caches, process-wide, whether anyone listens to a log call, and
    // may ask only the thread that first reaches it. Without a default for the
    // threads outside `f`, a test running next to this one can switch off the
    // very warning `f` is about to log.
    static LISTEN_EVERYWHERE: Once = Once::new();
    LISTEN_EVERYWHERE.call_once(|| {
        let sink = tracing_subscriber::fmt().with_writer(std::io::sink).finish();
        // An error means the test binary has a default of its own, which will do.
        let _ = tracing::subscriber::set_global_default(sink);
    });
    let logs = Logs::default();
    let writer = logs.clone();
    let subscriber = tracing_subscriber::fmt()
        .with_ansi(false)
        .with_writer(move || writer.clone())
        .finish();
    tracing::subscriber::with_default(subscriber, f);
    let text = String::from_utf8(logs.0.lock().unwrap().clone()).unwrap();
    text.lines()
        .filter(|line| levels.iter().any(|level| line.contains(level)))
        .collect::<Vec<_>>()
        .join("\n")
}
