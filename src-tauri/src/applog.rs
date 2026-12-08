use crate::err;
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
        ["DEBUG", "INFO", "WARN", "ERROR"][self as usize]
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
pub(crate) fn redact_urls(msg: &str) -> Cow<'_, str> {
    static URL: LazyLock<regex::Regex> = LazyLock::new(|| {
        regex::Regex::new(r#"(?i)(?:https?|dsh-launcher)://[^\s<>"'`]+"#).unwrap()
    });
    URL.replace_all(msg, |c: &regex::Captures<'_>| {
        let raw = &c[0];
        let (sc, rest) = raw.split_once("://").unwrap();
        let nq = rest.split(['?', '#']).next().unwrap_or_default();
        let ue = nq[..nq.find('/').unwrap_or(nq.len())].rfind('@');
        if ue.is_none() && nq == rest {
            raw.into()
        } else {
            format!("{sc}://{}[已隐藏]", &nq[ue.map_or(0, |i| i + 1)..])
        }
    })
}
pub fn set_level(l: Level) {
    LOG_LEVEL.store(l as u8, Ordering::Relaxed);
}
pub fn init(dir: &Path, level: Level) -> Result<(), String> {
    let mut g = LOG_FILE.lock().unwrap();
    std::fs::create_dir_all(dir).map_err(err("创建日志目录失败"))?;
    rotate_latest(dir)?;
    prune_archives(dir).map_err(err("清理应用日志归档失败"))?;
    *g = Some(LogSink {
        dir: dir.into(),
        file: Some(open_latest(dir)?),
        bytes: 0,
    });
    set_level(level);
    Ok(())
}
fn open_latest(dir: &Path) -> Result<File, String> {
    OpenOptions::new()
        .create(true)
        .append(true)
        .open(dir.join("latest.log"))
        .map_err(err("打开 latest.log 失败"))
}
fn rotate_latest(dir: &Path) -> Result<(), String> {
    let latest = dir.join("latest.log");
    if !latest.exists() {
        return Ok(());
    }
    let dt: DateTime<Local> = std::fs::metadata(&latest)
        .and_then(|m| m.modified())
        .unwrap_or_else(|_| std::time::SystemTime::now())
        .into();
    let base = format!(
        "{}-{:03}",
        dt.format("%Y-%m-%d-%H-%M-%S"),
        dt.timestamp_subsec_millis()
    );
    let tgt = (1..1000u32)
        .map(|n| dir.join(format!("{base}-{n}.log")))
        .find(|p| !p.exists())
        .ok_or("轮转日志失败：候选文件名均已存在")?;
    std::fs::rename(&latest, &tgt).map_err(|e| format!("轮转日志失败 {}: {e}", tgt.display()))
}
fn prune_archives(dir: &Path) -> std::io::Result<()> {
    static RE: LazyLock<regex::Regex> = LazyLock::new(|| {
        regex::Regex::new(r"^[0-9]{4}(-[0-9]{2}){5}-[0-9]{3}-[1-9][0-9]{0,2}\.log$").unwrap()
    });
    let mut list = vec![];
    for e in std::fs::read_dir(dir)? {
        let e = e?;
        let n = e.file_name();
        let Some(s) = n.to_str().filter(|s| RE.is_match(s)) else {
            continue;
        };
        if e.file_type()?.is_file() {
            let (st, suf) = s.rsplit_once('-').unwrap();
            list.push((
                st.to_string(),
                suf.trim_end_matches(".log").parse::<u16>().unwrap(),
                e.metadata()?.len(),
                e.path(),
            ));
        }
    }
    list.sort_unstable_by(|a, b| (&b.0, b.1).cmp(&(&a.0, a.1)));
    for (i, (_, _, b, p)) in list.into_iter().enumerate() {
        if i >= MAX_ARCHIVES || b > MAX_LOG_BYTES as u64 {
            std::fs::remove_file(p)?;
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
            prune_archives(&self.dir).map_err(err("清理应用日志归档失败"))?;
        }
        if self.file.is_none() {
            self.file = Some(open_latest(&self.dir)?);
        }
        self.bytes += line.len() + 1;
        writeln!(self.file.as_mut().unwrap(), "{line}").map_err(err("写入应用日志失败"))
    }
}
pub fn write(level: Level, msg: &str) {
    if (level as u8) < LOG_LEVEL.load(Ordering::Relaxed) {
        return;
    }
    let now = Local::now();
    let line = format!(
        "[{}.{:03}] [{}] {}",
        now.format("%Y-%m-%d %H:%M:%S"),
        now.timestamp_subsec_millis(),
        level.as_str(),
        redact_urls(msg)
    );
    if let Some(sink) = LOG_FILE.lock().unwrap().as_mut() {
        if let Err(e) = sink.append(&line) {
            eprintln!("{}", redact_urls(&e));
        }
    }
    eprintln!("{line}");
}
#[macro_export]
macro_rules! log_debug { ($($a:tt)*) => { $crate::applog::write($crate::applog::Level::Debug, &format!($($a)*)) }; }
#[macro_export]
macro_rules! log_info { ($($a:tt)*) => { $crate::applog::write($crate::applog::Level::Info, &format!($($a)*)) }; }
#[macro_export]
macro_rules! log_warn { ($($a:tt)*) => { $crate::applog::write($crate::applog::Level::Warn, &format!($($a)*)) }; }
#[macro_export]
macro_rules! log_error { ($($a:tt)*) => { $crate::applog::write($crate::applog::Level::Error, &format!($($a)*)) }; }

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::TempDir;

    #[test]
    fn parse_redact_rotate_and_prune_work() {
        assert_eq!(parse_level(" Warn "), Some(Level::Warn));
        assert!(parse_level("nope").is_none());
        assert_eq!(redact_urls("http://u:p@h/a?t=1"), "http://h/a[已隐藏]");
        assert_eq!(
            redact_urls("http://127.0.0.1:8080/ok"),
            "http://127.0.0.1:8080/ok"
        );
        let d = TempDir::new("applog");
        let mut sink = LogSink {
            dir: d.0.clone(),
            file: Some(open_latest(&d.0).unwrap()),
            bytes: 0,
        };
        let big = "a".repeat(MAX_LOG_BYTES / 2);
        for _ in 0..14 {
            sink.append(&big).unwrap();
        }
        let n = std::fs::read_dir(&d.0)
            .unwrap()
            .flatten()
            .filter(|e| e.file_name() != "latest.log")
            .count();
        assert!(n <= MAX_ARCHIVES && n > 0);
    }
}
