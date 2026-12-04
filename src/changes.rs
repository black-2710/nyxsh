//! What gets journaled, how it is undone, and the `changes` / `undo` commands.
//!
//! `plan_entry` looks at the words the user typed (before they were rewritten
//! into apt-get / ufw / ...) and decides whether the command changes the
//! system and what would reverse it. It asks the system about the state
//! *before* the change (was the service running? was the package installed?)
//! so that the undo does not "restore" something that never existed. The
//! state queries go through a `probe` function, which tests replace.
//!
//! Nothing is journaled for `--dry` runs, read-only actions, or commands that
//! fail (the executor only records a draft when the command succeeded).

use std::collections::HashSet;
use std::fs;
use std::path::Path;

use crate::backends::{Env, Family};
use crate::health::run_capture;
use crate::journal::{self, Entry, Undo};
use crate::shell::Shell;
use crate::sysutil::{ask, shell_join, write_in_place};
use crate::value::{Column, Table, Value};

/// A journal entry waiting for its command to finish successfully.
#[derive(Clone, Debug)]
pub struct Draft {
    pub kind: String,
    pub summary: String,
    pub argv: Vec<String>,
    pub undo: Option<Undo>,
    pub note: String,
}

fn sv(a: &[&str]) -> Vec<String> {
    a.iter().map(|s| s.to_string()).collect()
}

fn is_installed(family: Family, pkg: &str, probe: &dyn Fn(&[String]) -> Option<String>) -> bool {
    let argv: Vec<String> = match family {
        Family::Debian => sv(&["dpkg-query", "-W", "-f", "${db:Status-Abbrev}", pkg]),
        Family::RedHat | Family::Suse => sv(&["rpm", "-q", pkg]),
        Family::Arch => sv(&["pacman", "-Qi", pkg]),
        Family::Alpine => sv(&["apk", "info", "-e", pkg]),
        Family::Unknown => return false,
    };
    match probe(&argv) {
        Some(out) => {
            if family == Family::Debian {
                out.trim_start().starts_with("ii")
            } else {
                true
            }
        }
        None => false,
    }
}

/// Decides whether `orig` (the words as typed) is a journaled change.
pub fn plan_entry_with(
    orig: &[String],
    family: Family,
    probe: &dyn Fn(&[String]) -> Option<String>,
) -> Option<Draft> {
    let verb = orig.first()?.as_str();
    if !matches!(verb, "svc" | "pkg" | "fw" | "user") {
        return None;
    }
    if orig.iter().any(|a| a == "--dry" || a == "--dry-run") {
        return None;
    }
    let action = orig.get(1)?.as_str();
    let words: Vec<&str> = orig
        .iter()
        .skip(2)
        .map(|s| s.as_str())
        .filter(|a| !a.starts_with('-'))
        .collect();
    let has_flag = |f: &str| orig.iter().any(|a| a == f);
    let summary = orig.join(" ");
    let mk = |undo: Option<Undo>, note: &str| {
        Some(Draft {
            kind: verb.to_string(),
            summary: summary.clone(),
            argv: orig.to_vec(),
            undo,
            note: note.to_string(),
        })
    };
    let cmd = |a: &[&str]| Some(Undo::Command(sv(a)));

    match verb {
        "svc" => {
            let unit = *words.first()?;
            let active = || probe(&sv(&["systemctl", "is-active", unit])).is_some();
            let enabled = || probe(&sv(&["systemctl", "is-enabled", unit])).is_some();
            match action {
                "start" => {
                    if active() {
                        mk(None, "was already running: nothing changed")
                    } else {
                        mk(cmd(&["svc", "stop", unit]), "")
                    }
                }
                "stop" => {
                    if active() {
                        mk(cmd(&["svc", "start", unit]), "")
                    } else {
                        mk(None, "was not running: nothing changed")
                    }
                }
                "restart" | "reload" => mk(None, "not reversible"),
                "enable" => {
                    if enabled() {
                        mk(None, "was already enabled: nothing changed")
                    } else {
                        mk(cmd(&["svc", "disable", unit]), "")
                    }
                }
                "disable" => {
                    if enabled() {
                        mk(cmd(&["svc", "enable", unit]), "")
                    } else {
                        mk(None, "was not enabled: nothing changed")
                    }
                }
                "mask" => mk(cmd(&["svc", "unmask", unit]), ""),
                "unmask" => mk(cmd(&["svc", "mask", unit]), ""),
                _ => None,
            }
        }
        "pkg" => match action {
            "install" | "remove" => {
                if words.is_empty() {
                    return None;
                }
                let mut changed: Vec<String> = Vec::new();
                for p in &words {
                    let installed = is_installed(family, p, probe);
                    // install changes what was missing; remove changes what was present
                    if (action == "install") != installed {
                        changed.push(p.to_string());
                    }
                }
                if changed.is_empty() {
                    return mk(
                        None,
                        if action == "install" {
                            "already installed: nothing changed"
                        } else {
                            "was not installed: nothing changed"
                        },
                    );
                }
                let mut u = vec![
                    "pkg".to_string(),
                    if action == "install" { "remove" } else { "install" }.to_string(),
                ];
                u.extend(changed);
                u.push("-y".to_string());
                mk(Some(Undo::Command(u)), "")
            }
            "update" | "upgrade" => mk(
                None,
                "not reversible: see your package manager's history",
            ),
            _ => None,
        },
        "fw" => match action {
            "allow" | "deny" | "remove" => {
                let spec = *words.first()?;
                let deny = has_flag("--deny");
                let undo = match action {
                    "allow" => cmd(&["fw", "remove", spec]),
                    "deny" => cmd(&["fw", "remove", spec, "--deny"]),
                    _ => {
                        if deny {
                            cmd(&["fw", "deny", spec])
                        } else {
                            cmd(&["fw", "allow", spec])
                        }
                    }
                };
                mk(undo, "")
            }
            "enable" => mk(cmd(&["fw", "disable"]), ""),
            "disable" => mk(cmd(&["fw", "enable", "--yes"]), ""),
            _ => None,
        },
        "user" => {
            let name = *words.first()?;
            match action {
                "add" => mk(
                    cmd(&["user", "del", name]),
                    "the home directory created by add is kept on undo",
                ),
                "del" => mk(None, "not reversible: a deleted account cannot be restored"),
                "lock" => mk(cmd(&["user", "unlock", name]), ""),
                "unlock" => mk(cmd(&["user", "lock", name]), ""),
                "sudo" => mk(cmd(&["user", "unsudo", name]), ""),
                "unsudo" => mk(cmd(&["user", "sudo", name]), ""),
                _ => None,
            }
        }
        _ => None,
    }
}

/// Does this command line (as typed) change the system? Used by `runbook --changes`.
pub fn is_change_command(cmd: &str) -> bool {
    let all: Vec<&str> = cmd.split_whitespace().collect();
    let words: Vec<&str> = if all.first() == Some(&"sudo") {
        all[1..].to_vec()
    } else {
        all
    };
    if words.iter().any(|w| *w == "--dry" || *w == "--dry-run") {
        return false;
    }
    match (words.first().copied(), words.get(1).copied()) {
        (Some("svc"), Some(a)) => matches!(
            a,
            "start" | "stop" | "restart" | "reload" | "enable" | "disable" | "mask" | "unmask"
        ),
        (Some("pkg"), Some(a)) => matches!(a, "install" | "remove" | "update" | "upgrade"),
        (Some("fw"), Some(a)) => matches!(
            a,
            "allow" | "deny" | "remove" | "enable" | "disable" | "reload"
        ),
        (Some("user"), Some(a)) => matches!(
            a,
            "add" | "del" | "lock" | "unlock" | "sudo" | "unsudo"
        ),
        (Some("edit"), _) | (Some("undo"), _) => true,
        _ => false,
    }
}

fn real_probe(a: &[String]) -> Option<String> {
    match run_capture(a) {
        Some((0, out)) => Some(out),
        _ => None,
    }
}

/// `plan_entry_with` against the real system.
pub fn plan_entry(orig: &[String]) -> Option<Draft> {
    match orig.first().map(|s| s.as_str()) {
        Some("svc") | Some("pkg") | Some("fw") | Some("user") => {}
        _ => return None,
    }
    plan_entry_with(orig, Env::detect().family, &real_probe)
}

pub fn record_draft(d: Draft) -> Option<u64> {
    journal::record(&d.kind, &d.summary, &d.argv, d.undo, &d.note)
}

// --------------------------------------------------------------- changes

const CHANGES_USAGE: &str = "usage: changes [-n N | --all]    list recorded changes\n       changes show ID            everything about one change\nA change is undoable (yes), not undoable (no), or already undone (undone).";

fn undo_state(e: &Entry, undone: &HashSet<u64>) -> &'static str {
    if undone.contains(&e.id) {
        "undone"
    } else if e.undo.is_some() {
        "yes"
    } else {
        "no"
    }
}

pub fn changes(sh: &mut Shell, args: &[String]) -> Result<Value, i32> {
    let mut limit: Option<usize> = None;
    let mut show: Option<u64> = None;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "-n" => {
                i += 1;
                match args.get(i).and_then(|x| x.parse::<usize>().ok()) {
                    Some(n) => limit = Some(n),
                    None => {
                        eprintln!("changes: -n needs a number\n{}", CHANGES_USAGE);
                        return Err(2);
                    }
                }
            }
            "--all" => limit = Some(usize::MAX),
            "show" => {
                i += 1;
                match args.get(i).and_then(|x| x.trim_start_matches('#').parse::<u64>().ok()) {
                    Some(n) => show = Some(n),
                    None => {
                        eprintln!("changes show: which change id?\n{}", CHANGES_USAGE);
                        return Err(2);
                    }
                }
            }
            "-h" | "--help" => return Ok(Value::Str(CHANGES_USAGE.to_string())),
            other => {
                eprintln!("changes: unexpected argument '{}'\n{}", other, CHANGES_USAGE);
                return Err(2);
            }
        }
        i += 1;
    }

    let entries = journal::read_all();
    let undone = journal::undone_ids(&entries);

    if let Some(id) = show {
        let e = match entries.iter().find(|e| e.id == id) {
            Some(e) => e,
            None => {
                eprintln!("changes: no change #{}", id);
                return Err(1);
            }
        };
        return Ok(Value::Record(vec![
            ("id".to_string(), Value::Int(e.id as i64)),
            ("time".to_string(), Value::Str(e.time.clone())),
            ("user".to_string(), Value::Str(e.user.clone())),
            ("kind".to_string(), Value::Str(e.kind.clone())),
            ("summary".to_string(), Value::Str(e.summary.clone())),
            ("command".to_string(), Value::Str(shell_join(&e.argv))),
            (
                "undo".to_string(),
                Value::Str(match &e.undo {
                    Some(u) => u.describe(),
                    None => "none".to_string(),
                }),
            ),
            ("undoable".to_string(), Value::Str(undo_state(e, &undone).to_string())),
            (
                "reverts".to_string(),
                match e.reverts {
                    Some(r) => Value::Int(r as i64),
                    None => Value::Null,
                },
            ),
            ("note".to_string(), Value::Str(e.note.clone())),
        ]));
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
    let start = entries.len().saturating_sub(limit);
    let mut t = Table::new(vec![
        Column::plain("id"),
        Column::plain("time"),
        Column::plain("user"),
        Column::plain("kind"),
        Column::plain("summary"),
        Column::plain("undoable"),
    ]);
    for e in &entries[start..] {
        t.rows.push(vec![
            Value::Int(e.id as i64),
            Value::Str(e.time.clone()),
            Value::Str(e.user.clone()),
            Value::Str(e.kind.clone()),
            Value::Str(e.summary.clone()),
            Value::Str(undo_state(e, &undone).to_string()),
        ]);
    }
    if start > 0 {
        t.notes.push(format!(
            "{} older change(s) not shown (changes --all)",
            start
        ));
    }
    Ok(Value::Table(t))
}

// ------------------------------------------------------------------ undo

const UNDO_USAGE: &str = "usage: undo [ID | --last N] [--yes] [--dry]\n  undo            reverse the most recent undoable change\n  undo 12         reverse change #12\n  undo --last 3   reverse the last three undoable changes, newest first\n  --dry shows the plan, --yes skips the question";

fn apply_undo(sh: &mut Shell, e: &Entry) -> Result<(), String> {
    match &e.undo {
        Some(Undo::Command(a)) => {
            let line = shell_join(a);
            sh.journal_off = true;
            let st = crate::exec::run_line(sh, &line);
            sh.journal_off = false;
            if st == 0 {
                Ok(())
            } else {
                Err(format!("'{}' exited with status {}", line, st))
            }
        }
        Some(Undo::Restore { file, snapshot }) => {
            let data = fs::read(snapshot)
                .map_err(|err| format!("cannot read the snapshot {}: {}", snapshot, err))?;
            write_in_place(Path::new(file), &data)
                .map_err(|err| format!("cannot write {}: {}", file, err))
        }
        Some(Undo::Delete { file }) => {
            fs::remove_file(file).map_err(|err| format!("cannot remove {}: {}", file, err))
        }
        None => Err("this change is not reversible".to_string()),
    }
}

pub fn undo(sh: &mut Shell, args: &[String]) -> Result<Value, i32> {
    let mut id: Option<u64> = None;
    let mut last: Option<usize> = None;
    let mut yes = false;
    let mut dry = false;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--yes" | "-y" => yes = true,
            "--dry" | "--dry-run" => dry = true,
            "--last" => {
                i += 1;
                match args.get(i).and_then(|x| x.parse::<usize>().ok()) {
                    Some(n) if n > 0 => last = Some(n),
                    _ => {
                        eprintln!("undo: --last needs a positive number\n{}", UNDO_USAGE);
                        return Err(2);
                    }
                }
            }
            "-h" | "--help" => return Ok(Value::Str(UNDO_USAGE.to_string())),
            other => match other.trim_start_matches('#').parse::<u64>() {
                Ok(n) if id.is_none() => id = Some(n),
                _ => {
                    eprintln!("undo: unexpected argument '{}'\n{}", other, UNDO_USAGE);
                    return Err(2);
                }
            },
        }
        i += 1;
    }

    let entries = journal::read_all();
    let undone = journal::undone_ids(&entries);
    let candidates: Vec<&Entry> = entries
        .iter()
        .rev()
        .filter(|e| e.undo.is_some() && e.kind != "undo" && !undone.contains(&e.id))
        .collect();

    let targets: Vec<&Entry> = if let Some(want) = id {
        match entries.iter().find(|e| e.id == want) {
            None => {
                eprintln!("undo: no change #{}", want);
                return Err(1);
            }
            Some(e) => {
                if undone.contains(&e.id) {
                    eprintln!("undo: change #{} was already undone", want);
                    return Err(1);
                }
                if e.undo.is_none() {
                    let why = if e.note.is_empty() { "nothing to reverse" } else { e.note.as_str() };
                    eprintln!("undo: change #{} cannot be undone ({})", want, why);
                    return Err(1);
                }
                vec![e]
            }
        }
    } else if let Some(n) = last {
        candidates.into_iter().take(n).collect()
    } else {
        candidates.into_iter().take(1).collect()
    };

    if targets.is_empty() {
        eprintln!("undo: nothing to undo");
        return Err(1);
    }

    for e in &targets {
        eprintln!("undo #{}: {}", e.id, e.summary);
        if let Some(u) = &e.undo {
            eprintln!("   -> {}", u.describe());
            if let Undo::Restore { file, snapshot } = u {
                if let Some(d) = crate::edit::diff_unified(file, Path::new(file), Path::new(snapshot)) {
                    if d.trim().is_empty() {
                        eprintln!("   (the file already matches the snapshot)");
                    } else {
                        for l in d.trim_end().lines() {
                            eprintln!("   {}", l);
                        }
                    }
                }
            }
        }
    }
    if dry {
        return Ok(Value::Null);
    }
    if crate::context::is_prod() {
        let what = format!("undo {} change(s)", targets.len());
        if let Err(code) = crate::context::prod_gate(sh, &what) {
            return Err(code);
        }
    } else if !yes {
        if !sh.interactive {
            eprintln!("undo: needs --yes when there is no terminal to ask on");
            return Err(2);
        }
        let a = ask(&format!("Apply {} undo step(s)? [y/N] ", targets.len()));
        if a != "y" && a != "yes" {
            eprintln!("undo: cancelled");
            return Err(1);
        }
    }

    for e in targets {
        match apply_undo(sh, e) {
            Ok(()) => {
                let id = journal::next_id(&journal::read_all());
                journal::record_with_id(
                    id,
                    "undo",
                    &format!("undid #{}: {}", e.id, e.summary),
                    &[],
                    None,
                    Some(e.id),
                    "",
                );
                eprintln!("undone #{}", e.id);
            }
            Err(msg) => {
                eprintln!("undo #{} failed: {}", e.id, msg);
                return Err(1);
            }
        }
    }
    Ok(Value::Null)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn a(x: &[&str]) -> Vec<String> {
        x.iter().map(|s| s.to_string()).collect()
    }

    /// A probe that says "yes" for commands whose words contain any of `yes_for`.
    fn probe_yes<'a>(yes_for: &'a [&'a str]) -> impl Fn(&[String]) -> Option<String> + 'a {
        move |argv: &[String]| {
            if argv.iter().any(|w| yes_for.contains(&w.as_str())) {
                Some("ii ".to_string())
            } else {
                None
            }
        }
    }

    fn draft(orig: &[&str], family: Family, yes_for: &[&str]) -> Option<Draft> {
        plan_entry_with(&a(orig), family, &probe_yes(yes_for))
    }

    fn undo_words(d: &Option<Draft>) -> Option<Vec<String>> {
        match d.as_ref()?.undo.as_ref()? {
            Undo::Command(c) => Some(c.clone()),
            _ => None,
        }
    }

    #[test]
    fn read_only_and_dry_commands_are_not_journaled() {
        assert!(draft(&["svc", "status", "nginx"], Family::Debian, &[]).is_none());
        assert!(draft(&["svc", "list"], Family::Debian, &[]).is_none());
        assert!(draft(&["pkg", "search", "nginx"], Family::Debian, &[]).is_none());
        assert!(draft(&["fw", "status"], Family::Debian, &[]).is_none());
        assert!(draft(&["user", "list"], Family::Debian, &[]).is_none());
        assert!(draft(&["pkg", "--dry", "install", "nginx"], Family::Debian, &[]).is_none());
        assert!(draft(&["ls", "-l"], Family::Debian, &[]).is_none());
        assert!(draft(&["svc"], Family::Debian, &[]).is_none());
    }

    #[test]
    fn svc_undo_depends_on_the_state_before() {
        // stop: running before -> undo starts it
        let d = draft(&["svc", "stop", "nginx"], Family::Debian, &["is-active"]);
        assert_eq!(undo_words(&d), Some(a(&["svc", "start", "nginx"])));
        // stop: not running before -> nothing changed
        let d = draft(&["svc", "stop", "nginx"], Family::Debian, &[]);
        assert!(d.as_ref().unwrap().undo.is_none());
        assert!(d.unwrap().note.contains("nothing changed"));
        // start: not running before -> undo stops it
        let d = draft(&["svc", "start", "nginx"], Family::Debian, &[]);
        assert_eq!(undo_words(&d), Some(a(&["svc", "stop", "nginx"])));
        // start: already running -> nothing changed
        let d = draft(&["svc", "start", "nginx"], Family::Debian, &["is-active"]);
        assert!(d.unwrap().undo.is_none());
    }

    #[test]
    fn svc_enable_disable_mask_restart() {
        let d = draft(&["svc", "enable", "nginx"], Family::Debian, &[]);
        assert_eq!(undo_words(&d), Some(a(&["svc", "disable", "nginx"])));
        let d = draft(&["svc", "enable", "nginx"], Family::Debian, &["is-enabled"]);
        assert!(d.unwrap().undo.is_none());
        let d = draft(&["svc", "disable", "nginx"], Family::Debian, &["is-enabled"]);
        assert_eq!(undo_words(&d), Some(a(&["svc", "enable", "nginx"])));
        let d = draft(&["svc", "mask", "nginx"], Family::Debian, &[]);
        assert_eq!(undo_words(&d), Some(a(&["svc", "unmask", "nginx"])));
        let d = draft(&["svc", "restart", "nginx"], Family::Debian, &[]);
        assert!(d.as_ref().unwrap().undo.is_none());
        assert_eq!(d.unwrap().note, "not reversible");
    }

    #[test]
    fn pkg_install_only_undoes_what_was_newly_installed() {
        // nothing installed before -> undo removes both
        let d = draft(&["pkg", "install", "nginx", "curl"], Family::Debian, &[]);
        assert_eq!(undo_words(&d), Some(a(&["pkg", "remove", "nginx", "curl", "-y"])));
        // curl was already installed -> undo removes only nginx
        let d = draft(&["pkg", "install", "nginx", "curl"], Family::Arch, &["curl"]);
        assert_eq!(undo_words(&d), Some(a(&["pkg", "remove", "nginx", "-y"])));
        // everything already installed -> nothing changed
        let d = draft(&["pkg", "install", "curl"], Family::Arch, &["curl"]);
        assert!(d.unwrap().undo.is_none());
    }

    #[test]
    fn pkg_remove_only_reinstalls_what_was_present() {
        let d = draft(&["pkg", "remove", "nginx"], Family::Arch, &["nginx"]);
        assert_eq!(undo_words(&d), Some(a(&["pkg", "install", "nginx", "-y"])));
        let d = draft(&["pkg", "remove", "nginx"], Family::Arch, &[]);
        assert!(d.unwrap().undo.is_none());
        let d = draft(&["pkg", "upgrade"], Family::Debian, &[]);
        assert!(d.as_ref().unwrap().undo.is_none());
    }

    #[test]
    fn debian_installed_check_reads_the_status_abbreviation() {
        // dpkg-query succeeds for removed-but-configured packages too; only "ii" counts
        let not_installed = |_: &[String]| Some("rc ".to_string());
        assert!(!is_installed(Family::Debian, "x", &not_installed));
        let installed = |_: &[String]| Some("ii ".to_string());
        assert!(is_installed(Family::Debian, "x", &installed));
        let missing = |_: &[String]| None;
        assert!(!is_installed(Family::Debian, "x", &missing));
    }

    #[test]
    fn fw_changes_have_inverses() {
        let d = draft(&["fw", "allow", "443/tcp"], Family::Debian, &[]);
        assert_eq!(undo_words(&d), Some(a(&["fw", "remove", "443/tcp"])));
        let d = draft(&["fw", "deny", "22/tcp"], Family::Debian, &[]);
        assert_eq!(undo_words(&d), Some(a(&["fw", "remove", "22/tcp", "--deny"])));
        let d = draft(&["fw", "remove", "443/tcp"], Family::Debian, &[]);
        assert_eq!(undo_words(&d), Some(a(&["fw", "allow", "443/tcp"])));
        let d = draft(&["fw", "remove", "22/tcp", "--deny"], Family::Debian, &[]);
        assert_eq!(undo_words(&d), Some(a(&["fw", "deny", "22/tcp"])));
        let d = draft(&["fw", "enable", "--yes"], Family::Debian, &[]);
        assert_eq!(undo_words(&d), Some(a(&["fw", "disable"])));
        let d = draft(&["fw", "disable"], Family::Debian, &[]);
        assert_eq!(undo_words(&d), Some(a(&["fw", "enable", "--yes"])));
    }

    #[test]
    fn user_changes() {
        let d = draft(&["user", "add", "bob"], Family::Debian, &[]);
        assert_eq!(undo_words(&d), Some(a(&["user", "del", "bob"])));
        assert!(d.unwrap().note.contains("home directory"));
        let d = draft(&["user", "del", "bob"], Family::Debian, &[]);
        assert!(d.as_ref().unwrap().undo.is_none());
        assert!(d.unwrap().note.contains("not reversible"));
        let d = draft(&["user", "lock", "bob"], Family::Debian, &[]);
        assert_eq!(undo_words(&d), Some(a(&["user", "unlock", "bob"])));
        let d = draft(&["user", "sudo", "bob"], Family::Debian, &[]);
        assert_eq!(undo_words(&d), Some(a(&["user", "unsudo", "bob"])));
    }

    #[test]
    fn change_commands_are_recognised_from_text() {
        assert!(is_change_command("svc restart nginx"));
        assert!(is_change_command("sudo pkg install nginx"));
        assert!(is_change_command("fw allow 443/tcp"));
        assert!(is_change_command("user add bob"));
        assert!(is_change_command("edit /etc/hosts"));
        assert!(!is_change_command("svc status nginx"));
        assert!(!is_change_command("pkg search nginx"));
        assert!(!is_change_command("pkg --dry install nginx"));
        assert!(!is_change_command("dry svc restart nginx"));
        assert!(!is_change_command("ls -l"));
        assert!(!is_change_command(""));
    }

    #[test]
    fn drafts_keep_what_was_typed() {
        let d = draft(&["svc", "stop", "nginx"], Family::Debian, &[]).unwrap();
        assert_eq!(d.kind, "svc");
        assert_eq!(d.summary, "svc stop nginx");
        assert_eq!(d.argv, a(&["svc", "stop", "nginx"]));
    }

    #[test]
    fn undo_state_labels() {
        let e = Entry {
            id: 1,
            time: String::new(),
            user: String::new(),
            kind: "svc".to_string(),
            summary: String::new(),
            argv: vec![],
            undo: Some(Undo::Delete { file: "/x".to_string() }),
            reverts: None,
            note: String::new(),
        };
        let mut done = HashSet::new();
        assert_eq!(undo_state(&e, &done), "yes");
        done.insert(1u64);
        assert_eq!(undo_state(&e, &done), "undone");
        let mut none = e.clone();
        none.undo = None;
        none.id = 2;
        assert_eq!(undo_state(&none, &done), "no");
    }
}
