//! The last lines of the log, for the dashboard. Spoken text isn't among them, because it's never logged.

use std::collections::VecDeque;
use std::fmt::{self, Write};
use std::sync::{Arc, Mutex};

use jiff::Timestamp;
use serde::Serialize;
use tracing::field::{Field, Visit};
use tracing::{Event, Level, Subscriber};
use tracing_subscriber::layer::{Context, Layer};

const KEEP: usize = 1000;
/// An engine can print very long lines.
const MAX_LINE: usize = 1000;

#[derive(Default)]
pub struct Logs(Mutex<Inner>);

#[derive(Default)]
struct Inner {
    written: u64,
    warnings: u64,
    lines: VecDeque<Line>,
}

#[derive(Debug, Clone, Serialize)]
pub struct Line {
    pub number: u64,
    pub at: Timestamp,
    /// error, warn, info, or engine for what an engine printed.
    pub level: &'static str,
    pub engine: Option<String>,
    pub text: String,
}

#[derive(Debug, Serialize)]
pub struct Summary {
    /// Warnings and errors since the start.
    pub warnings: u64,
    pub last: Option<Line>,
}

impl Logs {
    pub fn summary(&self) -> Summary {
        let inner = self.0.lock().unwrap();
        // What an engine prints is often a progress bar or a list of settings.
        let last = inner.lines.iter().rev().find(|l| l.level != "engine").cloned();
        Summary { warnings: inner.warnings, last }
    }

    pub fn since(&self, after: u64) -> Vec<Line> {
        self.0.lock().unwrap().lines.iter().filter(|l| l.number > after).cloned().collect()
    }

    fn add(&self, level: &'static str, engine: Option<String>, text: &str) {
        let mut inner = self.0.lock().unwrap();
        inner.written += 1;
        inner.warnings += u64::from(matches!(level, "warn" | "error"));
        let text = text.chars().take(MAX_LINE).collect();
        let line = Line { number: inner.written, at: Timestamp::now(), level, engine, text };
        inner.lines.push_back(line);
        if inner.lines.len() > KEEP {
            inner.lines.pop_front();
        }
    }
}

/// Puts what is logged into [`Logs`].
pub struct Keep(pub Arc<Logs>);

impl<S: Subscriber> Layer<S> for Keep {
    fn on_event(&self, event: &Event<'_>, _: Context<'_, S>) {
        let mut words = Words::default();
        event.record(&mut words);
        let level = match *event.metadata().level() {
            Level::ERROR => "error",
            Level::WARN => "warn",
            Level::INFO => "info",
            _ => "engine",
        };
        let message = words.message.strip_prefix("| ").unwrap_or(&words.message);
        self.0.add(level, words.engine, &format!("{message}{}", words.others));
    }
}

#[derive(Default)]
struct Words {
    message: String,
    engine: Option<String>,
    others: String,
}

impl Visit for Words {
    fn record_str(&mut self, field: &Field, value: &str) {
        match field.name() {
            "message" => self.message = value.to_owned(),
            "engine" => self.engine = Some(value.to_owned()),
            name => _ = write!(self.others, " {name}={value}"),
        }
    }

    fn record_debug(&mut self, field: &Field, value: &dyn fmt::Debug) {
        self.record_str(field, &format!("{value:?}"));
    }
}

#[cfg(test)]
mod tests {
    use tracing_subscriber::layer::SubscriberExt;

    use super::*;

    #[test]
    fn lines_are_kept_with_their_level() {
        let logs = Arc::new(Logs::default());
        tracing::subscriber::with_default(tracing_subscriber::registry().with(Keep(logs.clone())), || {
            tracing::info!(engine = "qwen", chars = 12, "speaking");
            tracing::warn!("a {}", "problem");
            tracing::debug!(engine = "qwen", "| loading");
        });
        let seen: Vec<_> = logs.since(0).into_iter().map(|l| (l.level, l.engine, l.text)).collect();
        let qwen = Some("qwen".to_owned());
        assert_eq!(
            seen,
            [
                ("info", qwen.clone(), "speaking chars=12".into()),
                ("warn", None, "a problem".into()),
                ("engine", qwen, "loading".into())
            ]
        );
        assert_eq!((logs.summary().warnings, logs.summary().last.unwrap().number), (1, 2));
        for _ in 0..KEEP {
            logs.add("info", None, &"x".repeat(MAX_LINE * 2));
        }
        let kept = logs.since(0);
        assert_eq!((kept.len(), kept[0].number, kept[0].text.len()), (KEEP, 4, MAX_LINE));
    }
}
