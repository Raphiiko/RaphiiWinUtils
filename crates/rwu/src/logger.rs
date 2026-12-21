use std::{
    fs,
    io::Write,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::{Duration, SystemTime},
};

use serde_json::{Value, json};
use time::{OffsetDateTime, format_description::well_known::Rfc3339};

const MAX_AGE: Duration = Duration::from_secs(7 * 24 * 60 * 60);
const MAX_BYTES: u64 = 10 * 1024 * 1024;

/// JSON-lines logger writing `service-YYYY-MM-DD.log`. Cheap to clone; never fails the caller.
#[derive(Clone)]
pub struct Logger {
    scope: String,
    sink: Arc<Sink>,
}

struct Sink {
    dir: Option<PathBuf>,
    pruned_for: Mutex<String>,
}

impl Logger {
    pub fn new(log_dir: PathBuf, scope: &str) -> Self {
        let _ = fs::create_dir_all(&log_dir);
        Self::with_dir(Some(log_dir), scope)
    }

    /// Logs to stderr only, for tests.
    pub fn stderr() -> Self {
        Self::with_dir(None, "test")
    }

    fn with_dir(dir: Option<PathBuf>, scope: &str) -> Self {
        Self {
            scope: scope.into(),
            sink: Arc::new(Sink {
                dir,
                pruned_for: Mutex::default(),
            }),
        }
    }

    pub fn child(&self, scope: &str) -> Self {
        Self {
            scope: format!("{}:{scope}", self.scope),
            sink: self.sink.clone(),
        }
    }

    /// `meta` is an object of details, or `Value::Null` for none: `log.info("Started", json!({"port": 1}))`.
    pub fn info(&self, message: &str, meta: Value) {
        self.write("info", message, meta);
    }

    pub fn warn(&self, message: &str, meta: Value) {
        self.write("warn", message, meta);
    }

    pub fn error(&self, message: &str, meta: Value) {
        self.write("error", message, meta);
    }

    fn write(&self, level: &str, message: &str, meta: Value) {
        let mut line = json!({
            "ts": now_iso(), "level": level, "scope": self.scope, "message": message
        });
        if !meta.is_null() {
            line["meta"] = meta;
        }
        let line = format!("{line}\n");
        if let Some(dir) = &self.sink.dir {
            let _ = self.sink.append(dir, &line);
        }
        let _ = std::io::stderr().write_all(line.as_bytes());
    }
}

impl Sink {
    fn append(&self, dir: &Path, line: &str) -> std::io::Result<()> {
        // The lock also keeps lines from different threads whole.
        let mut pruned_for = self.pruned_for.lock().unwrap_or_else(|e| e.into_inner());
        let date = local_date();
        if *pruned_for != date {
            pruned_for.clone_from(&date);
            prune_logs(dir);
        }
        let path = dir.join(format!("service-{date}.log"));
        let full = fs::metadata(&path).is_ok_and(|meta| meta.len() > MAX_BYTES);
        let mut file = fs::OpenOptions::new()
            .create(true)
            .write(true)
            .append(!full)
            .truncate(full)
            .open(path)?;
        file.write_all(line.as_bytes())
    }
}

/// Current UTC time as RFC 3339 with milliseconds, like JavaScript's `toISOString`.
pub fn now_iso() -> String {
    let now = OffsetDateTime::now_utc();
    now.replace_millisecond(now.millisecond())
        .ok()
        .and_then(|now| now.format(&Rfc3339).ok())
        .unwrap_or_default()
}

/// Local date as `YYYY-MM-DD`.
pub fn local_date() -> String {
    let now = OffsetDateTime::now_local().unwrap_or_else(|_| OffsetDateTime::now_utc());
    now.date().to_string()
}

fn prune_logs(dir: &Path) {
    for entry in fs::read_dir(dir).into_iter().flatten().flatten() {
        let is_log = entry
            .path()
            .extension()
            .is_some_and(|e| e.eq_ignore_ascii_case("log"));
        let expired = entry
            .metadata()
            .and_then(|meta| meta.modified())
            .is_ok_and(|at| {
                SystemTime::now()
                    .duration_since(at)
                    .is_ok_and(|age| age > MAX_AGE)
            });
        if is_log && expired {
            let _ = fs::remove_file(entry.path());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn writes_json_lines_and_prunes_old_logs() {
        let dir = tempfile::tempdir().unwrap();
        let old = dir.path().join("service-2020-01-01.log");
        let file = fs::File::create(&old).unwrap();
        file.set_modified(SystemTime::now() - Duration::from_secs(8 * 24 * 60 * 60))
            .unwrap();
        let log = Logger::new(dir.path().into(), "app").child("part");
        log.info("Hello", json!({"a": 1}));
        assert!(!old.exists());
        let text =
            fs::read_to_string(dir.path().join(format!("service-{}.log", local_date()))).unwrap();
        let line: Value = serde_json::from_str(text.trim()).unwrap();
        assert_eq!(
            (&line["scope"], &line["meta"]["a"]),
            (&json!("app:part"), &json!(1))
        );
    }

    #[test]
    fn timestamps_have_milliseconds() {
        assert!(
            now_iso().len() <= 24 && now_iso().ends_with('Z'),
            "{}",
            now_iso()
        );
    }
}
