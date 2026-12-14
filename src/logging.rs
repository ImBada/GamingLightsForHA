//! Tiny append-only log file (%APPDATA%\GamingLightsForHA\log.txt).
//! Rotated to log.old.txt past 512 KB; consecutive identical messages are collapsed.

use std::fs::{File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

const MAX_BYTES: u64 = 512 * 1024;

struct Log {
    path: PathBuf,
    file: Option<File>,
    written: u64,
    last: String,
    repeats: u32,
}

static LOG: Mutex<Option<Log>> = Mutex::new(None);

pub fn init(path: &Path) {
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    let mut log = Log { path: path.to_path_buf(), file: None, written: 0, last: String::new(), repeats: 0 };
    log.open();
    *LOG.lock().unwrap_or_else(|e| e.into_inner()) = Some(log);
}

impl Log {
    fn open(&mut self) {
        self.written = std::fs::metadata(&self.path).map(|m| m.len()).unwrap_or(0);
        if self.written > MAX_BYTES {
            let _ = std::fs::rename(&self.path, self.path.with_extension("old.txt"));
            self.written = 0;
        }
        self.file = OpenOptions::new().create(true).append(true).open(&self.path).ok();
    }

    fn line(&mut self, text: &str) {
        let line = format!("{} {text}\n", timestamp());
        if let Some(f) = self.file.as_mut() {
            if f.write_all(line.as_bytes()).is_ok() {
                self.written += line.len() as u64;
            }
        }
        if self.written > MAX_BYTES {
            self.file = None;
            self.open();
        }
    }
}

pub fn write(args: std::fmt::Arguments) {
    let msg = args.to_string();
    if cfg!(debug_assertions) {
        eprintln!("{} {msg}", timestamp());
    }
    let mut guard = LOG.lock().unwrap_or_else(|e| e.into_inner());
    let Some(log) = guard.as_mut() else { return };
    if msg == log.last {
        log.repeats += 1;
        return;
    }
    if log.repeats > 0 {
        let note = format!("(위 메시지가 {}번 더 반복됨)", log.repeats);
        log.line(&note);
        log.repeats = 0;
    }
    log.line(&msg);
    log.last = msg;
}

/// UTC timestamp, `YYYY-MM-DD HH:MM:SSZ`.
fn timestamp() -> String {
    let secs = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0);
    let (days, rem) = (secs.div_euclid(86_400), secs.rem_euclid(86_400));
    // Civil-from-days (Howard Hinnant).
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    format!("{y:04}-{m:02}-{d:02} {:02}:{:02}:{:02}Z", rem / 3600, rem % 3600 / 60, rem % 60)
}

#[macro_export]
macro_rules! log {
    ($($arg:tt)*) => { $crate::logging::write(format_args!($($arg)*)) };
}
