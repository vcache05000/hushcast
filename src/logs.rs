//! Rolling in-memory log capture for the desktop app.
//!
//! Every `tracing` event is mirrored into a bounded buffer that keeps only the
//! last [`RETENTION`] (10 minutes) of lines. The buffer can be exported to a
//! timestamped text file from the GUI (Logs tab) or the CLI (`e` command).

use anyhow::{Context, Result};
use std::collections::VecDeque;
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tracing::field::{Field, Visit};
use tracing::{Event, Level, Subscriber};
use tracing_subscriber::layer::{Context as LayerContext, Layer};
use tracing_subscriber::prelude::*;

/// How long log lines are kept in memory.
pub const RETENTION: Duration = Duration::from_secs(10 * 60);

/// Hard cap so a log flood cannot grow memory without bound.
const MAX_ENTRIES: usize = 20_000;

/// A single captured log line.
#[derive(Debug, Clone)]
pub struct LogEntry {
    pub at: SystemTime,
    pub level: Level,
    pub target: String,
    pub message: String,
}

#[derive(Default)]
struct Inner {
    entries: VecDeque<LogEntry>,
}

/// Thread-safe rolling log buffer shared by the tracing layer and the UI.
#[derive(Clone, Default)]
pub struct LogBuffer {
    inner: Arc<Mutex<Inner>>,
}

impl LogBuffer {
    pub fn new() -> Self {
        Self::default()
    }

    /// Append a line, dropping anything older than [`RETENTION`].
    pub fn push(&self, entry: LogEntry) {
        let mut inner = self.inner.lock().unwrap();
        prune_locked(&mut inner);
        if inner.entries.len() >= MAX_ENTRIES {
            inner.entries.pop_front();
        }
        inner.entries.push_back(entry);
    }

    /// Drop lines older than [`RETENTION`] (called periodically by the UI).
    pub fn prune(&self) {
        let mut inner = self.inner.lock().unwrap();
        prune_locked(&mut inner);
    }

    /// Current retained lines, oldest first.
    pub fn snapshot(&self) -> Vec<LogEntry> {
        let mut inner = self.inner.lock().unwrap();
        prune_locked(&mut inner);
        inner.entries.iter().cloned().collect()
    }

    pub fn len(&self) -> usize {
        self.inner.lock().unwrap().entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub fn clear(&self) {
        self.inner.lock().unwrap().entries.clear();
    }

    /// Render the retained lines as plain text (no trailing newline).
    pub fn to_text(&self) -> String {
        self.snapshot()
            .iter()
            .map(format_entry)
            .collect::<Vec<_>>()
            .join("\n")
    }

    /// Write the retained lines to `<config_dir>/logs/hushcast-logs-<stamp>.txt`.
    pub fn export(&self, config_dir: &Path) -> Result<PathBuf> {
        let dir = config_dir.join("logs");
        std::fs::create_dir_all(&dir)
            .with_context(|| format!("failed to create {}", dir.display()))?;

        let now = SystemTime::now();
        let path = dir.join(format!("hushcast-logs-{}.txt", utc_stamp(now)));
        let entries = self.snapshot();

        let mut text = format!(
            "# Hushcast logs — exported {} — {} line(s), last {} min\n",
            utc_datetime(now),
            entries.len(),
            RETENTION.as_secs() / 60
        );
        for entry in &entries {
            text.push_str(&format_entry(entry));
            text.push('\n');
        }

        std::fs::write(&path, text)
            .with_context(|| format!("failed to write {}", path.display()))?;
        Ok(path)
    }
}

fn prune_locked(inner: &mut Inner) {
    let cutoff = SystemTime::now()
        .checked_sub(RETENTION)
        .unwrap_or(UNIX_EPOCH);
    while let Some(front) = inner.entries.front() {
        if front.at < cutoff {
            inner.entries.pop_front();
        } else {
            break;
        }
    }
}

fn format_entry(entry: &LogEntry) -> String {
    format!(
        "[{}] {:<5} {}: {}",
        utc_datetime(entry.at),
        entry.level.as_str(),
        entry.target,
        entry.message
    )
}

/// `HH:MM:SS.mmm` clock string used by the live log view.
pub fn clock(at: SystemTime) -> String {
    let t = utc_time(at);
    format!(
        "{:02}:{:02}:{:02}.{:03}",
        t.hour, t.minute, t.second, t.millis
    )
}

fn utc_datetime(at: SystemTime) -> String {
    let t = utc_time(at);
    format!(
        "{:04}-{:02}-{:02} {:02}:{:02}:{:02}.{:03}",
        t.year, t.month, t.day, t.hour, t.minute, t.second, t.millis
    )
}

fn utc_stamp(at: SystemTime) -> String {
    let t = utc_time(at);
    format!(
        "{:04}{:02}{:02}-{:02}{:02}{:02}-{:03}",
        t.year, t.month, t.day, t.hour, t.minute, t.second, t.millis
    )
}

struct UtcTime {
    year: i64,
    month: u32,
    day: u32,
    hour: u32,
    minute: u32,
    second: u32,
    millis: u32,
}

fn utc_time(at: SystemTime) -> UtcTime {
    let dur = at.duration_since(UNIX_EPOCH).unwrap_or(Duration::ZERO);
    let secs = dur.as_secs() as i64;
    let days = secs.div_euclid(86_400);
    let sod = secs.rem_euclid(86_400) as u32;
    let (year, month, day) = civil_from_days(days);
    UtcTime {
        year,
        month,
        day,
        hour: sod / 3600,
        minute: (sod % 3600) / 60,
        second: sod % 60,
        millis: dur.subsec_millis(),
    }
}

/// Howard Hinnant's civil-from-days algorithm (proleptic Gregorian, UTC).
fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = (if z >= 0 { z } else { z - 146_096 }) / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let month = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (if month <= 2 { y + 1 } else { y }, month, day)
}

/// Install the global tracing subscriber and return the shared log buffer.
///
/// Console output is unchanged; every event is additionally captured in memory.
pub fn init() -> LogBuffer {
    let buffer = LogBuffer::new();
    let filter = tracing_subscriber::EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| "hushcast=info".into());

    tracing_subscriber::registry()
        .with(filter)
        .with(tracing_subscriber::fmt::layer().with_ansi(false))
        .with(CaptureLayer {
            buffer: buffer.clone(),
        })
        .init();

    buffer
}

struct CaptureLayer {
    buffer: LogBuffer,
}

impl<S: Subscriber> Layer<S> for CaptureLayer {
    fn on_event(&self, event: &Event<'_>, _ctx: LayerContext<'_, S>) {
        let meta = event.metadata();
        let mut visitor = EventVisitor::default();
        event.record(&mut visitor);
        self.buffer.push(LogEntry {
            at: SystemTime::now(),
            level: *meta.level(),
            target: meta.target().to_string(),
            message: visitor.finish(),
        });
    }
}

#[derive(Default)]
struct EventVisitor {
    message: String,
    fields: Vec<(String, String)>,
}

impl EventVisitor {
    fn record(&mut self, field: &Field, value: String) {
        if field.name() == "message" {
            self.message = value;
        } else {
            self.fields.push((field.name().to_string(), value));
        }
    }

    fn finish(self) -> String {
        let mut out = self.message;
        for (key, value) in self.fields {
            if !out.is_empty() {
                out.push(' ');
            }
            out.push_str(&key);
            out.push('=');
            out.push_str(&value);
        }
        out
    }
}

impl Visit for EventVisitor {
    fn record_str(&mut self, field: &Field, value: &str) {
        self.record(field, value.to_string());
    }

    fn record_debug(&mut self, field: &Field, value: &dyn fmt::Debug) {
        self.record(field, format!("{value:?}"));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(at: SystemTime, message: &str) -> LogEntry {
        LogEntry {
            at,
            level: Level::INFO,
            target: "test".into(),
            message: message.into(),
        }
    }

    #[test]
    fn civil_dates_match_known_utc_instants() {
        assert_eq!(civil_from_days(0), (1970, 1, 1));
        // 1_700_000_000 = 2023-11-14T22:13:20Z
        let t = utc_time(UNIX_EPOCH + Duration::from_secs(1_700_000_000));
        assert_eq!((t.year, t.month, t.day), (2023, 11, 14));
        assert_eq!((t.hour, t.minute, t.second), (22, 13, 20));
    }

    #[test]
    fn buffer_drops_lines_older_than_retention() {
        let buffer = LogBuffer::new();
        let now = SystemTime::now();
        buffer.push(entry(now - RETENTION - Duration::from_secs(1), "old"));
        buffer.push(entry(now, "fresh"));

        let lines: Vec<String> = buffer.snapshot().into_iter().map(|e| e.message).collect();
        assert_eq!(lines, vec!["fresh".to_string()]);
    }

    #[test]
    fn export_writes_timestamped_file() {
        let buffer = LogBuffer::new();
        buffer.push(entry(SystemTime::now(), "hello export"));
        let dir = std::env::temp_dir().join(format!(
            "hushcast-log-test-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);

        let path = buffer.export(&dir).expect("export should succeed");
        let text = std::fs::read_to_string(&path).expect("exported file should exist");
        assert!(text.contains("hello export"));
        assert!(path.starts_with(dir.join("logs")));

        let _ = std::fs::remove_dir_all(&dir);
    }
}
