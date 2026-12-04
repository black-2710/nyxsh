//! Audit log: records commands run with elevated privileges.
//!
//! Root sessions log to /var/log/nyxsh-audit.log when writable, otherwise (and
//! for normal users) to ~/.nyx_audit.log. The file is created with mode 0600.
//! NOTE: the log is written by the shell process itself, so it is a convenience
//! trail, not a tamper-proof record: a user who owns the shell can switch it off.

use std::fs::{File, OpenOptions};
use std::io::{self, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};

use crate::sysutil;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum AuditMode {
    Off,
    /// Log when running as root or when the line uses sudo/su/doas/pkexec.
    Elevated,
    All,
}

impl AuditMode {
    pub fn as_str(&self) -> &'static str {
        match self {
            AuditMode::Off => "off",
            AuditMode::Elevated => "elevated",
            AuditMode::All => "all",
        }
    }

    pub fn parse(s: &str) -> Option<AuditMode> {
        match s {
            "off" => Some(AuditMode::Off),
            "elevated" | "root" => Some(AuditMode::Elevated),
            "all" => Some(AuditMode::All),
            _ => None,
        }
    }
}

fn open_log(p: &Path) -> io::Result<File> {
    OpenOptions::new()
        .append(true)
        .create(true)
        .mode(0o600)
        .open(p)
}

pub fn log_path() -> PathBuf {
    if sysutil::euid() == 0 {
        let p = PathBuf::from("/var/log/nyxsh-audit.log");
        if open_log(&p).is_ok() {
            return p;
        }
    }
    PathBuf::from(sysutil::home_dir().unwrap_or_else(|| "/tmp".to_string())).join(".nyx_audit.log")
}

pub fn should_log(mode: AuditMode, line: &str) -> bool {
    // Nested `$(...)` shells must not log twice.
    if std::env::var_os("NYX_NESTED").is_some() {
        return false;
    }
    match mode {
        AuditMode::Off => false,
        AuditMode::All => true,
        AuditMode::Elevated => {
            sysutil::euid() == 0
                || line
                    .split_whitespace()
                    .any(|w| matches!(w, "sudo" | "su" | "doas" | "pkexec"))
        }
    }
}

pub fn record(line: &str, status: i32, note: Option<&str>) {
    let path = log_path();
    let mut f = match open_log(&path) {
        Ok(f) => f,
        Err(_) => return,
    };
    let cwd = std::env::current_dir()
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_default();
    let uid = sysutil::uid();
    let euid = sysutil::euid();
    let mut entry = format!(
        "{} user={} uid={} euid={} tty={} cwd={} status={}",
        sysutil::utc_timestamp(),
        sysutil::user_name(uid),
        uid,
        euid,
        sysutil::tty_name(),
        cwd,
        status
    );
    if let Some(n) = note {
        entry.push_str(&format!(" note=\"{}\"", n.replace('"', "'")));
    }
    entry.push_str(&format!(" cmd={}", line.replace('\n', " ")));
    let _ = writeln!(f, "{}", entry);
}

/// Last `n` lines of the audit log.
pub fn tail(n: usize) -> Vec<String> {
    let content = std::fs::read_to_string(log_path()).unwrap_or_default();
    let lines: Vec<&str> = content.lines().collect();
    let start = lines.len().saturating_sub(n);
    lines[start..].iter().map(|s| s.to_string()).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mode_parsing() {
        assert_eq!(AuditMode::parse("off"), Some(AuditMode::Off));
        assert_eq!(AuditMode::parse("all"), Some(AuditMode::All));
        assert_eq!(AuditMode::parse("nope"), None);
    }

    #[test]
    fn all_mode_always_logs_unless_nested() {
        if std::env::var_os("NYX_NESTED").is_none() {
            assert!(should_log(AuditMode::All, "ls"));
            assert!(!should_log(AuditMode::Off, "sudo ls"));
        }
    }
}
