//! `health`: one table that answers "what is wrong with this machine?".
//!
//! Structure: `gather()` reads the system into a `Facts` value (all the I/O),
//! `evaluate()` is a pure function turning facts into checks with a status
//! (ok / warn / crit / unknown) and a hint naming the next command to run.
//! Tests seed `Facts` directly, and shell-level tests point NYX_PROC_ROOT at
//! a fixture directory and put fake systemctl/timedatectl first in PATH.
//!
//! Exit status of `health` as the last pipeline stage: 0 all ok, 1 warnings,
//! 2 critical.

use std::cmp::Ordering;
use std::fs;
use std::process::{Command, Stdio};

use crate::backends::{Env, Family};
use crate::shell::Shell;
use crate::sysutil::human_size;
use crate::value::{to_json, Column, Table, Value};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Status {
    Ok,
    Unknown,
    Warn,
    Crit,
}

impl Status {
    pub fn as_str(&self) -> &'static str {
        match self {
            Status::Ok => "ok",
            Status::Unknown => "unknown",
            Status::Warn => "warn",
            Status::Crit => "crit",
        }
    }
}

#[derive(Clone, Debug)]
pub struct Check {
    pub name: &'static str,
    pub status: Status,
    pub value: String,
    pub hint: String,
}

#[derive(Clone, Debug)]
pub struct DiskFact {
    pub mount: String,
    pub use_pct: f64,
    pub iuse_pct: f64,
}

#[derive(Default, Clone, Debug)]
pub struct Facts {
    /// None: could not be determined (no systemd).
    pub failed_units: Option<Vec<String>>,
    pub disks: Vec<DiskFact>,
    pub mem_total: u64,
    pub mem_avail: u64,
    pub swap_total: u64,
    pub swap_used: u64,
    pub load1: f64,
    pub cpus: usize,
    pub zombies: usize,
    pub time_synced: Option<bool>,
    /// None: not applicable on this distribution.
    pub reboot_required: Option<bool>,
    /// None: not checked (only with --full).
    pub updates: Option<usize>,
    pub failed_logins: Option<usize>,
}

fn mk(name: &'static str, status: Status, value: String, hint: &str) -> Check {
    Check {
        name,
        status,
        value,
        hint: hint.to_string(),
    }
}

/// Higher is worse: warn at `warn`, crit at `crit`.
fn level_high(v: f64, warn: f64, crit: f64) -> Status {
    if v >= crit {
        Status::Crit
    } else if v >= warn {
        Status::Warn
    } else {
        Status::Ok
    }
}

/// Lower is worse: warn below `warn`, crit below `crit`.
fn level_low(v: f64, warn: f64, crit: f64) -> Status {
    if v < crit {
        Status::Crit
    } else if v < warn {
        Status::Warn
    } else {
        Status::Ok
    }
}

pub fn evaluate(f: &Facts) -> Vec<Check> {
    let mut out: Vec<Check> = Vec::new();

    // failed units
    out.push(match &f.failed_units {
        None => mk(
            "failed units",
            Status::Unknown,
            "unknown".to_string(),
            "systemd is not available here",
        ),
        Some(u) if u.is_empty() => mk("failed units", Status::Ok, "none".to_string(), ""),
        Some(u) => {
            let mut names = u.iter().take(3).cloned().collect::<Vec<_>>().join(", ");
            if u.len() > 3 {
                names.push_str(&format!(" +{}", u.len() - 3));
            }
            let st = if u.len() >= 3 { Status::Crit } else { Status::Warn };
            mk(
                "failed units",
                st,
                names,
                &format!("svc failed   then: why {}", u[0]),
            )
        }
    });

    // disk space
    let worst_disk = f
        .disks
        .iter()
        .max_by(|a, b| a.use_pct.partial_cmp(&b.use_pct).unwrap_or(Ordering::Equal));
    out.push(match worst_disk {
        None => mk(
            "disk space",
            Status::Unknown,
            "no filesystems found".to_string(),
            "",
        ),
        Some(d) => mk(
            "disk space",
            level_high(d.use_pct, 80.0, 90.0),
            format!("{} {:.0}%", d.mount, d.use_pct),
            &format!("findbig --dirs {}", d.mount),
        ),
    });

    // inodes
    let worst_inode = f
        .disks
        .iter()
        .max_by(|a, b| a.iuse_pct.partial_cmp(&b.iuse_pct).unwrap_or(Ordering::Equal));
    out.push(match worst_inode {
        None => mk("inodes", Status::Unknown, "no filesystems found".to_string(), ""),
        Some(d) => mk(
            "inodes",
            level_high(d.iuse_pct, 80.0, 90.0),
            format!("{} {:.0}%", d.mount, d.iuse_pct),
            &format!("many small files? findbig --dirs {}", d.mount),
        ),
    });

    // memory
    out.push(if f.mem_total == 0 {
        mk("memory", Status::Unknown, "unknown".to_string(), "")
    } else {
        let avail = f.mem_avail as f64 * 100.0 / f.mem_total as f64;
        mk(
            "memory",
            level_low(avail, 10.0, 5.0),
            format!("{:.0}% available ({})", avail, human_size(f.mem_avail)),
            "procs -s mem -n 5",
        )
    });

    // swap
    out.push(if f.swap_total == 0 {
        mk("swap", Status::Ok, "none".to_string(), "")
    } else {
        let pct = f.swap_used as f64 * 100.0 / f.swap_total as f64;
        mk(
            "swap",
            level_high(pct, 50.0, 90.0),
            format!("{:.0}% used", pct),
            "procs -s mem -n 5",
        )
    });

    // load
    let cpus = f.cpus.max(1);
    let ratio = f.load1 / cpus as f64;
    out.push(mk(
        "load",
        level_high(ratio, 1.0, 2.0),
        format!("{:.2} on {} cpus", f.load1, cpus),
        "procs -n 5",
    ));

    // zombies
    out.push(mk(
        "zombies",
        level_high(f.zombies as f64, 1.0, 20.0),
        if f.zombies == 0 {
            "none".to_string()
        } else {
            f.zombies.to_string()
        },
        "procs | where state eq Z",
    ));

    // time sync
    out.push(match f.time_synced {
        Some(true) => mk("time sync", Status::Ok, "synchronized".to_string(), ""),
        Some(false) => mk(
            "time sync",
            Status::Warn,
            "not synchronized".to_string(),
            "check chrony / systemd-timesyncd",
        ),
        None => mk("time sync", Status::Unknown, "unknown".to_string(), ""),
    });

    // reboot required (only where we can tell)
    if let Some(r) = f.reboot_required {
        out.push(if r {
            mk(
                "reboot",
                Status::Warn,
                "required".to_string(),
                "schedule a reboot (a kernel or core library was updated)",
            )
        } else {
            mk("reboot", Status::Ok, "not required".to_string(), "")
        });
    }

    // pending updates (--full)
    if let Some(n) = f.updates {
        out.push(if n == 0 {
            mk("updates", Status::Ok, "none pending".to_string(), "")
        } else {
            mk(
                "updates",
                Status::Warn,
                format!("{} pending", n),
                "pkg outdated",
            )
        });
    }

    // failed logins (--full)
    if let Some(n) = f.failed_logins {
        out.push(mk(
            "failed logins",
            level_high(n as f64, 20.0, 200.0),
            format!("{} in 24h", n),
            "logs sshd --since \"24 hours ago\"",
        ));
    }

    out
}

// ------------------------------------------------------------ parsers

/// Unit names from `systemctl --failed --no-legend --plain`.
pub fn parse_failed_units(text: &str) -> Vec<String> {
    text.lines()
        .filter_map(|l| {
            let mut it = l.split_whitespace();
            let first = it.next()?;
            let name = if first == "●" || first == "*" || first == "x" {
                it.next()?
            } else {
                first
            };
            if name.contains('.') {
                Some(name.to_string())
            } else {
                None
            }
        })
        .collect()
}

/// `timedatectl show -p NTPSynchronized --value`
pub fn parse_ntp(text: &str) -> Option<bool> {
    match text.trim().to_lowercase().as_str() {
        "yes" => Some(true),
        "no" => Some(false),
        _ => None,
    }
}

/// Counts pending updates in the output of the distro's "what is outdated" command.
pub fn parse_updates(family: Family, text: &str) -> usize {
    match family {
        Family::Debian => text.lines().filter(|l| l.starts_with("Inst ")).count(),
        Family::RedHat => {
            let mut n = 0;
            for l in text.lines() {
                if l.starts_with("Obsoleting") {
                    break;
                }
                let words: Vec<&str> = l.split_whitespace().collect();
                if words.len() >= 3 && words[0].contains('.') {
                    n += 1;
                }
            }
            n
        }
        Family::Arch => text.lines().filter(|l| !l.trim().is_empty()).count(),
        Family::Suse => text
            .lines()
            .filter(|l| l.trim_start().starts_with("v |"))
            .count(),
        Family::Alpine => text.lines().filter(|l| l.contains(" < ")).count(),
        Family::Unknown => 0,
    }
}

pub fn parse_failed_logins(text: &str) -> usize {
    text.lines()
        .filter(|l| l.contains("Failed password") || l.contains("Invalid user"))
        .count()
}

// ------------------------------------------------------------- gathering

/// Runs a command, returning (exit status, stdout). `None` if it cannot run.
pub fn run_capture<S: AsRef<str>>(argv: &[S]) -> Option<(i32, String)> {
    if argv.is_empty() {
        return None;
    }
    let out = Command::new(argv[0].as_ref())
        .args(argv[1..].iter().map(|s| s.as_ref()))
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    Some((
        out.status.code().unwrap_or(-1),
        String::from_utf8_lossy(&out.stdout).into_owned(),
    ))
}

/// Like `run_capture` but stdout and stderr are combined (for config tests).
pub fn run_capture_all<S: AsRef<str>>(argv: &[S]) -> Option<(i32, String)> {
    if argv.is_empty() {
        return None;
    }
    let out = Command::new(argv[0].as_ref())
        .args(argv[1..].iter().map(|s| s.as_ref()))
        .stdin(Stdio::null())
        .output()
        .ok()?;
    let mut text = String::from_utf8_lossy(&out.stderr).into_owned();
    text.push_str(&String::from_utf8_lossy(&out.stdout));
    Some((out.status.code().unwrap_or(-1), text))
}

fn kb_value(text: &str, key: &str) -> u64 {
    text.lines()
        .find(|l| l.starts_with(key))
        .and_then(|l| l.split_whitespace().nth(1))
        .and_then(|x| x.parse::<u64>().ok())
        .unwrap_or(0)
        * 1024
}

fn count_zombies(proc_root: &str) -> usize {
    let mut n = 0;
    if let Ok(rd) = fs::read_dir(proc_root) {
        for e in rd.flatten() {
            let name = e.file_name();
            let is_pid = name
                .to_str()
                .map(|s| !s.is_empty() && s.chars().all(|c| c.is_ascii_digit()))
                .unwrap_or(false);
            if !is_pid {
                continue;
            }
            if let Ok(stat) = fs::read_to_string(e.path().join("stat")) {
                if let Some(i) = stat.rfind(')') {
                    if stat[i + 1..].trim_start().starts_with('Z') {
                        n += 1;
                    }
                }
            }
        }
    }
    n
}

pub fn gather(full: bool) -> Facts {
    let root = std::env::var("NYX_PROC_ROOT").unwrap_or_else(|_| "/proc".to_string());
    let env = Env::detect();
    let mut f = Facts::default();

    let mi = fs::read_to_string(format!("{}/meminfo", root)).unwrap_or_default();
    f.mem_total = kb_value(&mi, "MemTotal:");
    f.mem_avail = kb_value(&mi, "MemAvailable:");
    f.swap_total = kb_value(&mi, "SwapTotal:");
    f.swap_used = f.swap_total.saturating_sub(kb_value(&mi, "SwapFree:"));

    f.load1 = fs::read_to_string(format!("{}/loadavg", root))
        .ok()
        .and_then(|s| s.split_whitespace().next().and_then(|x| x.parse::<f64>().ok()))
        .unwrap_or(0.0);
    let cpuinfo = fs::read_to_string(format!("{}/cpuinfo", root)).unwrap_or_default();
    let n = cpuinfo.lines().filter(|l| l.starts_with("processor")).count();
    f.cpus = if n > 0 {
        n
    } else {
        std::thread::available_parallelism().map(|x| x.get()).unwrap_or(1)
    };
    f.zombies = count_zombies(&root);

    f.disks = crate::admin::disk_rows(false)
        .into_iter()
        .map(|d| DiskFact {
            mount: d.mount,
            use_pct: d.pct,
            iuse_pct: d.ipct,
        })
        .collect();

    f.failed_units = match run_capture(&[
        "systemctl",
        "--failed",
        "--no-legend",
        "--plain",
        "--no-pager",
    ]) {
        Some((0, out)) => Some(parse_failed_units(&out)),
        _ => None,
    };

    f.time_synced = match run_capture(&["timedatectl", "show", "-p", "NTPSynchronized", "--value"]) {
        Some((0, out)) => parse_ntp(&out),
        _ => None,
    };

    f.reboot_required = match env.family {
        Family::Debian => {
            let p = std::env::var("NYX_REBOOT_FILE")
                .unwrap_or_else(|_| "/var/run/reboot-required".to_string());
            Some(std::path::Path::new(&p).exists())
        }
        Family::RedHat => match run_capture(&["needs-restarting", "-r"]) {
            Some((1, _)) => Some(true),
            Some((0, _)) => Some(false),
            _ => None,
        },
        _ => None,
    };

    if full {
        let cmd: Option<Vec<&str>> = match env.family {
            Family::Debian => Some(vec!["apt-get", "-s", "upgrade"]),
            Family::RedHat => Some(vec![if env.has_dnf { "dnf" } else { "yum" }, "-q", "check-update"]),
            Family::Arch => Some(vec!["pacman", "-Qu"]),
            Family::Suse => Some(vec!["zypper", "-q", "list-updates"]),
            Family::Alpine => Some(vec!["apk", "version", "-l", "<"]),
            Family::Unknown => None,
        };
        if let Some(c) = cmd {
            if let Some((_, out)) = run_capture(&c) {
                f.updates = Some(parse_updates(env.family, &out));
            }
        }
        f.failed_logins = match run_capture(&[
            "journalctl",
            "--no-pager",
            "-q",
            "--since",
            "24 hours ago",
            "-u",
            "ssh",
            "-u",
            "sshd",
        ]) {
            Some((0, out)) => Some(parse_failed_logins(&out)),
            _ => None,
        };
    }
    f
}

// ---------------------------------------------------------------- command

const HEALTH_USAGE: &str = "usage: health [--full] [--json]\n  --full   also check pending updates and failed logins (slower)\n  --json   print the checks as JSON\nexit status: 0 all ok, 1 warnings, 2 critical";

/// Turns checks into the result table and the process exit status.
pub fn checks_table(checks: &[Check]) -> (Table, i32) {
    let mut t = Table::new(vec![
        Column::plain("check"),
        Column::status("status"),
        Column::plain("value"),
        Column::plain("hint"),
    ]);
    let mut ncrit = 0;
    let mut nwarn = 0;
    for c in checks {
        match c.status {
            Status::Crit => ncrit += 1,
            Status::Warn => nwarn += 1,
            _ => {}
        }
        t.rows.push(vec![
            Value::Str(c.name.to_string()),
            Value::Str(c.status.as_str().to_string()),
            Value::Str(c.value.clone()),
            Value::Str(c.hint.clone()),
        ]);
    }
    if ncrit > 0 {
        t.notes
            .push(format!("! {} critical, {} warning(s)", ncrit, nwarn));
    } else if nwarn > 0 {
        t.notes.push(format!("{} warning(s)", nwarn));
    } else {
        t.notes.push("all checks passed".to_string());
    }
    let code = if ncrit > 0 {
        2
    } else if nwarn > 0 {
        1
    } else {
        0
    };
    (t, code)
}

pub fn health(sh: &mut Shell, args: &[String]) -> Result<Value, i32> {
    let mut json = false;
    let mut full = false;
    for a in args {
        match a.as_str() {
            "--json" => json = true,
            "--full" => full = true,
            "-h" | "--help" => return Ok(Value::Str(HEALTH_USAGE.to_string())),
            other => {
                eprintln!("health: unknown option '{}'\n{}", other, HEALTH_USAGE);
                return Err(2);
            }
        }
    }
    let facts = gather(full);
    let checks = evaluate(&facts);
    let (table, code) = checks_table(&checks);
    sh.stage_status = Some(code);
    if json {
        Ok(Value::Str(to_json(&Value::Table(table), true)))
    } else {
        Ok(Value::Table(table))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A machine with nothing wrong.
    fn healthy() -> Facts {
        Facts {
            failed_units: Some(vec![]),
            disks: vec![DiskFact {
                mount: "/".to_string(),
                use_pct: 40.0,
                iuse_pct: 10.0,
            }],
            mem_total: 8 << 30,
            mem_avail: 4 << 30,
            swap_total: 2 << 30,
            swap_used: 0,
            load1: 0.3,
            cpus: 4,
            zombies: 0,
            time_synced: Some(true),
            reboot_required: Some(false),
            updates: None,
            failed_logins: None,
        }
    }

    fn status_of(checks: &[Check], name: &str) -> Status {
        checks.iter().find(|c| c.name == name).unwrap().status
    }

    #[test]
    fn a_healthy_machine_is_all_ok() {
        let c = evaluate(&healthy());
        assert!(c.iter().all(|x| x.status == Status::Ok), "{:?}", c);
        let (t, code) = checks_table(&c);
        assert_eq!(code, 0);
        assert_eq!(t.rows.len(), c.len());
    }

    #[test]
    fn failed_units_are_flagged() {
        let mut f = healthy();
        f.failed_units = Some(vec!["foo.service".to_string()]);
        let c = evaluate(&f);
        assert_eq!(status_of(&c, "failed units"), Status::Warn);
        assert!(c[0].hint.contains("why foo.service"));
        f.failed_units = Some(vec!["a.service".into(), "b.service".into(), "c.service".into(), "d.service".into()]);
        let c = evaluate(&f);
        assert_eq!(status_of(&c, "failed units"), Status::Crit);
        assert!(c[0].value.contains("+1"));
        f.failed_units = None;
        assert_eq!(status_of(&evaluate(&f), "failed units"), Status::Unknown);
    }

    #[test]
    fn disk_and_inode_thresholds() {
        let mut f = healthy();
        f.disks[0].use_pct = 85.0;
        assert_eq!(status_of(&evaluate(&f), "disk space"), Status::Warn);
        f.disks[0].use_pct = 95.0;
        let c = evaluate(&f);
        assert_eq!(status_of(&c, "disk space"), Status::Crit);
        assert!(c[1].hint.contains("findbig"));
        f.disks[0].iuse_pct = 91.0;
        assert_eq!(status_of(&evaluate(&f), "inodes"), Status::Crit);
        f.disks.clear();
        assert_eq!(status_of(&evaluate(&f), "disk space"), Status::Unknown);
    }

    #[test]
    fn the_worst_disk_is_reported() {
        let mut f = healthy();
        f.disks.push(DiskFact {
            mount: "/var".to_string(),
            use_pct: 96.0,
            iuse_pct: 5.0,
        });
        let c = evaluate(&f);
        let d = c.iter().find(|x| x.name == "disk space").unwrap();
        assert!(d.value.starts_with("/var"));
    }

    #[test]
    fn memory_and_swap_pressure() {
        let mut f = healthy();
        f.mem_avail = f.mem_total / 12; // 8%
        assert_eq!(status_of(&evaluate(&f), "memory"), Status::Warn);
        f.mem_avail = f.mem_total / 50; // 2%
        assert_eq!(status_of(&evaluate(&f), "memory"), Status::Crit);
        f.swap_used = f.swap_total * 6 / 10;
        assert_eq!(status_of(&evaluate(&f), "swap"), Status::Warn);
        f.swap_used = f.swap_total * 95 / 100;
        assert_eq!(status_of(&evaluate(&f), "swap"), Status::Crit);
        f.mem_total = 0;
        assert_eq!(status_of(&evaluate(&f), "memory"), Status::Unknown);
    }

    #[test]
    fn load_is_relative_to_cpu_count() {
        let mut f = healthy();
        f.load1 = 5.0; // 1.25 per cpu
        assert_eq!(status_of(&evaluate(&f), "load"), Status::Warn);
        f.load1 = 9.0; // 2.25 per cpu
        assert_eq!(status_of(&evaluate(&f), "load"), Status::Crit);
        f.cpus = 0; // treated as 1
        f.load1 = 0.2;
        assert_eq!(status_of(&evaluate(&f), "load"), Status::Ok);
    }

    #[test]
    fn zombies_time_reboot_updates_logins() {
        let mut f = healthy();
        f.zombies = 3;
        assert_eq!(status_of(&evaluate(&f), "zombies"), Status::Warn);
        f.zombies = 25;
        assert_eq!(status_of(&evaluate(&f), "zombies"), Status::Crit);
        f.time_synced = Some(false);
        assert_eq!(status_of(&evaluate(&f), "time sync"), Status::Warn);
        f.time_synced = None;
        assert_eq!(status_of(&evaluate(&f), "time sync"), Status::Unknown);
        f.reboot_required = Some(true);
        assert_eq!(status_of(&evaluate(&f), "reboot"), Status::Warn);
        f.reboot_required = None;
        assert!(evaluate(&f).iter().all(|c| c.name != "reboot"));
        f.updates = Some(12);
        assert_eq!(status_of(&evaluate(&f), "updates"), Status::Warn);
        f.updates = Some(0);
        assert_eq!(status_of(&evaluate(&f), "updates"), Status::Ok);
        f.failed_logins = Some(50);
        assert_eq!(status_of(&evaluate(&f), "failed logins"), Status::Warn);
        f.failed_logins = Some(500);
        assert_eq!(status_of(&evaluate(&f), "failed logins"), Status::Crit);
    }

    #[test]
    fn exit_status_follows_the_worst_check() {
        let mut f = healthy();
        f.zombies = 2;
        assert_eq!(checks_table(&evaluate(&f)).1, 1);
        f.mem_avail = 1;
        assert_eq!(checks_table(&evaluate(&f)).1, 2);
    }

    #[test]
    fn parsers() {
        assert_eq!(
            parse_failed_units("foo.service loaded failed failed Foo\n● bar.service loaded failed failed Bar\n"),
            vec!["foo.service".to_string(), "bar.service".to_string()]
        );
        assert!(parse_failed_units("").is_empty());
        assert_eq!(parse_ntp("yes\n"), Some(true));
        assert_eq!(parse_ntp("no"), Some(false));
        assert_eq!(parse_ntp("weird"), None);
        assert_eq!(parse_updates(Family::Debian, "Inst a [1] (2 x)\nInst b [1] (2 x)\nConf a\n"), 2);
        assert_eq!(
            parse_updates(Family::RedHat, "Last metadata expiration check: 0:01:00 ago.\nkernel.x86_64 5.14 baseos\nbash.x86_64 5.1 baseos\n\nObsoleting Packages\nold.x86_64 1 x\n"),
            2
        );
        assert_eq!(parse_updates(Family::Arch, "linux 6.1 -> 6.2\n\nbash 5.1 -> 5.2\n"), 2);
        assert_eq!(parse_updates(Family::Suse, "S | Repo | Name\nv | main | vim | 1 | 2 | x86_64\n"), 1);
        assert_eq!(parse_updates(Family::Alpine, "Installed: Available:\nbusybox-1.0 < 1.1\n"), 1);
        assert_eq!(parse_failed_logins("Failed password for root\nAccepted password for bob\nInvalid user x\n"), 2);
    }
}
