//! Executor: runs parsed command lists.
//!
//! Design notes (these fix the bugs in the original C version):
//!  * one fork per command (std::process::Command), no double fork
//!  * children are reaped only by explicit waitpid calls, never by a
//!    catch-all SIGCHLD handler, so exit statuses are never lost
//!  * interactive shells put every pipeline in its own process group, hand the
//!    terminal to it, and ignore SIGINT/SIGTSTP themselves, so Ctrl-C and
//!    Ctrl-Z affect the job and not the shell
//!  * builtins run in-process; inside a pipeline their output is captured and
//!    fed to the next stage

use std::ffi::CStr;
use std::fs::{File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::unix::process::CommandExt;
use std::process::{ChildStdout, Command, Stdio};
use std::thread;

use crate::lexer::{self, RedirOp};
use crate::parser::{self, AndOr, Connector, Pipeline, SimpleCommand};
use crate::shell::{Job, Proc, Shell};
use crate::value::{self, Value};
use crate::{admin, audit, builtins, changes, expand, safety, sysutil, verbs};

/// A pipeline stage after expansion.
struct Stage {
    argv: Vec<String>,
    assigns: Vec<(String, String)>,
    stdin: Option<String>,
    stdout: Option<(String, bool)>, // (path, append)
    stderr: Option<(String, bool)>,
    err_to_out: bool,
    /// Set for journaled changes (svc/pkg/fw/user); recorded after success.
    journal: Option<changes::Draft>,
}

enum Input {
    Inherit,
    Pipe(ChildStdout),
    Bytes(Vec<u8>),
    /// A structured value handed over from a structured stage.
    Value(Value),
}

struct Spawned {
    pid: i32,
    next: Input,
}

// ------------------------------------------------------------ entry points

/// Runs one line and records it in the audit log if required.
pub fn execute_line(sh: &mut Shell, line: &str) -> i32 {
    sh.audit_note = None;
    crate::signals::clear();
    let st = run_line(sh, line);
    sh.last_status = st;
    if audit::should_log(sh.audit, line) {
        let note = sh.audit_note.take();
        audit::record(line, st, note.as_deref());
    }
    st
}

/// Lexes, parses and runs one line (no audit).
pub fn run_line(sh: &mut Shell, line: &str) -> i32 {
    let tokens = match lexer::lex(line) {
        Ok(t) => t,
        Err(e) => {
            eprintln!("nyxsh: {}", e);
            return 2;
        }
    };
    let tokens = match lexer::expand_aliases(tokens, &sh.aliases) {
        Ok(t) => t,
        Err(e) => {
            eprintln!("nyxsh: {}", e);
            return 2;
        }
    };
    let list = match parser::parse(tokens) {
        Ok(l) => l,
        Err(e) => {
            eprintln!("nyxsh: {}", e);
            return 2;
        }
    };
    let mut st = sh.last_status;
    for ao in &list {
        st = run_andor(sh, ao);
        sh.last_status = st;
        if sh.should_exit.is_some() {
            break;
        }
    }
    st
}

/// Runs every line of a file. `audit_lines` logs each line like typed input.
pub fn source_file(sh: &mut Shell, path: &str, args: Vec<String>, audit_lines: bool) -> i32 {
    let content = match std::fs::read_to_string(path) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("nyxsh: {}: {}", path, e);
            return 1;
        }
    };
    let saved = std::mem::replace(&mut sh.args, args);
    let mut st = 0;
    for line in content.lines() {
        let t = line.trim();
        if t.is_empty() || t.starts_with('#') {
            continue;
        }
        st = if audit_lines {
            execute_line(sh, line)
        } else {
            run_line(sh, line)
        };
        sh.last_status = st;
        if sh.should_exit.is_some() {
            break;
        }
    }
    sh.args = saved;
    st
}

fn run_andor(sh: &mut Shell, ao: &AndOr) -> i32 {
    if ao.background {
        if !ao.rest.is_empty() {
            eprintln!("nyxsh: running '&&' / '||' lists in the background is not supported");
            return 2;
        }
        return run_pipeline(sh, &ao.first, true);
    }
    let mut st = run_pipeline(sh, &ao.first, false);
    sh.last_status = st;
    for (conn, pl) in &ao.rest {
        if sh.should_exit.is_some() {
            break;
        }
        let run = match conn {
            Connector::And => st == 0,
            Connector::Or => st != 0,
        };
        if run {
            st = run_pipeline(sh, pl, false);
            sh.last_status = st;
        }
    }
    st
}

// ------------------------------------------------------------- expansion

fn expand_stage(sh: &Shell, cmd: &SimpleCommand) -> Result<Stage, String> {
    let mut assigns: Vec<(String, String)> = Vec::new();
    let mut idx = 0;
    while idx < cmd.words.len() {
        match lexer::split_assignment(&cmd.words[idx]) {
            Some((name, vw)) => {
                assigns.push((name, expand::expand_to_string(sh, &vw)));
                idx += 1;
            }
            None => break,
        }
    }
    let mut argv: Vec<String> = Vec::new();
    for w in &cmd.words[idx..] {
        argv.extend(expand::expand_word(sh, w));
    }
    let mut st = Stage {
        argv,
        assigns,
        stdin: None,
        stdout: None,
        stderr: None,
        err_to_out: false,
        journal: None,
    };
    for r in &cmd.redirs {
        let target = match &r.target {
            Some(w) => {
                let t = expand::expand_to_string(sh, w);
                if t.is_empty() {
                    return Err("ambiguous redirect".to_string());
                }
                Some(t)
            }
            None => None,
        };
        match (r.op, target) {
            (RedirOp::In, Some(t)) => st.stdin = Some(t),
            (RedirOp::Out, Some(t)) => st.stdout = Some((t, false)),
            (RedirOp::Append, Some(t)) => st.stdout = Some((t, true)),
            (RedirOp::ErrOut, Some(t)) => {
                st.stderr = Some((t, false));
                st.err_to_out = false;
            }
            (RedirOp::ErrAppend, Some(t)) => {
                st.stderr = Some((t, true));
                st.err_to_out = false;
            }
            (RedirOp::ErrToOut, _) => {
                st.err_to_out = true;
                st.stderr = None;
            }
            (RedirOp::BothOut, Some(t)) => {
                st.stdout = Some((t, false));
                st.err_to_out = true;
            }
            _ => return Err("bad redirection".to_string()),
        }
    }
    let orig = st.argv.clone();
    if let Some(res) = admin::rewrite(&st.argv) {
        st.argv = res?;
    }
    if !sh.journal_off
        && matches!(
            orig.first().map(|s| s.as_str()),
            Some("svc") | Some("pkg") | Some("fw") | Some("user")
        )
    {
        st.journal = changes::plan_entry(&orig);
    }
    Ok(st)
}

// --------------------------------------------------------------- safety

fn safety_gate(sh: &mut Shell, stages: &[Stage]) -> Option<i32> {
    let view: Vec<safety::StageView> = stages
        .iter()
        .map(|s| safety::StageView {
            argv: &s.argv,
            stdout: s.stdout.as_ref().map(|(p, _)| p.as_str()),
        })
        .collect();
    let findings = safety::check(&view);
    if findings.is_empty() {
        return None;
    }
    let desc = describe(stages);
    eprintln!("\x1b[1;33m!! nyxsh safety check\x1b[0m");
    for f in &findings {
        eprintln!("   - {}", f);
    }
    eprintln!("   command: {}", desc);
    let reasons = findings.join("; ");
    if !sh.interactive {
        eprintln!("   refused: cannot ask for confirmation in non-interactive mode (use 'safe off' to disable the guard)");
        sh.audit_note = Some(format!("BLOCKED: {}", reasons));
        return Some(1);
    }
    let prod = crate::context::is_prod();
    let host = sysutil::hostname();
    if prod {
        eprintln!("   !! this is a PRODUCTION host ({})", host);
        eprint!("   Type the hostname ({}) to run it anyway: ", host);
    } else {
        eprint!("   Type 'yes' to run it anyway: ");
    }
    let _ = io::stderr().flush();
    let mut ans = String::new();
    let confirmed = if io::stdin().read_line(&mut ans).is_err() {
        false
    } else if prod {
        crate::context::names_this_host(&ans, &host)
    } else {
        ans.trim() == "yes"
    };
    if !confirmed {
        eprintln!("   aborted.");
        sh.audit_note = Some(format!("ABORTED: {}", reasons));
        return Some(1);
    }
    sh.audit_note = Some(format!("CONFIRMED: {}", reasons));
    None
}

fn describe(stages: &[Stage]) -> String {
    stages
        .iter()
        .map(|s| s.argv.join(" "))
        .collect::<Vec<_>>()
        .join(" | ")
}

// -------------------------------------------------------------- pipelines

fn run_pipeline(sh: &mut Shell, pl: &Pipeline, background: bool) -> i32 {
    let mut stages: Vec<Stage> = Vec::new();
    for c in &pl.cmds {
        match expand_stage(sh, c) {
            Ok(s) => stages.push(s),
            Err(e) => {
                eprintln!("nyxsh: {}", e);
                return 2;
            }
        }
    }
    // `FOO=bar` on its own sets a shell variable.
    if stages.len() == 1 && stages[0].argv.is_empty() {
        for (k, v) in &stages[0].assigns {
            sh.set_var(k, v);
        }
        return 0;
    }
    if stages.iter().any(|s| s.argv.is_empty()) {
        eprintln!("nyxsh: syntax error: empty command in pipeline");
        return 2;
    }
    if sh.safe_mode {
        if let Some(code) = safety_gate(sh, &stages) {
            return code;
        }
    }
    if stages.iter().any(|s| s.journal.is_some()) {
        if let Err(code) = crate::context::prod_gate(sh, &describe(&stages)) {
            return code;
        }
    }
    let draft = if stages.len() == 1 && !background {
        stages[0].journal.take()
    } else {
        None
    };
    let status = exec_stages(sh, &stages, background);
    if status == 0 {
        if let Some(d) = draft {
            changes::record_draft(d);
        }
    }
    if pl.negate {
        if status == 0 {
            1
        } else {
            0
        }
    } else {
        status
    }
}

fn open_out(path: &str, append: bool) -> io::Result<File> {
    let mut o = OpenOptions::new();
    o.write(true).create(true);
    if append {
        o.append(true);
    } else {
        o.truncate(true);
    }
    o.open(path)
}

fn run_builtin(sh: &mut Shell, f: builtins::BuiltinFn, st: &Stage, last: bool) -> (i32, Vec<u8>) {
    let args = &st.argv[1..];
    if let Some((path, append)) = &st.stdout {
        return match open_out(path, *append) {
            Ok(mut file) => {
                let s = f(sh, args, &mut file);
                (s, Vec::new())
            }
            Err(e) => {
                eprintln!("nyxsh: {}: {}", path, e);
                (1, Vec::new())
            }
        };
    }
    if last {
        let stdout = io::stdout();
        let mut lock = stdout.lock();
        let s = f(sh, args, &mut lock);
        let _ = lock.flush();
        (s, Vec::new())
    } else {
        let mut buf: Vec<u8> = Vec::new();
        let s = f(sh, args, &mut buf);
        (s, buf)
    }
}

fn spawn_stage(
    st: &Stage,
    input: Input,
    last: bool,
    pgid: i32,
    interactive: bool,
    fg: bool,
) -> Result<Spawned, i32> {
    let mut cmd = Command::new(&st.argv[0]);
    cmd.args(&st.argv[1..]);
    for (k, v) in &st.assigns {
        cmd.env(k, v);
    }

    let mut pending: Option<Vec<u8>> = None;
    match input {
        Input::Inherit => {}
        Input::Pipe(cs) => {
            cmd.stdin(Stdio::from(cs));
        }
        Input::Bytes(b) => {
            if b.is_empty() {
                cmd.stdin(Stdio::null());
            } else {
                cmd.stdin(Stdio::piped());
                pending = Some(b);
            }
        }
        Input::Value(v) => {
            // External programs get the plain-text form of a structured value.
            let b = value::render(&v, false).into_bytes();
            if b.is_empty() {
                cmd.stdin(Stdio::null());
            } else {
                cmd.stdin(Stdio::piped());
                pending = Some(b);
            }
        }
    }
    if let Some(path) = &st.stdin {
        match File::open(path) {
            Ok(f) => {
                cmd.stdin(Stdio::from(f));
                pending = None;
            }
            Err(e) => {
                eprintln!("nyxsh: {}: {}", path, e);
                return Err(1);
            }
        }
    }
    if let Some((path, append)) = &st.stdout {
        match open_out(path, *append) {
            Ok(f) => {
                cmd.stdout(Stdio::from(f));
            }
            Err(e) => {
                eprintln!("nyxsh: {}: {}", path, e);
                return Err(1);
            }
        }
    } else if !last {
        cmd.stdout(Stdio::piped());
    }
    if let Some((path, append)) = &st.stderr {
        match open_out(path, *append) {
            Ok(f) => {
                cmd.stderr(Stdio::from(f));
            }
            Err(e) => {
                eprintln!("nyxsh: {}: {}", path, e);
                return Err(1);
            }
        }
    }

    let err_to_out = st.err_to_out;
    let first_in_group = pgid == 0;
    // SAFETY: the closure only calls async-signal-safe libc functions.
    unsafe {
        cmd.pre_exec(move || {
            if interactive {
                let pid = libc::getpid();
                let pg = if pgid == 0 { pid } else { pgid };
                libc::setpgid(0, pg);
                if fg && first_in_group {
                    // Take the terminal before exec so the program never races
                    // the shell for it (SIGTTIN/SIGTTOU).
                    let fd = libc::open(b"/dev/tty\0".as_ptr() as *const libc::c_char, libc::O_RDWR);
                    if fd >= 0 {
                        libc::tcsetpgrp(fd, pg);
                        libc::close(fd);
                    }
                }
            }
            for sig in [
                libc::SIGINT,
                libc::SIGQUIT,
                libc::SIGTSTP,
                libc::SIGTTIN,
                libc::SIGTTOU,
            ] {
                libc::signal(sig, libc::SIG_DFL);
            }
            if err_to_out {
                libc::dup2(1, 2);
            }
            Ok(())
        });
    }

    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => {
            return match e.kind() {
                io::ErrorKind::NotFound => {
                    eprintln!("nyxsh: {}: command not found", st.argv[0]);
                    Err(127)
                }
                io::ErrorKind::PermissionDenied => {
                    eprintln!("nyxsh: {}: permission denied", st.argv[0]);
                    Err(126)
                }
                _ => {
                    eprintln!("nyxsh: {}: {}", st.argv[0], e);
                    Err(126)
                }
            };
        }
    };
    let pid = child.id() as i32;

    if let Some(bytes) = pending {
        if let Some(mut si) = child.stdin.take() {
            thread::spawn(move || {
                let _ = si.write_all(&bytes);
            });
        }
    }

    let next = if last {
        Input::Inherit
    } else if st.stdout.is_some() {
        Input::Bytes(Vec::new())
    } else {
        match child.stdout.take() {
            Some(o) => Input::Pipe(o),
            None => Input::Bytes(Vec::new()),
        }
    };
    Ok(Spawned { pid, next })
}

/// How a pipeline stage is executed.
enum Kind {
    /// Shell builtin that writes text.
    Text(builtins::BuiltinFn),
    /// Structured command that produces a value (sysinfo, disk, procs, ...).
    Source(admin::SourceFn),
    /// Structured verb that consumes and produces a value (where, count, ...).
    Filter(verbs::FilterFn),
    External,
}

fn classify(name: &str, input_is_value: bool) -> Kind {
    // `sort` is structured only when fed a value; otherwise it is the
    // ordinary external sort, so `printf ... | sort` keeps working.
    if name == "sort" {
        return if input_is_value {
            Kind::Filter(verbs::v_sort)
        } else {
            Kind::External
        };
    }
    if let Some(f) = builtins::lookup(name) {
        return Kind::Text(f);
    }
    if let Some(f) = admin::lookup_source(name) {
        return Kind::Source(f);
    }
    if let Some(f) = verbs::lookup_filter(name) {
        return Kind::Filter(f);
    }
    Kind::External
}

/// Turns whatever arrives at a structured verb into a value. External text
/// becomes a one-column table named `line`. `None` means there is no input.
fn into_value(input: Input) -> Option<Value> {
    match input {
        Input::Value(v) => Some(v),
        Input::Bytes(b) => Some(value::text_table(&String::from_utf8_lossy(&b))),
        Input::Pipe(mut cs) => {
            let mut buf: Vec<u8> = Vec::new();
            let _ = cs.read_to_end(&mut buf);
            Some(value::text_table(&String::from_utf8_lossy(&buf)))
        }
        Input::Inherit => None,
    }
}

/// Delivers the result of a structured stage: to a file, to the terminal
/// (last stage), or to the next stage as a value.
fn finish_value(res: Result<Value, i32>, st: &Stage, last: bool) -> (i32, Input) {
    let v = match res {
        Ok(v) => v,
        Err(code) => return (code, Input::Bytes(Vec::new())),
    };
    if let Some((path, append)) = &st.stdout {
        return match open_out(path, *append) {
            Ok(mut f) => {
                let _ = f.write_all(value::render(&v, false).as_bytes());
                (0, Input::Bytes(Vec::new()))
            }
            Err(e) => {
                eprintln!("nyxsh: {}: {}", path, e);
                (1, Input::Bytes(Vec::new()))
            }
        };
    }
    if last {
        let color = sysutil::isatty(1) && std::env::var_os("NO_COLOR").is_none();
        let text = value::render(&v, color);
        let stdout = io::stdout();
        let mut lock = stdout.lock();
        let _ = lock.write_all(text.as_bytes());
        let _ = lock.flush();
        (0, Input::Inherit)
    } else {
        (0, Input::Value(v))
    }
}

fn exec_stages(sh: &mut Shell, stages: &[Stage], background: bool) -> i32 {
    let n = stages.len();
    let desc = describe(stages);
    let fg = !background && sh.interactive;
    let mut input = Input::Inherit;
    let mut procs: Vec<Proc> = Vec::new();
    let mut pgid: i32 = 0;
    let mut last_status = 0;
    let mut last_is_external = false;

    for (i, st) in stages.iter().enumerate() {
        let last = i == n - 1;
        last_is_external = false;
        let input_is_value = matches!(input, Input::Value(_));
        match classify(&st.argv[0], input_is_value) {
            Kind::Text(f) => {
                drop(std::mem::replace(&mut input, Input::Inherit));
                sh.color = last
                    && st.stdout.is_none()
                    && sysutil::isatty(1)
                    && std::env::var_os("NO_COLOR").is_none();
                let (status, produced) = run_builtin(sh, f, st, last);
                last_status = status;
                input = Input::Bytes(produced);
            }
            Kind::Source(f) => {
                drop(std::mem::replace(&mut input, Input::Inherit));
                sh.stage_last = last && st.stdout.is_none();
                sh.stage_status = None;
                let res = f(sh, &st.argv[1..]);
                let forced = sh.stage_status.take();
                let (mut status, next) = finish_value(res, st, last);
                if status == 0 {
                    if let Some(c) = forced {
                        status = c;
                    }
                }
                last_status = status;
                input = next;
            }
            Kind::Filter(f) => {
                let taken = std::mem::replace(&mut input, Input::Inherit);
                let res = match into_value(taken) {
                    Some(v) => {
                        sh.stage_last = last && st.stdout.is_none();
                        f(sh, &st.argv[1..], v)
                    }
                    None => {
                        eprintln!("nyxsh: {}: needs piped input", st.argv[0]);
                        Err(2)
                    }
                };
                let (status, next) = finish_value(res, st, last);
                last_status = status;
                input = next;
            }
            Kind::External => {
                let taken = std::mem::replace(&mut input, Input::Inherit);
                match spawn_stage(st, taken, last, pgid, sh.interactive, fg) {
                    Ok(sp) => {
                        if pgid == 0 {
                            pgid = sp.pid;
                        }
                        procs.push(Proc {
                            pid: sp.pid,
                            done: false,
                            status: 0,
                        });
                        input = sp.next;
                        last_is_external = last;
                    }
                    Err(code) => {
                        last_status = code;
                        input = Input::Bytes(Vec::new());
                    }
                }
            }
        }
    }
    drop(input);

    if procs.is_empty() {
        return last_status;
    }

    let mut job = Job {
        id: 0,
        pgid,
        procs,
        cmd: desc,
        stopped: false,
    };

    if background {
        job.id = alloc_job_id(sh);
        if sh.interactive {
            println!("[{}] {}", job.id, job.pgid);
        }
        sh.jobs.push(job);
        return 0;
    }

    if sh.interactive {
        unsafe {
            libc::tcsetpgrp(0, pgid);
        }
    }
    let res = wait_fg(&mut job, sh.interactive);
    if sh.interactive {
        unsafe {
            libc::tcsetpgrp(0, sh.shell_pgid);
        }
    }
    match res {
        Some(code) => {
            if last_is_external {
                code
            } else {
                last_status
            }
        }
        None => {
            job.id = alloc_job_id(sh);
            println!("\n[{}]+  Stopped                 {}", job.id, job.cmd);
            sh.jobs.push(job);
            sh.jobs.sort_by_key(|j| j.id);
            148
        }
    }
}

// ------------------------------------------------------------ job control

fn alloc_job_id(sh: &Shell) -> usize {
    let mut i = 1;
    while sh.jobs.iter().any(|j| j.id == i) {
        i += 1;
    }
    i
}

fn decode_status(st: libc::c_int) -> i32 {
    if libc::WIFEXITED(st) {
        libc::WEXITSTATUS(st)
    } else if libc::WIFSIGNALED(st) {
        128 + libc::WTERMSIG(st)
    } else {
        1
    }
}

fn report_signal(sig: i32) {
    if sig == libc::SIGINT {
        println!();
    } else if sig != libc::SIGPIPE {
        let msg = unsafe {
            let p = libc::strsignal(sig);
            if p.is_null() {
                format!("Killed by signal {}", sig)
            } else {
                CStr::from_ptr(p).to_string_lossy().into_owned()
            }
        };
        eprintln!("{}", msg);
    }
}

/// Waits for a foreground job. `Some(status)` when finished, `None` if stopped.
fn wait_fg(job: &mut Job, interactive: bool) -> Option<i32> {
    let flags = if interactive { libc::WUNTRACED } else { 0 };
    let last_pid = job.procs.last().map(|p| p.pid).unwrap_or(0);
    for p in job.procs.iter_mut() {
        if p.done {
            continue;
        }
        loop {
            let mut st: libc::c_int = 0;
            let r = unsafe { libc::waitpid(p.pid, &mut st, flags) };
            if r < 0 {
                if io::Error::last_os_error().raw_os_error() == Some(libc::EINTR) {
                    continue;
                }
                p.done = true;
                break;
            }
            if libc::WIFSTOPPED(st) {
                job.stopped = true;
                return None;
            }
            p.done = true;
            p.status = decode_status(st);
            if p.pid == last_pid && libc::WIFSIGNALED(st) {
                report_signal(libc::WTERMSIG(st));
            }
            break;
        }
    }
    job.stopped = false;
    Some(job.procs.last().map(|p| p.status).unwrap_or(0))
}

/// Called before each prompt: collects finished/stopped background jobs.
pub fn reap_jobs(sh: &mut Shell) {
    let mut finished: Vec<usize> = Vec::new();
    for job in sh.jobs.iter_mut() {
        for p in job.procs.iter_mut() {
            if p.done {
                continue;
            }
            let mut st: libc::c_int = 0;
            let r = unsafe { libc::waitpid(p.pid, &mut st, libc::WNOHANG | libc::WUNTRACED) };
            if r == p.pid {
                if libc::WIFSTOPPED(st) {
                    if !job.stopped {
                        job.stopped = true;
                        println!("[{}]+  Stopped                 {}", job.id, job.cmd);
                    }
                } else {
                    p.done = true;
                    p.status = decode_status(st);
                }
            } else if r < 0 {
                p.done = true;
            }
        }
        if job.procs.iter().all(|p| p.done) {
            let code = job.procs.last().map(|p| p.status).unwrap_or(0);
            let state = if code == 0 {
                "Done".to_string()
            } else {
                format!("Exit {}", code)
            };
            println!("[{}]+  {:<24} {}", job.id, state, job.cmd);
            finished.push(job.id);
        }
    }
    sh.jobs.retain(|j| !finished.contains(&j.id));
}

fn find_job(sh: &Shell, spec: Option<&str>) -> Option<usize> {
    match spec {
        None => {
            if sh.jobs.is_empty() {
                None
            } else {
                Some(sh.jobs.len() - 1)
            }
        }
        Some(s) => {
            let n: usize = s.trim_start_matches('%').parse().ok()?;
            sh.jobs.iter().position(|j| j.id == n)
        }
    }
}

pub fn fg(sh: &mut Shell, spec: Option<&str>) -> i32 {
    if !sh.interactive {
        eprintln!("nyxsh: fg: no job control in this shell");
        return 1;
    }
    let idx = match find_job(sh, spec) {
        Some(i) => i,
        None => {
            eprintln!("nyxsh: fg: no such job");
            return 1;
        }
    };
    let mut job = sh.jobs.remove(idx);
    println!("{}", job.cmd);
    unsafe {
        libc::tcsetpgrp(0, job.pgid);
        if job.stopped {
            libc::kill(-job.pgid, libc::SIGCONT);
        }
    }
    job.stopped = false;
    let res = wait_fg(&mut job, true);
    unsafe {
        libc::tcsetpgrp(0, sh.shell_pgid);
    }
    match res {
        Some(code) => code,
        None => {
            println!("\n[{}]+  Stopped                 {}", job.id, job.cmd);
            sh.jobs.push(job);
            sh.jobs.sort_by_key(|j| j.id);
            148
        }
    }
}

pub fn bg(sh: &mut Shell, spec: Option<&str>) -> i32 {
    if !sh.interactive {
        eprintln!("nyxsh: bg: no job control in this shell");
        return 1;
    }
    let idx = match spec {
        Some(_) => find_job(sh, spec),
        None => sh.jobs.iter().rposition(|j| j.stopped),
    };
    let idx = match idx {
        Some(i) => i,
        None => {
            eprintln!("nyxsh: bg: no such job");
            return 1;
        }
    };
    let job = &mut sh.jobs[idx];
    unsafe {
        libc::kill(-job.pgid, libc::SIGCONT);
    }
    job.stopped = false;
    println!("[{}]+ {} &", job.id, job.cmd);
    0
}
