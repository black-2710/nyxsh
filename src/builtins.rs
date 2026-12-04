//! Shell builtins. Each takes the shell, its arguments and an output writer
//! (so builtins can be used inside pipelines and with redirections).

use std::io::Write;

use crate::audit::{self, AuditMode};
use crate::lexer::is_valid_name;
use crate::shell::Shell;
use crate::{admin, exec, sysutil, verbs};

pub type BuiltinFn = fn(&mut Shell, &[String], &mut dyn Write) -> i32;

/// Every name the shell treats specially (builtins + admin rewrites), used for
/// tab completion and `type`.
pub const NAMES: &[&str] = &[
    "cd", "pwd", "exit", "quit", "export", "unset", "alias", "unalias", "source", ".", "jobs",
    "fg", "bg", "history", "help", "type", "which", "echo", "safe", "audit", "clear", "sysinfo",
    "disk", "procs", "net", "ports", "users", "svc", "logs", "where", "select", "first", "last",
    "count", "sum", "avg", "min", "max", "get", "to", "from", "health", "why", "findbig", "watch",
    "pkg", "fw", "user", "edit", "changes", "undo", "dry", "policy", "runbook",
];

/// True for any name the shell resolves itself (text builtin, structured
/// source or structured verb). `svc` and `logs` are rewrites, not builtins.
pub fn is_structured(name: &str) -> bool {
    admin::lookup_source(name).is_some() || verbs::lookup_filter(name).is_some()
}

const HELP: &[(&str, &str, &str)] = &[
    ("shell", "cd [DIR|-]", "change directory"),
    ("shell", "pwd", "print working directory"),
    ("shell", "echo [-n] [-e] ARGS", "print arguments"),
    ("shell", "export [K=V|K]", "export variables (no args: list)"),
    ("shell", "unset K...", "remove variables"),
    ("shell", "alias [N=V]", "define or list aliases"),
    ("shell", "unalias N...", "remove aliases"),
    ("shell", "source FILE [ARGS]", "run commands from a file (also: . FILE)"),
    ("shell", "jobs | fg [%N] | bg [%N]", "job control (Ctrl-Z stops a job)"),
    ("shell", "type NAME...", "describe how a name resolves"),
    ("shell", "exit [N]", "leave the shell"),
    ("admin", "sysinfo", "host, OS, uptime, CPU, load, memory, swap"),
    ("admin", "disk [-a]", "filesystem and inode usage"),
    ("admin", "procs [-s KEY] [-n N] [-u USER] [PATTERN]", "process table (top 15 at a terminal)"),
    ("admin", "net [ifaces|listen]", "interfaces/traffic or listening sockets"),
    ("admin", "ports", "shortcut for 'net listen'"),
    ("admin", "users [-a]", "local accounts, admin rights, password state"),
    ("admin", "health [--full] [--json]", "one-table check of failed units, disk, memory, load, ... (exit 0/1/2)"),
    ("admin", "why UNIT", "state, ports, config test, findings and logs of a service"),
    ("admin", "findbig [PATH] [-n N] [--dirs]", "biggest files, or biggest directories with --dirs"),
    ("admin", "watch [-n SEC] 'COMMAND'", "repeat a command until Ctrl-C"),
    ("admin", "pkg ACTION [PKG...]", "install remove update upgrade search info installed outdated (apt/dnf/pacman/zypper/apk)"),
    ("admin", "fw ACTION [PORT|SERVICE]", "status allow deny enable disable reload (ufw/firewalld/nft)"),
    ("admin", "user ACTION NAME", "list show add del lock unlock sudo unsudo"),
    ("admin", "svc ACTION UNIT", "systemctl shorthand (svc list, svc failed ...)"),
    ("admin", "logs [UNIT] [-n N] [-f] [-p LVL]", "journalctl shorthand"),
    ("change", "edit FILE", "snapshot, edit a copy, validate, diff, apply (undoable)"),
    ("change", "changes [-n N | show ID]", "the journal of what was changed"),
    ("change", "undo [ID | --last N]", "reverse a recorded change (asks first; --dry previews)"),
    ("change", "dry CMD ...", "preview pkg/fw/user/svc/logs without running them"),
    ("change", "policy", "the effective policy file settings"),
    ("record", "history [-n N] [--failed] [--here] [search TEXT]", "your command history as a table (host, cwd, status, ms)"),
    ("record", "runbook export [--last N | --since 2h] [--changes]", "turn recorded commands into a replayable script"),
    ("data", "where EXPR", "filter rows: where cpu gt 50 and user eq root"),
    ("data", "select COL...", "keep only these columns"),
    ("data", "sort [-r] [COL]", "sort rows (the normal sort for plain text)"),
    ("data", "first [N] | last [N]", "keep the first / last rows"),
    ("data", "count", "number of rows"),
    ("data", "sum|avg|min|max COL", "aggregate a numeric column"),
    ("data", "get COL[.field]", "extract a column or nested field"),
    ("data", "to json [-c] | to csv", "serialise"),
    ("data", "from json", "parse JSON text into a table/record"),
    ("safety", "safe [on|off|status]", "confirmation guard for destructive commands"),
    ("safety", "audit [status|mode M|show [N]]", "audit trail of elevated commands"),
];

pub fn lookup(name: &str) -> Option<BuiltinFn> {
    let f: BuiltinFn = match name {
        "cd" => bi_cd,
        "pwd" => bi_pwd,
        "exit" | "quit" => bi_exit,
        "export" => bi_export,
        "unset" => bi_unset,
        "alias" => bi_alias,
        "unalias" => bi_unalias,
        "source" | "." => bi_source,
        "jobs" => bi_jobs,
        "fg" => bi_fg,
        "bg" => bi_bg,
        "help" => bi_help,
        "type" | "which" => bi_type,
        "echo" => bi_echo,
        "safe" => bi_safe,
        "audit" => bi_audit,
        "clear" => bi_clear,
        _ => return None,
    };
    Some(f)
}

fn bi_cd(sh: &mut Shell, args: &[String], out: &mut dyn Write) -> i32 {
    let target = match args.first().map(|s| s.as_str()) {
        None => match sysutil::home_dir() {
            Some(h) => h,
            None => {
                eprintln!("nyxsh: cd: HOME not set");
                return 1;
            }
        },
        Some("-") => match sh.get_var("OLDPWD") {
            Some(p) => {
                let _ = writeln!(out, "{}", p);
                p
            }
            None => {
                eprintln!("nyxsh: cd: OLDPWD not set");
                return 1;
            }
        },
        Some(p) => p.to_string(),
    };
    let old = std::env::current_dir()
        .ok()
        .map(|p| p.to_string_lossy().into_owned());
    if let Err(e) = std::env::set_current_dir(&target) {
        eprintln!("nyxsh: cd: {}: {}", target, e);
        return 1;
    }
    if let Some(o) = old {
        std::env::set_var("OLDPWD", o);
    }
    if let Ok(n) = std::env::current_dir() {
        std::env::set_var("PWD", n);
    }
    0
}

fn bi_pwd(_sh: &mut Shell, _args: &[String], out: &mut dyn Write) -> i32 {
    match std::env::current_dir() {
        Ok(p) => {
            let _ = writeln!(out, "{}", p.display());
            0
        }
        Err(e) => {
            eprintln!("nyxsh: pwd: {}", e);
            1
        }
    }
}

fn bi_exit(sh: &mut Shell, args: &[String], _out: &mut dyn Write) -> i32 {
    if sh.interactive && !sh.exit_warned && sh.jobs.iter().any(|j| j.stopped) {
        eprintln!("There are stopped jobs. Type exit again to quit.");
        sh.exit_warned = true;
        return 1;
    }
    let code = args
        .first()
        .and_then(|a| a.parse::<i32>().ok())
        .unwrap_or(sh.last_status);
    sh.should_exit = Some(code);
    code
}

fn bi_export(sh: &mut Shell, args: &[String], out: &mut dyn Write) -> i32 {
    if args.is_empty() {
        let mut v: Vec<(String, String)> = std::env::vars().collect();
        v.sort();
        for (k, val) in v {
            let _ = writeln!(out, "export {}='{}'", k, val.replace('\'', "'\\''"));
        }
        return 0;
    }
    for a in args {
        if let Some(eq) = a.find('=') {
            let (k, v) = (&a[..eq], &a[eq + 1..]);
            if !is_valid_name(k) {
                eprintln!("nyxsh: export: '{}': not a valid identifier", a);
                return 1;
            }
            sh.vars.remove(k);
            std::env::set_var(k, v);
        } else {
            if !is_valid_name(a) {
                eprintln!("nyxsh: export: '{}': not a valid identifier", a);
                return 1;
            }
            if let Some(v) = sh.vars.remove(a.as_str()) {
                std::env::set_var(a, v);
            } else if std::env::var_os(a).is_none() {
                std::env::set_var(a, "");
            }
        }
    }
    0
}

fn bi_unset(sh: &mut Shell, args: &[String], _out: &mut dyn Write) -> i32 {
    for a in args {
        if is_valid_name(a) {
            sh.vars.remove(a.as_str());
            std::env::remove_var(a);
        }
    }
    0
}

fn bi_alias(sh: &mut Shell, args: &[String], out: &mut dyn Write) -> i32 {
    if args.is_empty() {
        for (k, v) in &sh.aliases {
            let _ = writeln!(out, "alias {}='{}'", k, v.replace('\'', "'\\''"));
        }
        return 0;
    }
    let mut status = 0;
    for a in args {
        if let Some(eq) = a.find('=') {
            let (k, v) = (&a[..eq], &a[eq + 1..]);
            if k.is_empty() {
                eprintln!("nyxsh: alias: empty alias name");
                status = 1;
                continue;
            }
            sh.aliases.insert(k.to_string(), v.to_string());
        } else {
            match sh.aliases.get(a.as_str()) {
                Some(v) => {
                    let _ = writeln!(out, "alias {}='{}'", a, v.replace('\'', "'\\''"));
                }
                None => {
                    eprintln!("nyxsh: alias: {}: not found", a);
                    status = 1;
                }
            }
        }
    }
    status
}

fn bi_unalias(sh: &mut Shell, args: &[String], _out: &mut dyn Write) -> i32 {
    let mut status = 0;
    for a in args {
        if sh.aliases.remove(a.as_str()).is_none() {
            eprintln!("nyxsh: unalias: {}: not found", a);
            status = 1;
        }
    }
    status
}

fn bi_source(sh: &mut Shell, args: &[String], _out: &mut dyn Write) -> i32 {
    match args.first() {
        Some(path) => exec::source_file(sh, path, args[1..].to_vec(), false),
        None => {
            eprintln!("nyxsh: source: filename argument required");
            2
        }
    }
}

fn bi_jobs(sh: &mut Shell, _args: &[String], out: &mut dyn Write) -> i32 {
    let n = sh.jobs.len();
    for (i, j) in sh.jobs.iter().enumerate() {
        let mark = if i + 1 == n { '+' } else { '-' };
        let state = if j.stopped { "Stopped" } else { "Running" };
        let _ = writeln!(out, "[{}]{} {:<10} {}", j.id, mark, state, j.cmd);
    }
    0
}

fn bi_fg(sh: &mut Shell, args: &[String], _out: &mut dyn Write) -> i32 {
    exec::fg(sh, args.first().map(|s| s.as_str()))
}

fn bi_bg(sh: &mut Shell, args: &[String], _out: &mut dyn Write) -> i32 {
    exec::bg(sh, args.first().map(|s| s.as_str()))
}

fn bi_help(sh: &mut Shell, _args: &[String], out: &mut dyn Write) -> i32 {
    let c = sysutil::Colors { on: sh.color };
    let mut group = "";
    for (g, usage, desc) in HELP {
        if *g != group {
            group = *g;
            let title = match *g {
                "shell" => "Shell",
                "admin" => "System administration (these return tables)",
                "change" => "Safe change (snapshots, journal, undo)",
                "record" => "History and runbooks",
                "data" => "Working with tables (pipe admin commands into these)",
                _ => "Safety and auditing",
            };
            let _ = writeln!(out, "\n{}", c.paint("1;36", title));
        }
        let _ = writeln!(out, "  {:<44} {}", usage, desc);
    }
    let _ = writeln!(out, "\nSyntax: pipes |, && || ; &, > >> < 2> 2>&1, $VAR $(cmd) ~ globs, quotes.");
    let _ = writeln!(out, "Example: procs | where mem gt 5 | sort mem -r | first 5   (use word operators: > and < are redirections)");
    0
}

fn bi_type(sh: &mut Shell, args: &[String], out: &mut dyn Write) -> i32 {
    let mut status = 0;
    for a in args {
        if let Some(v) = sh.aliases.get(a.as_str()) {
            let _ = writeln!(out, "{} is aliased to '{}'", a, v);
        } else if a == "svc" || a == "logs" {
            let _ = writeln!(out, "{} is a nyxsh admin command (wraps systemctl/journalctl)", a);
        } else if a == "dry" {
            let _ = writeln!(out, "{} is a nyxsh preview command (shows what pkg/fw/user/svc would do)", a);
        } else if a == "pkg" || a == "fw" || a == "user" {
            let _ = writeln!(out, "{} is a nyxsh admin command (distro-neutral wrapper)", a);
        } else if lookup(a).is_some() {
            let _ = writeln!(out, "{} is a shell builtin", a);
        } else if is_structured(a) {
            let _ = writeln!(out, "{} is a nyxsh structured command", a);
        } else if let Some(p) = sysutil::find_in_path(a) {
            let _ = writeln!(out, "{} is {}", a, p.display());
        } else {
            eprintln!("nyxsh: type: {}: not found", a);
            status = 1;
        }
    }
    status
}

fn unescape(s: &str) -> String {
    let cs: Vec<char> = s.chars().collect();
    let mut out = String::new();
    let mut i = 0;
    while i < cs.len() {
        if cs[i] == '\\' && i + 1 < cs.len() {
            i += 1;
            match cs[i] {
                'n' => out.push('\n'),
                't' => out.push('\t'),
                'r' => out.push('\r'),
                'a' => out.push('\x07'),
                'e' => out.push('\x1b'),
                '\\' => out.push('\\'),
                '0' => {
                    let mut v = 0u32;
                    let mut cnt = 0;
                    while cnt < 3 && i + 1 < cs.len() && cs[i + 1].is_digit(8) {
                        v = v * 8 + cs[i + 1].to_digit(8).unwrap_or(0);
                        i += 1;
                        cnt += 1;
                    }
                    out.push(char::from_u32(v).unwrap_or('?'));
                }
                other => {
                    out.push('\\');
                    out.push(other);
                }
            }
            i += 1;
        } else {
            out.push(cs[i]);
            i += 1;
        }
    }
    out
}

fn bi_echo(_sh: &mut Shell, args: &[String], out: &mut dyn Write) -> i32 {
    let mut newline = true;
    let mut interpret = false;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "-n" => newline = false,
            "-e" => interpret = true,
            "-E" => interpret = false,
            "-ne" | "-en" => {
                newline = false;
                interpret = true;
            }
            _ => break,
        }
        i += 1;
    }
    let text = args[i..].join(" ");
    let text = if interpret { unescape(&text) } else { text };
    let _ = write!(out, "{}", text);
    if newline {
        let _ = writeln!(out);
    }
    0
}

fn bi_clear(_sh: &mut Shell, _args: &[String], out: &mut dyn Write) -> i32 {
    let _ = write!(out, "\x1b[H\x1b[2J");
    0
}

fn bi_safe(sh: &mut Shell, args: &[String], out: &mut dyn Write) -> i32 {
    match args.first().map(|s| s.as_str()) {
        Some("on") => {
            sh.safe_mode = true;
            let _ = writeln!(out, "safety guard: on");
            0
        }
        Some("off") => {
            sh.safe_mode = false;
            let _ = writeln!(out, "safety guard: off (destructive commands will not be checked)");
            0
        }
        None | Some("status") => {
            let _ = writeln!(out, "safety guard: {}", if sh.safe_mode { "on" } else { "off" });
            0
        }
        Some(_) => {
            eprintln!("usage: safe [on|off|status]");
            2
        }
    }
}

fn bi_audit(sh: &mut Shell, args: &[String], out: &mut dyn Write) -> i32 {
    match args.first().map(|s| s.as_str()) {
        None | Some("status") => {
            let _ = writeln!(out, "audit mode: {}", sh.audit.as_str());
            let _ = writeln!(out, "audit log:  {}", audit::log_path().display());
            0
        }
        Some("mode") => match args.get(1).and_then(|m| AuditMode::parse(m)) {
            Some(m) => {
                sh.audit = m;
                let _ = writeln!(out, "audit mode: {}", m.as_str());
                0
            }
            None => {
                eprintln!("usage: audit mode <off|elevated|all>");
                2
            }
        },
        Some("show") => {
            let n = args
                .get(1)
                .and_then(|a| a.parse::<usize>().ok())
                .unwrap_or(20);
            for l in audit::tail(n) {
                let _ = writeln!(out, "{}", l);
            }
            0
        }
        Some(_) => {
            eprintln!("usage: audit [status | mode <off|elevated|all> | show [N]]");
            2
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unescape_handles_common_sequences() {
        assert_eq!(unescape("a\\nb"), "a\nb");
        assert_eq!(unescape("\\033[0m"), "\x1b[0m");
        assert_eq!(unescape("\\e[1m"), "\x1b[1m");
        assert_eq!(unescape("a\\qb"), "a\\qb");
    }

    #[test]
    fn every_listed_name_resolves() {
        for n in NAMES {
            if matches!(*n, "svc" | "logs" | "pkg" | "fw" | "user" | "dry") {
                continue;
            }
            assert!(
                lookup(n).is_some() || is_structured(n),
                "missing command {}",
                n
            );
        }
    }

    #[test]
    fn echo_flags() {
        let mut sh = Shell::new();
        let mut buf: Vec<u8> = Vec::new();
        bi_echo(&mut sh, &["-n".to_string(), "hi".to_string()], &mut buf);
        assert_eq!(String::from_utf8(buf).unwrap(), "hi");
    }
}
