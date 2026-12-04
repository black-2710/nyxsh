//! Rich command history and `runbook export`.
//!
//! Every command typed at the interactive prompt is appended to
//! ~/.nyx/history.jsonl (NYX_HISTORY_FILE overrides) with: time, host, user,
//! working directory, command, exit status, duration in milliseconds, the
//! environment tag and a session id. `history` returns it as a table, so
//! `history | where status ne 0` and `history | where env eq prod` work.
//!
//! Not recorded: lines that start with a space (the usual "keep this out of
//! my history" convention) and lines that look like they contain a
//! credential (`password=...`, `--token`, ...).
//!
//! `runbook export` turns recorded commands into a script you can review and
//! replay.

use std::fs::{self, OpenOptions};
use std::io::Write;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::PathBuf;

use crate::shell::Shell;
use crate::sysutil::{self, shell_quote};
use crate::value::{from_json, to_json, Column, Table, Value};

#[derive(Clone, Debug, PartialEq)]
pub struct Rec {
    pub time: String,
    pub host: String,
    pub user: String,
    pub cwd: String,
    pub cmd: String,
    pub status: i64,
    pub ms: i64,
    pub env: String,
    pub sid: String,
}

pub fn path() -> PathBuf {
    if let Ok(p) = std::env::var("NYX_HISTORY_FILE") {
        if !p.is_empty() {
            return PathBuf::from(p);
        }
    }
    PathBuf::from(sysutil::home_dir().unwrap_or_else(|| "/tmp".to_string()))
        .join(".nyx")
        .join("history.jsonl")
}

pub fn rec_to_value(r: &Rec) -> Value {
    Value::Record(vec![
        ("time".to_string(), Value::Str(r.time.clone())),
        ("host".to_string(), Value::Str(r.host.clone())),
        ("user".to_string(), Value::Str(r.user.clone())),
        ("cwd".to_string(), Value::Str(r.cwd.clone())),
        ("cmd".to_string(), Value::Str(r.cmd.clone())),
        ("status".to_string(), Value::Int(r.status)),
        ("ms".to_string(), Value::Int(r.ms)),
        ("env".to_string(), Value::Str(r.env.clone())),
        ("sid".to_string(), Value::Str(r.sid.clone())),
    ])
}

fn get<'a>(f: &'a [(String, Value)], key: &str) -> Option<&'a Value> {
    for (k, v) in f {
        if k == key {
            return Some(v);
        }
    }
    None
}

fn text(v: Option<&Value>) -> String {
    match v {
        Some(Value::Str(s)) => s.clone(),
        _ => String::new(),
    }
}

fn int(v: Option<&Value>) -> i64 {
    match v {
        Some(Value::Int(i)) => *i,
        _ => 0,
    }
}

pub fn rec_from_value(v: &Value) -> Option<Rec> {
    let f = match v {
        Value::Record(f) => f,
        _ => return None,
    };
    let cmd = text(get(f, "cmd"));
    if cmd.is_empty() {
        return None;
    }
    Some(Rec {
        time: text(get(f, "time")),
        host: text(get(f, "host")),
        user: text(get(f, "user")),
        cwd: text(get(f, "cwd")),
        cmd,
        status: int(get(f, "status")),
        ms: int(get(f, "ms")),
        env: text(get(f, "env")),
        sid: text(get(f, "sid")),
    })
}

/// Lines that look like they carry a credential are never written down.
pub fn looks_secret(cmd: &str) -> bool {
    let l = cmd.to_lowercase();
    [
        "password=", "passwd=", "secret=", "token=", "apikey=", "api_key=", "api-key=",
        "--password", "--token", "--secret",
    ]
    .iter()
    .any(|n| l.contains(n))
}

pub fn should_record(cmd: &str) -> bool {
    !cmd.trim().is_empty() && !cmd.starts_with(char::is_whitespace) && !looks_secret(cmd)
}

/// Appends one command to the history file (best effort).
pub fn record(sh: &Shell, cmd: &str, cwd: &str, status: i32, ms: u128) {
    let pol = crate::policy::get();
    if !pol.history_enabled || !should_record(cmd) {
        return;
    }
    let r = Rec {
        time: sysutil::utc_timestamp(),
        host: sysutil::hostname(),
        user: sysutil::user_name(sysutil::uid()),
        cwd: cwd.to_string(),
        cmd: cmd.to_string(),
        status: status as i64,
        ms: ms.min(i64::MAX as u128) as i64,
        env: pol.environment.clone(),
        sid: sh.sid.clone(),
    };
    let p = path();
    if let Some(parent) = p.parent() {
        if fs::create_dir_all(parent).is_ok()
            && parent.file_name().map(|n| n == ".nyx").unwrap_or(false)
        {
            let _ = fs::set_permissions(parent, fs::Permissions::from_mode(0o700));
        }
    }
    if let Ok(mut f) = OpenOptions::new()
        .append(true)
        .create(true)
        .mode(0o600)
        .open(&p)
    {
        let _ = writeln!(f, "{}", to_json(&rec_to_value(&r), false));
    }
}

pub fn read_all() -> Vec<Rec> {
    let text = fs::read_to_string(path()).unwrap_or_default();
    text.lines()
        .filter(|l| !l.trim().is_empty())
        .filter_map(|l| from_json(l).ok())
        .filter_map(|v| rec_from_value(&v))
        .collect()
}

// ----------------------------------------------------------------- history

const HISTORY_USAGE: &str = "usage: history [-n N | --all] [--failed] [--here] [search TEXT...]\n  history                 the last 20 commands (all of them inside a pipeline)\n  history search nginx    commands containing the text (case-insensitive)\n  history --failed        commands that exited non-zero\n  history --here          commands run in the current directory\nIt is a table: history | where env eq prod | where ms gt 1000";

pub fn history(sh: &mut Shell, args: &[String]) -> Result<Value, i32> {
    let mut limit: Option<usize> = None;
    let mut failed = false;
    let mut here = false;
    let mut search: Vec<String> = Vec::new();
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "-n" => {
                i += 1;
                match args.get(i).and_then(|x| x.parse::<usize>().ok()) {
                    Some(n) => limit = Some(n),
                    None => {
                        eprintln!("history: -n needs a number\n{}", HISTORY_USAGE);
                        return Err(2);
                    }
                }
            }
            "--all" => limit = Some(usize::MAX),
            "--failed" => failed = true,
            "--here" => here = true,
            "search" => {
                search = args[i + 1..].to_vec();
                break;
            }
            "-h" | "--help" => return Ok(Value::Str(HISTORY_USAGE.to_string())),
            other => {
                // a bare number is shorthand for -n N
                match other.parse::<usize>() {
                    Ok(n) => limit = Some(n),
                    Err(_) => {
                        eprintln!("history: unexpected argument '{}'\n{}", other, HISTORY_USAGE);
                        return Err(2);
                    }
                }
            }
        }
        i += 1;
    }

    let cwd = std::env::current_dir()
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_default();
    let needle = search.join(" ").to_lowercase();
    let all = read_all();
    let mut rows: Vec<(usize, &Rec)> = Vec::new();
    for (idx, r) in all.iter().enumerate() {
        if failed && r.status == 0 {
            continue;
        }
        if here && r.cwd != cwd {
            continue;
        }
        if !needle.is_empty() && !r.cmd.to_lowercase().contains(&needle) {
            continue;
        }
        rows.push((idx + 1, r));
    }
    let limit = match limit {
        Some(n) => n,
        None => {
            if sh.stage_last {
                20
            } else {
                usize::MAX
            }
        }
    };
    let start = rows.len().saturating_sub(limit);

    let mut t = Table::new(vec![
        Column::plain("id"),
        Column::plain("time"),
        Column::plain("host"),
        Column::plain("env"),
        Column::plain("cwd"),
        Column::plain("status"),
        Column::plain("ms"),
        Column::plain("command"),
    ]);
    for (id, r) in &rows[start..] {
        t.rows.push(vec![
            Value::Int(*id as i64),
            Value::Str(r.time.clone()),
            Value::Str(r.host.clone()),
            Value::Str(r.env.clone()),
            Value::Str(r.cwd.clone()),
            Value::Int(r.status),
            Value::Int(r.ms),
            Value::Str(r.cmd.clone()),
        ]);
    }
    if start > 0 {
        t.notes
            .push(format!("{} older match(es) not shown (history --all)", start));
    }
    Ok(Value::Table(t))
}

// ---------------------------------------------------------------- runbook

const RUNBOOK_USAGE: &str = "usage: runbook export [--last N | --since DURATION | --all-sessions] [--changes] [--no-stop]\n  by default: the successful commands of this shell session\n  --last 20        the last 20 recorded commands, from any session\n  --since 2h       commands from the last 2 hours (s, m, h, d, w)\n  --all-sessions   everything in the history file\n  --changes        only commands that change the system (svc, pkg, fw, user, edit)\n  --no-stop        do not add '|| exit 1' after every command\nThe script goes to stdout: runbook export > deploy.nyx";

/// Commands that are about looking at the shell itself, not at the system.
fn is_meta(cmd: &str) -> bool {
    matches!(
        cmd.split_whitespace().next().unwrap_or(""),
        "history" | "changes" | "help" | "type" | "policy" | "runbook" | "clear" | "exit"
            | "quit" | "jobs" | "fg" | "bg"
    )
}

pub struct RunbookOpts {
    pub changes_only: bool,
    pub no_stop: bool,
}

pub struct RunbookHeader {
    pub version: String,
    pub host: String,
    pub env: String,
    pub user: String,
    pub time: String,
}

/// Builds the script text. Pure, so it can be tested.
pub fn build_runbook(
    recs: &[Rec],
    source: &str,
    opts: &RunbookOpts,
    head: &RunbookHeader,
) -> String {
    let mut out = String::new();
    out.push_str("#!/usr/bin/env nyxsh\n");
    out.push_str(&format!(
        "# Runbook exported by nyxsh {} on {} ({}) by {} at {}\n",
        head.version,
        head.host,
        if head.env.is_empty() {
            "no environment set"
        } else {
            head.env.as_str()
        },
        head.user,
        head.time
    ));
    out.push_str(&format!("# Source: {}\n", source));
    out.push_str("# Review before running. On a production host, commands that change the\n");
    out.push_str("# system ask for the hostname; scripts must set NYX_CONFIRM_HOST.\n\n");

    let mut prev_cwd: Option<&str> = None;
    let mut emitted = 0;
    for r in recs {
        if is_meta(&r.cmd) {
            continue;
        }
        if r.status != 0 {
            out.push_str(&format!(
                "# SKIPPED (failed, exit {}): {}\n",
                r.status, r.cmd
            ));
            continue;
        }
        let first = r.cmd.split_whitespace().next().unwrap_or("");
        if opts.changes_only && !crate::changes::is_change_command(&r.cmd) {
            continue;
        }
        if first == "edit" || first == "undo" {
            out.push_str(&format!("# (interactive, not replayed) {}\n", r.cmd));
            continue;
        }
        if first != "cd" && !r.cwd.is_empty() && prev_cwd != Some(r.cwd.as_str()) {
            out.push_str(&format!("cd {} || exit 1\n", shell_quote(&r.cwd)));
            prev_cwd = Some(r.cwd.as_str());
        }
        if first == "cd" {
            // the new directory is not recorded; re-establish it for the next line
            prev_cwd = None;
        }
        if opts.no_stop || r.cmd.trim_end().ends_with('&') {
            out.push_str(&r.cmd);
        } else {
            out.push_str(&format!("{} || exit 1", r.cmd));
        }
        out.push('\n');
        emitted += 1;
    }
    if emitted == 0 {
        out.push_str("# (no commands matched)\n");
    }
    out
}

pub fn runbook(sh: &mut Shell, args: &[String]) -> Result<Value, i32> {
    match args.first().map(|s| s.as_str()) {
        Some("export") => {}
        Some("-h") | Some("--help") => return Ok(Value::Str(RUNBOOK_USAGE.to_string())),
        _ => {
            eprintln!("{}", RUNBOOK_USAGE);
            return Err(2);
        }
    }
    let mut last: Option<usize> = None;
    let mut since: Option<(String, i64)> = None;
    let mut all_sessions = false;
    let mut opts = RunbookOpts {
        changes_only: false,
        no_stop: false,
    };
    let mut i = 1;
    while i < args.len() {
        match args[i].as_str() {
            "--last" => {
                i += 1;
                match args.get(i).and_then(|x| x.parse::<usize>().ok()) {
                    Some(n) if n > 0 => last = Some(n),
                    _ => {
                        eprintln!("runbook: --last needs a positive number\n{}", RUNBOOK_USAGE);
                        return Err(2);
                    }
                }
            }
            "--since" => {
                i += 1;
                match args.get(i) {
                    Some(d) => match sysutil::parse_duration_secs(d) {
                        Some(secs) => since = Some((d.clone(), secs)),
                        None => {
                            eprintln!("runbook: '{}' is not a duration (try 90s, 30m, 2h, 7d)", d);
                            return Err(2);
                        }
                    },
                    None => {
                        eprintln!("runbook: --since needs a duration\n{}", RUNBOOK_USAGE);
                        return Err(2);
                    }
                }
            }
            "--all-sessions" => all_sessions = true,
            "--changes" => opts.changes_only = true,
            "--no-stop" => opts.no_stop = true,
            other => {
                eprintln!("runbook: unexpected argument '{}'\n{}", other, RUNBOOK_USAGE);
                return Err(2);
            }
        }
        i += 1;
    }

    let all = read_all();
    let (selected, source): (Vec<Rec>, String) = if let Some(n) = last {
        let start = all.len().saturating_sub(n);
        (all[start..].to_vec(), format!("the last {} recorded commands", n))
    } else if let Some((label, secs)) = since {
        let cutoff = sysutil::epoch_now() - secs;
        let v: Vec<Rec> = all
            .into_iter()
            .filter(|r| {
                sysutil::parse_utc_timestamp(&r.time)
                    .map(|t| t >= cutoff)
                    .unwrap_or(false)
            })
            .collect();
        (v, format!("commands from the last {}", label))
    } else if all_sessions {
        (all, "every recorded command".to_string())
    } else {
        let v: Vec<Rec> = all.into_iter().filter(|r| r.sid == sh.sid).collect();
        (v, format!("this shell session ({})", sh.sid))
    };

    let head = RunbookHeader {
        version: env!("CARGO_PKG_VERSION").to_string(),
        host: sysutil::hostname(),
        env: crate::policy::get().environment.clone(),
        user: sysutil::user_name(sysutil::uid()),
        time: sysutil::utc_timestamp(),
    };
    Ok(Value::Str(build_runbook(&selected, &source, &opts, &head)))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rec(cmd: &str, status: i64, cwd: &str) -> Rec {
        Rec {
            time: "2026-11-20T10:00:00Z".to_string(),
            host: "web1".to_string(),
            user: "alice".to_string(),
            cwd: cwd.to_string(),
            cmd: cmd.to_string(),
            status,
            ms: 12,
            env: "prod".to_string(),
            sid: "1-1".to_string(),
        }
    }

    fn head() -> RunbookHeader {
        RunbookHeader {
            version: "0.5.0".to_string(),
            host: "web1".to_string(),
            env: "prod".to_string(),
            user: "alice".to_string(),
            time: "2026-11-21T00:00:00Z".to_string(),
        }
    }

    fn opts(changes_only: bool, no_stop: bool) -> RunbookOpts {
        RunbookOpts { changes_only, no_stop }
    }

    #[test]
    fn records_survive_a_json_round_trip() {
        let r = rec("echo \"quoted\" 'x'", 3, "/srv/my app");
        let text = to_json(&rec_to_value(&r), false);
        assert!(!text.contains('\n'));
        let back = rec_from_value(&from_json(&text).unwrap()).unwrap();
        assert_eq!(back, r);
    }

    #[test]
    fn entries_without_a_command_are_ignored() {
        let v = from_json("{\"time\":\"x\"}").unwrap();
        assert!(rec_from_value(&v).is_none());
        assert!(rec_from_value(&Value::Int(3)).is_none());
    }

    #[test]
    fn secrets_and_private_lines_are_not_recorded() {
        assert!(should_record("ls -l"));
        assert!(!should_record(""));
        assert!(!should_record("   "));
        assert!(!should_record(" ls -l"));
        assert!(!should_record("\tls"));
        assert!(!should_record("export DB_PASSWORD=hunter2"));
        assert!(!should_record("mysql --password hunter2"));
        assert!(!should_record("curl -H token=abc x"));
        assert!(should_record("grep -r 'password' /etc/nginx"));
    }

    #[test]
    fn runbook_header_and_stop_on_error() {
        let recs = vec![rec("svc restart nginx", 0, "/srv/app")];
        let s = build_runbook(&recs, "test", &opts(false, false), &head());
        assert!(s.starts_with("#!/usr/bin/env nyxsh\n"));
        assert!(s.contains("on web1 (prod) by alice"));
        assert!(s.contains("cd /srv/app || exit 1\n"));
        assert!(s.contains("svc restart nginx || exit 1\n"));
        let n = build_runbook(&recs, "test", &opts(false, true), &head());
        assert!(n.contains("svc restart nginx\n"));
        assert!(!n.contains("svc restart nginx || exit 1"));
        // a failed cd must still stop the script, even with --no-stop
        assert!(n.contains("cd /srv/app || exit 1\n"));
    }

    #[test]
    fn failed_and_meta_commands_are_not_replayed() {
        let recs = vec![
            rec("ls /nonexistent", 2, "/"),
            rec("history", 0, "/"),
            rec("runbook export", 0, "/"),
            rec("uptime", 0, "/"),
        ];
        let s = build_runbook(&recs, "test", &opts(false, false), &head());
        assert!(s.contains("# SKIPPED (failed, exit 2): ls /nonexistent"));
        assert!(!s.contains("\nhistory"));
        assert!(!s.contains("runbook export ||"));
        assert!(s.contains("uptime || exit 1"));
    }

    #[test]
    fn changes_only_keeps_system_changes() {
        let recs = vec![
            rec("uptime", 0, "/"),
            rec("pkg install nginx", 0, "/"),
            rec("fw allow 443/tcp", 0, "/"),
            rec("pkg search nginx", 0, "/"),
            rec("pkg --dry install x", 0, "/"),
        ];
        let s = build_runbook(&recs, "test", &opts(true, false), &head());
        assert!(s.contains("pkg install nginx || exit 1"));
        assert!(s.contains("fw allow 443/tcp || exit 1"));
        assert!(!s.contains("uptime"));
        assert!(!s.contains("pkg search"));
        assert!(!s.contains("--dry"));
    }

    #[test]
    fn directory_changes_are_replayed_once_per_directory() {
        let recs = vec![
            rec("ls", 0, "/a"),
            rec("pwd", 0, "/a"),
            rec("ls", 0, "/b"),
        ];
        let s = build_runbook(&recs, "test", &opts(false, false), &head());
        assert_eq!(s.matches("cd /a || exit 1").count(), 1);
        assert_eq!(s.matches("cd /b || exit 1").count(), 1);
    }

    #[test]
    fn interactive_commands_become_comments() {
        let recs = vec![rec("edit /etc/hosts", 0, "/")];
        let s = build_runbook(&recs, "test", &opts(false, false), &head());
        assert!(s.contains("# (interactive, not replayed) edit /etc/hosts"));
        assert!(!s.contains("edit /etc/hosts ||"));
    }

    #[test]
    fn background_lines_do_not_get_exit_appended() {
        let recs = vec![rec("sleep 5 &", 0, "/")];
        let s = build_runbook(&recs, "test", &opts(false, false), &head());
        assert!(s.contains("sleep 5 &\n"));
    }

    #[test]
    fn an_empty_selection_says_so() {
        let s = build_runbook(&[], "test", &opts(false, false), &head());
        assert!(s.contains("# (no commands matched)"));
    }

    #[test]
    fn cd_commands_reset_the_directory_tracking() {
        let recs = vec![rec("cd /srv", 0, "/"), rec("ls", 0, "/srv")];
        let s = build_runbook(&recs, "test", &opts(false, false), &head());
        assert!(s.contains("cd /srv || exit 1\n"));
        assert!(s.matches("cd /srv").count() >= 2);
    }
}
