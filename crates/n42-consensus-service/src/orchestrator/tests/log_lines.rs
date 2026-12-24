//! What the code under test writes to the log.

use std::sync::{Arc, Mutex};

/// The INFO and WARN lines written on this thread that hold a text.
#[derive(Clone, Default)]
pub(super) struct LogLines {
    text: &'static str,
    lines: Arc<Mutex<Vec<String>>>,
}

struct Line(String);

impl tracing::field::Visit for Line {
    fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
        self.0 += &format!("{}={value:?} ", field.name());
    }
}

impl LogLines {
    pub(super) fn listen(text: &'static str) -> (Self, tracing::subscriber::DefaultGuard) {
        // With one dispatcher alive, a call site first reached on another test's thread
        // would be off for all of them.
        static ALIVE: std::sync::OnceLock<[tracing::Dispatch; 2]> = std::sync::OnceLock::new();
        ALIVE.get_or_init(|| [(); 2].map(|()| tracing::Dispatch::new(Self::default())));
        let lines = Self {
            text,
            ..Self::default()
        };
        let guard = tracing::subscriber::set_default(lines.clone());
        (lines, guard)
    }

    pub(super) fn take(&self) -> Vec<String> {
        std::mem::take(&mut self.lines.lock().unwrap())
    }
}

impl tracing::Subscriber for LogLines {
    fn enabled(&self, metadata: &tracing::Metadata<'_>) -> bool {
        *metadata.level() <= tracing::Level::INFO
    }
    fn new_span(&self, _: &tracing::span::Attributes<'_>) -> tracing::span::Id {
        tracing::span::Id::from_u64(1)
    }
    fn record(&self, _: &tracing::span::Id, _: &tracing::span::Record<'_>) {}
    fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::span::Id) {}
    fn event(&self, event: &tracing::Event<'_>) {
        let mut line = Line(String::new());
        event.record(&mut line);
        if line.0.contains(self.text) {
            self.lines.lock().unwrap().push(line.0);
        }
    }
    fn enter(&self, _: &tracing::span::Id) {}
    fn exit(&self, _: &tracing::span::Id) {}
}
