use chrono::{DateTime, Local};
use std::borrow::Cow;
use std::fs::{File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::{LazyLock, Mutex};

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Level {
    Debug = 0,
    Info = 1,
    Warn = 2,
    Error = 3,
}

impl Level {
    pub fn as_str(self) -> &'static str {
        match self {
            Level::Debug => "DEBUG",
            Level::Info => "INFO",
            Level::Warn => "WARN",
            Level::Error => "ERROR",
        }
    }
}

pub fn parse_level(raw: &str) -> Option<Level> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "debug" => Some(Level::Debug),
        "info" => Some(Level::Info),
        "warn" => Some(Level::Warn),
        "error" => Some(Level::Error),
        _ => None,
    }
}

const MAX_LOG_BYTES: usize = 4 * 1024 * 1024;
const MAX_ARCHIVES: usize = 5;

struct LogSink {
    dir: PathBuf,
    file: Option<File>,
    bytes: usize,
}

static LOG_FILE: Mutex<Option<LogSink>> = Mutex::new(None);
static LOG_LEVEL: AtomicU8 = AtomicU8::new(Level::Info as u8);

pub(crate) fn redact_urls(message: &str) -> Cow<'_, str> {
    static URL: LazyLock<regex::Regex> = LazyLock::new(|| {
        regex::Regex::new(r#"(?i)(?:https?|dsh-launcher)://[^\s<>"'`]+"#).unwrap()
    });
    URL.replace_all(message, |captures: &regex::Captures<'_>| {
        let raw = &captures[0];
        let (scheme, rest) = raw.split_once("://").unwrap();
        let without_query = rest.split(['?', '#']).next().unwrap_or_default();
        let authority_end = without_query.find('/').unwrap_or(without_query.len());
        let userinfo_end = without_query[..authority_end].rfind('@');
        if userinfo_end.is_none() && without_query == rest {
            return raw.to_string();
        }
        let safe = &without_query[userinfo_end.map_or(0, |index| index + 1)..];
        format!("{scheme}://{safe}[已隐藏]")
    })
}

pub fn set_level(level: Level) {
    LOG_LEVEL.store(level as u8, Ordering::Relaxed);
}

pub fn init(log_dir: &Path, level: Level) -> Result<(), String> {
    let mut guard = LOG_FILE.lock().unwrap();
    std::fs::create_dir_all(log_dir).map_err(|e| format!("创建日志目录失败: {e}"))?;
    rotate_latest(log_dir)?;
    prune_archives(log_dir).map_err(|e| format!("清理应用日志归档失败: {e}"))?;
    let file = open_latest(log_dir)?;
    *guard = Some(LogSink {
        dir: log_dir.to_path_buf(),
        file: Some(file),
        bytes: 0,
    });
    set_level(level);
    Ok(())
}

fn open_latest(log_dir: &Path) -> Result<File, String> {
    OpenOptions::new()
        .create(true)
        .append(true)
        .open(log_dir.join("latest.log"))
        .map_err(|e| format!("打开 latest.log 失败: {e}"))
}

fn rotate_latest(log_dir: &Path) -> Result<(), String> {
    let latest = log_dir.join("latest.log");
    if !latest.exists() {
        return Ok(());
    }
    let modified = std::fs::metadata(&latest)
        .and_then(|m| m.modified())
        .unwrap_or(std::time::SystemTime::now());
    let dt: DateTime<Local> = modified.into();
    let base = format!(
        "{}-{:03}",
        dt.format("%Y-%m-%d-%H-%M-%S"),
        dt.timestamp_subsec_millis()
    );
    let Some(target) = pick_target(log_dir, &base) else {
        return Err("轮转日志失败：候选文件名均已存在".to_string());
    };
    std::fs::rename(&latest, &target).map_err(|e| format!("轮转日志失败 {}: {e}", target.display()))
}

fn pick_target(log_dir: &Path, base: &str) -> Option<std::path::PathBuf> {
    for num in 1..1000u32 {
        let target = log_dir.join(format!("{base}-{num}.log"));
        if !target.exists() {
            return Some(target);
        }
    }
    None
}

fn prune_archives(dir: &Path) -> std::io::Result<()> {
    static ARCHIVE: LazyLock<regex::Regex> = LazyLock::new(|| {
        regex::Regex::new(r"^[0-9]{4}(-[0-9]{2}){5}-[0-9]{3}-[1-9][0-9]{0,2}\.log$").unwrap()
    });
    let mut archives = Vec::new();
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        let name = entry.file_name();
        let Some(name) = name.to_str().filter(|name| ARCHIVE.is_match(name)) else {
            continue;
        };
        if entry.file_type()?.is_file() {
            let (stamp, suffix) = name.rsplit_once('-').unwrap();
            let sequence = suffix.trim_end_matches(".log").parse::<u16>().unwrap();
            archives.push((
                stamp.to_string(),
                sequence,
                entry.metadata()?.len(),
                entry.path(),
            ));
        }
    }
    archives.sort_unstable_by(|a, b| (&b.0, b.1).cmp(&(&a.0, a.1)));
    for (index, (_, _, bytes, path)) in archives.into_iter().enumerate() {
        if index >= MAX_ARCHIVES || bytes > MAX_LOG_BYTES as u64 {
            std::fs::remove_file(path)?;
        }
    }
    Ok(())
}

impl LogSink {
    fn append(&mut self, line: &str) -> Result<(), String> {
        let line = &line[..line.floor_char_boundary(MAX_LOG_BYTES - 1)];
        if self.bytes + line.len() + 1 > MAX_LOG_BYTES {
            self.file = None;
            rotate_latest(&self.dir)?;
            self.bytes = 0;
            prune_archives(&self.dir).map_err(|e| format!("清理应用日志归档失败: {e}"))?;
        }
        if self.file.is_none() {
            self.file = Some(open_latest(&self.dir)?);
        }
        let file = self.file.as_mut().unwrap();
        self.bytes += line.len() + 1;
        writeln!(file, "{line}").map_err(|e| format!("写入应用日志失败: {e}"))
    }
}

pub fn write(level: Level, msg: &str) {
    if (level as u8) < LOG_LEVEL.load(Ordering::Relaxed) {
        return;
    }
    let msg = redact_urls(msg);
    let now = Local::now();
    let line = format!(
        "[{}.{:03}] [{}] {}",
        now.format("%Y-%m-%d %H:%M:%S"),
        now.timestamp_subsec_millis(),
        level.as_str(),
        msg
    );
    let mut guard = LOG_FILE.lock().unwrap();
    if let Some(sink) = guard.as_mut() {
        if let Err(error) = sink.append(&line) {
            eprintln!("{}", redact_urls(&error));
        }
    }
    drop(guard);
    eprintln!("{line}");
}

#[macro_export]
macro_rules! log_debug {
    ($($arg:tt)*) => { $crate::applog::write($crate::applog::Level::Debug, &format!($($arg)*)) };
}

#[macro_export]
macro_rules! log_info {
    ($($arg:tt)*) => { $crate::applog::write($crate::applog::Level::Info, &format!($($arg)*)) };
}

#[macro_export]
macro_rules! log_warn {
    ($($arg:tt)*) => { $crate::applog::write($crate::applog::Level::Warn, &format!($($arg)*)) };
}

#[macro_export]
macro_rules! log_error {
    ($($arg:tt)*) => { $crate::applog::write($crate::applog::Level::Error, &format!($($arg)*)) };
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_level_accepts_known_names_case_insensitively() {
        assert_eq!(parse_level("debug"), Some(Level::Debug));
        assert_eq!(parse_level("INFO"), Some(Level::Info));
        assert_eq!(parse_level(" Warn "), Some(Level::Warn));
        assert_eq!(parse_level("error"), Some(Level::Error));
        assert_eq!(parse_level("trace"), None);
        assert_eq!(parse_level(""), None);
    }

    #[test]
    fn pick_target_skips_taken_sequence_numbers() {
        let dir = std::env::temp_dir().join(format!("dsh-log-test-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let base = "2026-08-27-10-22-14-123";
        assert_eq!(
            pick_target(&dir, base).unwrap().file_name().unwrap(),
            "2026-08-27-10-22-14-123-1.log"
        );
        std::fs::write(dir.join(format!("{base}-1.log")), "x").unwrap();
        std::fs::write(dir.join(format!("{base}-2.log")), "x").unwrap();
        assert_eq!(
            pick_target(&dir, base).unwrap().file_name().unwrap(),
            "2026-08-27-10-22-14-123-3.log"
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn rotate_latest_renames_to_timestamped_name() {
        let dir = std::env::temp_dir().join(format!("dsh-log-test-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("latest.log"), "first").unwrap();
        rotate_latest(&dir).unwrap();
        assert!(!dir.join("latest.log").exists());
        let rotated: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().to_string())
            .collect();
        assert_eq!(rotated.len(), 1);
        assert!(
            rotated[0].ends_with("-1.log"),
            "unexpected rotated name: {}",
            rotated[0]
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn log_redaction_keeps_diagnostics_but_removes_credentials_from_normal_and_error_messages() {
        let url =
            "https://fixture-user:fixture-pass@127.0.0.1:3080/web?%74oken=fixture-secret#private";
        let message = format!("dsh web: {url}\nerror: request for \"{url}\" timed out");
        let safe = redact_urls(&message);
        assert!(safe.contains("dsh web: https://127.0.0.1:3080/web"));
        assert!(safe.contains("timed out"));
        for secret in ["fixture-user", "fixture-pass", "fixture-secret", "#private"] {
            assert!(!safe.contains(secret), "{safe}");
        }
        assert_eq!(
            redact_urls("ready at http://127.0.0.1:3080/"),
            "ready at http://127.0.0.1:3080/"
        );
    }

    #[test]
    fn app_log_rotates_during_writes_and_limits_its_own_archives() {
        let dir = std::env::temp_dir().join(format!("dsh-log-test-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let another_log = dir.join("instance.remote.log");
        std::fs::write(&another_log, "preserve prior instance output").unwrap();
        for index in 1..=MAX_ARCHIVES {
            std::fs::write(
                dir.join(format!("2000-01-01-00-00-00-000-{index}.log")),
                "archive",
            )
            .unwrap();
        }
        let mut sink = LogSink {
            dir: dir.clone(),
            file: Some(open_latest(&dir).unwrap()),
            bytes: 0,
        };
        sink.append(&"好".repeat(MAX_LOG_BYTES / 3 + 1)).unwrap();
        sink.append("after rotation").unwrap();
        assert_eq!(
            std::fs::read_to_string(dir.join("latest.log")).unwrap(),
            "after rotation\n"
        );
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), MAX_ARCHIVES + 2);
        assert_eq!(
            std::fs::read_to_string(another_log).unwrap(),
            "preserve prior instance output"
        );
        drop(sink);
        std::fs::remove_dir_all(dir).unwrap();
    }
}
