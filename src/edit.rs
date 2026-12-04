//! `edit FILE`: change a configuration file without being able to lose it or
//! leave it broken.
//!
//! Flow: snapshot the file -> open $VISUAL/$EDITOR on a *working copy* ->
//! validate it with the right tool for that file type (sshd -t, visudo -c,
//! JSON parser, ...) -> show the diff -> apply (or discard) -> journal it
//! (so `undo` can restore the snapshot) -> offer to reload the service.
//!
//! Because the editor works on a copy, a file that fails validation never
//! touches the live file. Validators that can only test the installed
//! configuration (nginx, apache) run after applying and roll back
//! automatically if they fail.
//!
//! All messages go to stderr; `edit` itself prints nothing on stdout.

use std::fs;
use std::path::{Path, PathBuf};

use crate::health::run_capture_all;
use crate::journal::{self, Undo};
use crate::shell::Shell;
use crate::sysutil::{self, ask, shell_join, write_in_place};
use crate::value::{from_json, Value};

const EDIT_USAGE: &str = "usage: edit [--yes] [--force] [--reload | --no-reload] FILE\n  snapshots FILE, opens $EDITOR on a copy, validates, shows the diff, then applies it\n  --yes     do not ask for confirmation (needed when there is no terminal)\n  --force   skip validation and the protected-path check\n  --reload  reload the service afterwards (otherwise it asks, or prints the command)\nundo with: undo";

#[derive(Debug, Clone, PartialEq)]
pub enum Validator {
    /// Run before applying, on the working copy (its path is in the argv).
    Pre(Vec<String>),
    /// Run after applying, on the installed configuration; roll back on failure.
    Post(Vec<String>),
    /// Parse the file as JSON.
    Json,
    Unknown,
}

fn sv(a: &[&str]) -> Vec<String> {
    a.iter().map(|s| s.to_string()).collect()
}

fn basename(path: &str) -> &str {
    path.rsplit('/').next().unwrap_or(path)
}

/// Picks the validator for `path`; `tmp` is the working copy for Pre validators.
pub fn validator_for(path: &str, tmp: &str) -> Validator {
    let base = basename(path);
    if base == "sshd_config" || path.contains("/sshd_config.d/") {
        return Validator::Pre(sv(&["sshd", "-t", "-f", tmp]));
    }
    if base == "sudoers" || path.contains("/sudoers.d/") {
        return Validator::Pre(sv(&["visudo", "-c", "-f", tmp]));
    }
    if base == "fstab" {
        return Validator::Pre(sv(&["findmnt", "--verify", "--tab-file", tmp]));
    }
    if base.ends_with(".json") {
        return Validator::Json;
    }
    if [".service", ".timer", ".socket", ".mount", ".path"]
        .iter()
        .any(|e| base.ends_with(e))
    {
        return Validator::Pre(sv(&["systemd-analyze", "verify", tmp]));
    }
    if base.starts_with("named.conf") {
        return Validator::Pre(sv(&["named-checkconf", tmp]));
    }
    if base == "haproxy.cfg" {
        return Validator::Pre(sv(&["haproxy", "-c", "-f", tmp]));
    }
    if base == "dnsmasq.conf" {
        return Validator::Pre(sv(&["dnsmasq", "--test", "-C", tmp]));
    }
    if base == "Caddyfile" {
        return Validator::Pre(sv(&["caddy", "validate", "--config", tmp]));
    }
    if path.contains("/nginx/") {
        return Validator::Post(sv(&["nginx", "-t"]));
    }
    if path.contains("/apache2/") {
        return Validator::Post(sv(&["apache2ctl", "configtest"]));
    }
    if path.contains("/httpd/") {
        return Validator::Post(sv(&["apachectl", "configtest"]));
    }
    Validator::Unknown
}

/// The service that has to reload for a change to this file to take effect.
pub fn reload_unit(path: &str) -> Option<&'static str> {
    let base = basename(path);
    if base == "sshd_config" || path.contains("/sshd_config.d/") {
        Some("sshd")
    } else if path.contains("/nginx/") {
        Some("nginx")
    } else if path.contains("/apache2/") {
        Some("apache2")
    } else if path.contains("/httpd/") {
        Some("httpd")
    } else if base == "haproxy.cfg" {
        Some("haproxy")
    } else if base.starts_with("named.conf") {
        Some("named")
    } else if path.contains("/bind/") {
        Some("bind9")
    } else if base == "dnsmasq.conf" {
        Some("dnsmasq")
    } else if base == "Caddyfile" {
        Some("caddy")
    } else {
        None
    }
}

/// (added, removed) line counts of a unified diff.
pub fn count_diff(diff: &str) -> (usize, usize) {
    let mut add = 0;
    let mut del = 0;
    for l in diff.lines() {
        if l.starts_with('+') && !l.starts_with("+++") {
            add += 1;
        } else if l.starts_with('-') && !l.starts_with("---") {
            del += 1;
        }
    }
    (add, del)
}

/// `diff -u a b` with the path as label. `Some("")` when identical, `None`
/// when diff is unavailable.
pub fn diff_unified(label: &str, a: &Path, b: &Path) -> Option<String> {
    let label = label.trim_start_matches('/');
    let argv = vec![
        "diff".to_string(),
        "-u".to_string(),
        "--label".to_string(),
        format!("a/{}", label),
        "--label".to_string(),
        format!("b/{}", label),
        a.to_string_lossy().into_owned(),
        b.to_string_lossy().into_owned(),
    ];
    match run_capture_all(&argv) {
        Some((0, _)) => Some(String::new()),
        Some((1, out)) => Some(out),
        _ => None,
    }
}

fn editor_cmdline(work: &Path) -> String {
    let ed = std::env::var("VISUAL")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .or_else(|| std::env::var("EDITOR").ok().filter(|s| !s.trim().is_empty()))
        .unwrap_or_else(|| {
            if sysutil::find_in_path("nano").is_some() {
                "nano".to_string()
            } else {
                "vi".to_string()
            }
        });
    let mut words: Vec<String> = ed.split_whitespace().map(|s| s.to_string()).collect();
    words.push(work.to_string_lossy().into_owned());
    shell_join(&words)
}

fn absolute(file: &str) -> PathBuf {
    let p = Path::new(file);
    let joined = if p.is_absolute() {
        p.to_path_buf()
    } else {
        std::env::current_dir().unwrap_or_default().join(p)
    };
    fs::canonicalize(&joined).unwrap_or(joined)
}

enum Check {
    Passed(String),
    Later(String),
    Skipped(String),
    Failed(String),
}

fn validate(v: &Validator, edited: &[u8]) -> Check {
    match v {
        Validator::Pre(argv) => match run_capture_all(argv) {
            Some((0, _)) => Check::Passed(argv[0].clone()),
            Some((_, out)) => Check::Failed(out.trim().to_string()),
            None => Check::Skipped(format!("the validator '{}' is not installed", argv[0])),
        },
        Validator::Post(argv) => Check::Later(argv.join(" ")),
        Validator::Json => match from_json(&String::from_utf8_lossy(edited)) {
            Ok(_) => Check::Passed("the JSON parser".to_string()),
            Err(e) => Check::Failed(format!("invalid JSON: {}", e)),
        },
        Validator::Unknown => Check::Skipped("no validator is known for this file type".to_string()),
    }
}

struct Ctx {
    abs: PathBuf,
    path: String,
    work: PathBuf,
    snap: PathBuf,
    original: Vec<u8>,
    existed: bool,
    id: u64,
    yes: bool,
    force: bool,
    reload: bool,
    no_reload: bool,
}

fn rollback(c: &Ctx) {
    if c.existed {
        let _ = write_in_place(&c.abs, &c.original);
    } else {
        let _ = fs::remove_file(&c.abs);
    }
}

/// Reloads a service as part of an edit that was already confirmed, so it is
/// neither journaled separately nor asked about a second time on prod.
fn reload_service(sh: &mut Shell, unit: &str) {
    sh.journal_off = true;
    crate::exec::run_line(sh, &format!("svc reload {}", unit));
    sh.journal_off = false;
}

/// Returns Ok(true) when the change was applied, Ok(false) when nothing changed.
fn edit_loop(sh: &mut Shell, c: &Ctx) -> Result<bool, i32> {
    let validator = validator_for(&c.path, &c.work.to_string_lossy());
    let mut edited: Vec<u8>;
    loop {
        let st = crate::exec::run_line(sh, &editor_cmdline(&c.work));
        if st != 0 {
            eprintln!("edit: the editor exited with status {}; nothing was applied", st);
            return Err(1);
        }
        edited = match fs::read(&c.work) {
            Ok(b) => b,
            Err(e) => {
                eprintln!("edit: cannot read the working copy: {}", e);
                return Err(1);
            }
        };
        if edited == c.original {
            eprintln!("edit: no changes");
            return Ok(false);
        }
        if c.force {
            eprintln!("edit: validation skipped (--force)");
            break;
        }
        match validate(&validator, &edited) {
            Check::Passed(name) => {
                eprintln!("edit: validated with {}", name);
                break;
            }
            Check::Later(name) => {
                eprintln!(
                    "edit: will be checked with '{}' after applying (rolled back automatically if it fails)",
                    name
                );
                break;
            }
            Check::Skipped(why) => {
                if crate::policy::get().edit_require_validator {
                    eprintln!("edit: {}, and the policy requires one (use --force to override)", why);
                    return Err(1);
                }
                eprintln!("edit: not validated: {}", why);
                break;
            }
            Check::Failed(out) => {
                eprintln!("edit: validation FAILED:");
                for l in out.lines() {
                    eprintln!("  {}", l);
                }
                if c.yes {
                    eprintln!("edit: nothing was applied");
                    return Err(1);
                }
                let a = ask("Fix it (e) or discard (d)? [e] ");
                if a == "d" || a == "discard" {
                    eprintln!("edit: discarded");
                    return Ok(false);
                }
            }
        }
    }

    // show what is about to change
    let mut added = 0;
    let mut removed = 0;
    if c.existed {
        match diff_unified(&c.path, &c.snap, &c.work) {
            Some(d) => {
                let (a, r) = count_diff(&d);
                added = a;
                removed = r;
                eprintln!("{}", d.trim_end());
            }
            None => eprintln!("edit: (the diff tool is not available)"),
        }
    } else {
        eprintln!("edit: new file {} ({} bytes)", c.path, edited.len());
    }

    if !c.yes {
        let a = ask(&format!("Apply this change to {}? [y/N] ", c.path));
        if a != "y" && a != "yes" {
            eprintln!("edit: discarded");
            return Ok(false);
        }
    }

    if let Err(e) = write_in_place(&c.abs, &edited) {
        eprintln!("edit: cannot write {}: {}", c.path, e);
        return Err(1);
    }

    if !c.force {
        if let Validator::Post(argv) = &validator {
            match run_capture_all(argv) {
                Some((0, _)) => eprintln!("edit: '{}' passed", argv.join(" ")),
                Some((_, out)) => {
                    eprintln!("edit: '{}' FAILED, rolling back:", argv.join(" "));
                    for l in out.lines() {
                        eprintln!("  {}", l);
                    }
                    rollback(c);
                    return Err(1);
                }
                None => eprintln!(
                    "edit: validator '{}' is not installed; the change was applied unchecked",
                    argv[0]
                ),
            }
        }
    }

    let (summary, undo) = if c.existed {
        (
            format!("edit {} (+{} -{})", c.path, added, removed),
            Undo::Restore {
                file: c.path.clone(),
                snapshot: c.snap.to_string_lossy().into_owned(),
            },
        )
    } else {
        (
            format!("created {}", c.path),
            Undo::Delete {
                file: c.path.clone(),
            },
        )
    };
    let argv = vec!["edit".to_string(), c.path.clone()];
    match journal::record_with_id(c.id, "edit", &summary, &argv, Some(undo), None, "") {
        Some(id) => eprintln!("edit: saved as change #{} (undo with: undo {})", id, id),
        None => eprintln!("edit: saved (not journaled)"),
    }

    if let Some(unit) = reload_unit(&c.path) {
        if c.reload {
            reload_service(sh, unit);
        } else if !c.no_reload && !c.yes && sh.interactive {
            let a = ask(&format!("Reload {} now? [y/N] ", unit));
            if a == "y" || a == "yes" {
                reload_service(sh, unit);
            }
        } else if !c.no_reload {
            eprintln!("edit: to apply it run: svc reload {}", unit);
        }
    }
    Ok(true)
}

pub fn edit(sh: &mut Shell, args: &[String]) -> Result<Value, i32> {
    let mut yes = false;
    let mut force = false;
    let mut reload = false;
    let mut no_reload = false;
    let mut file: Option<String> = None;
    for a in args {
        match a.as_str() {
            "--yes" | "-y" => yes = true,
            "--force" => force = true,
            "--reload" => reload = true,
            "--no-reload" => no_reload = true,
            "-h" | "--help" => return Ok(Value::Str(EDIT_USAGE.to_string())),
            x if x.starts_with('-') => {
                eprintln!("edit: unknown option '{}'\n{}", x, EDIT_USAGE);
                return Err(2);
            }
            _ => {
                if file.is_some() {
                    eprintln!("edit: one file at a time\n{}", EDIT_USAGE);
                    return Err(2);
                }
                file = Some(a.clone());
            }
        }
    }
    let file = match file {
        Some(f) => f,
        None => {
            eprintln!("{}", EDIT_USAGE);
            return Err(2);
        }
    };
    let abs = absolute(&file);
    let path = abs.to_string_lossy().into_owned();

    if crate::policy::get().is_edit_protected(&path) && !force {
        eprintln!("edit: {} is protected by policy (use --force to override)", path);
        return Err(1);
    }
    if !yes && !sh.interactive {
        eprintln!("edit: there is no terminal to ask for confirmation; pass --yes to apply without asking");
        return Err(2);
    }
    if let Err(code) = crate::context::prod_gate(sh, &format!("edit {}", path)) {
        return Err(code);
    }
    let existed = abs.exists();
    if existed && !abs.is_file() {
        eprintln!("edit: {} is not a regular file", path);
        return Err(2);
    }
    let original: Vec<u8> = if existed {
        match fs::read(&abs) {
            Ok(b) => b,
            Err(e) => {
                eprintln!("edit: cannot read {}: {}", path, e);
                return Err(1);
            }
        }
    } else {
        Vec::new()
    };
    if existed {
        if let Err(e) = fs::OpenOptions::new().write(true).open(&abs) {
            eprintln!(
                "edit: {} is not writable ({}); run nyxsh as root for system files",
                path, e
            );
            return Err(1);
        }
    }

    let id = journal::next_id(&journal::read_all());
    for d in [
        journal::state_dir(),
        journal::snapshot_dir(),
        journal::tmp_dir(),
    ] {
        if let Err(e) = journal::ensure_dir(&d) {
            eprintln!("edit: cannot create {}: {}", d.display(), e);
            return Err(1);
        }
    }
    let base = abs
        .file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| "file".to_string());
    let snap = journal::snapshot_dir().join(format!("{}-{}", id, base));
    let work = journal::tmp_dir().join(format!("{}.{}", base, std::process::id()));
    if existed {
        if let Err(e) = journal::write_private(&snap, &original) {
            eprintln!("edit: cannot write the snapshot {}: {}", snap.display(), e);
            return Err(1);
        }
    }
    if let Err(e) = journal::write_private(&work, &original) {
        eprintln!("edit: cannot write the working copy {}: {}", work.display(), e);
        let _ = fs::remove_file(&snap);
        return Err(1);
    }

    let ctx = Ctx {
        abs,
        path,
        work: work.clone(),
        snap: snap.clone(),
        original,
        existed,
        id,
        yes,
        force,
        reload,
        no_reload,
    };
    let res = edit_loop(sh, &ctx);
    let _ = fs::remove_file(&work);
    match res {
        Ok(true) => Ok(Value::Null),
        Ok(false) => {
            let _ = fs::remove_file(&snap);
            Ok(Value::Null)
        }
        Err(code) => {
            let _ = fs::remove_file(&snap);
            Err(code)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validators_by_file_type() {
        assert_eq!(
            validator_for("/etc/ssh/sshd_config", "/t/x"),
            Validator::Pre(sv(&["sshd", "-t", "-f", "/t/x"]))
        );
        assert_eq!(
            validator_for("/etc/ssh/sshd_config.d/10-local.conf", "/t/x"),
            Validator::Pre(sv(&["sshd", "-t", "-f", "/t/x"]))
        );
        assert_eq!(
            validator_for("/etc/sudoers.d/admins", "/t/x"),
            Validator::Pre(sv(&["visudo", "-c", "-f", "/t/x"]))
        );
        assert_eq!(
            validator_for("/etc/fstab", "/t/x"),
            Validator::Pre(sv(&["findmnt", "--verify", "--tab-file", "/t/x"]))
        );
        assert_eq!(validator_for("/srv/app/config.json", "/t/x"), Validator::Json);
        assert_eq!(
            validator_for("/etc/systemd/system/app.service", "/t/x"),
            Validator::Pre(sv(&["systemd-analyze", "verify", "/t/x"]))
        );
        assert_eq!(
            validator_for("/etc/nginx/conf.d/site.conf", "/t/x"),
            Validator::Post(sv(&["nginx", "-t"]))
        );
        assert_eq!(
            validator_for("/etc/haproxy/haproxy.cfg", "/t/x"),
            Validator::Pre(sv(&["haproxy", "-c", "-f", "/t/x"]))
        );
        assert_eq!(validator_for("/etc/hosts", "/t/x"), Validator::Unknown);
    }

    #[test]
    fn reload_units() {
        assert_eq!(reload_unit("/etc/ssh/sshd_config"), Some("sshd"));
        assert_eq!(reload_unit("/etc/nginx/nginx.conf"), Some("nginx"));
        assert_eq!(reload_unit("/etc/apache2/sites-enabled/x.conf"), Some("apache2"));
        assert_eq!(reload_unit("/etc/haproxy/haproxy.cfg"), Some("haproxy"));
        assert_eq!(reload_unit("/etc/hosts"), None);
    }

    #[test]
    fn diff_line_counting() {
        let d = "--- a/x\n+++ b/x\n@@ -1,2 +1,2 @@\n-old\n+new\n same\n+extra\n";
        assert_eq!(count_diff(d), (2, 1));
        assert_eq!(count_diff(""), (0, 0));
    }

    #[test]
    fn editor_command_line_quotes_the_path() {
        let c = editor_cmdline(Path::new("/tmp/with space/file"));
        assert!(c.ends_with("'/tmp/with space/file'"), "{}", c);
    }

    #[test]
    fn relative_paths_become_absolute() {
        let a = absolute("some-file-that-does-not-exist");
        assert!(a.is_absolute());
        assert!(a.ends_with("some-file-that-does-not-exist"));
    }

    #[test]
    fn json_validator_catches_syntax_errors() {
        assert!(matches!(validate(&Validator::Json, b"{\"a\": 1}"), Check::Passed(_)));
        assert!(matches!(validate(&Validator::Json, b"{bad"), Check::Failed(_)));
        assert!(matches!(validate(&Validator::Unknown, b"x"), Check::Skipped(_)));
        assert!(matches!(
            validate(&Validator::Post(sv(&["nginx", "-t"])), b"x"),
            Check::Later(_)
        ));
    }

    #[test]
    fn diff_of_files_when_the_tool_exists() {
        if sysutil::find_in_path("diff").is_none() {
            return;
        }
        let d = std::env::temp_dir().join(format!("nyxsh-edit-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        let a = d.join("a");
        let b = d.join("b");
        fs::write(&a, "one\ntwo\n").unwrap();
        fs::write(&b, "one\nTWO\n").unwrap();
        let out = diff_unified("/etc/x", &a, &b).unwrap();
        assert!(out.contains("--- a/etc/x"));
        assert_eq!(count_diff(&out), (1, 1));
        assert_eq!(diff_unified("/etc/x", &a, &a), Some(String::new()));
        let _ = fs::remove_dir_all(&d);
    }
}
