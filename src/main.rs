//! nyxsh - a Unix shell for Linux system administration.

mod admin;
mod audit;
mod backends;
mod builtins;
mod changes;
mod complete;
mod context;
mod edit;
mod exec;
mod expand;
mod health;
mod history;
mod journal;
mod lexer;
mod parser;
mod policy;
mod safety;
mod shell;
mod signals;
mod sysutil;
mod tools;
mod toml;
mod value;
mod verbs;
mod why;

use std::io::BufRead;
use std::path::Path;

use rustyline::error::ReadlineError;
use rustyline::history::DefaultHistory;
use rustyline::{CompletionType, Config, Editor};

use complete::NyxHelper;
use shell::Shell;

const USAGE: &str = "nyxsh - a shell for Linux system administration

usage:
  nyxsh                 interactive shell
  nyxsh -c 'COMMAND'    run one command line and exit
  nyxsh SCRIPT [ARGS]   run a script
  nyxsh --version

environment:
  NYX_SAFE=0            disable the destructive-command guard
  NYX_AUDIT=off|elevated|all   audit mode (default: elevated)
  NO_COLOR              disable colours in admin commands";

fn init_interactive(sh: &mut Shell) {
    unsafe {
        // The shell itself must not be stopped or killed by terminal signals.
        for sig in [libc::SIGQUIT, libc::SIGTSTP, libc::SIGTTIN, libc::SIGTTOU] {
            libc::signal(sig, libc::SIG_IGN);
        }
        let pid = libc::getpid();
        libc::setpgid(pid, pid); // may fail if we are already a session leader: fine
        sh.shell_pgid = libc::getpgrp();
        libc::tcsetpgrp(0, sh.shell_pgid);
    }
    // Ctrl-C while the shell itself is working (findbig, watch, ...) sets a
    // flag those commands poll; external jobs get Ctrl-C directly.
    signals::install_sigint_flag();
    sh.interactive = true;
}

fn prompt_lines(sh: &Shell) -> (String, String) {
    let euid = sysutil::euid();
    let root = euid == 0;
    let user = sysutil::user_name(euid);
    let host = sysutil::hostname();
    let mut cwd = std::env::current_dir()
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_else(|_| "?".to_string());
    if let Some(h) = sysutil::home_dir() {
        if !h.is_empty() && h != "/" {
            if cwd == h {
                cwd = "~".to_string();
            } else {
                let prefix = format!("{}/", h);
                let rest = cwd.strip_prefix(&prefix).map(|r| format!("~/{}", r));
                if let Some(n) = rest {
                    cwd = n;
                }
            }
        }
    }
    let ucolor = if root || context::is_prod() { "1;31" } else { "1;34" };
    let mut l1 = format!(
        "\x1b[{}m┌──({}@{})\x1b[0m-\x1b[1;32m[{}]\x1b[0m",
        ucolor, user, host, cwd
    );
    l1.push_str(context::prompt_tag());
    if root {
        l1.push_str(" \x1b[1;31m[ROOT]\x1b[0m");
    }
    if sh.last_status != 0 {
        l1.push_str(&format!(" \x1b[1;31m✘ {}\x1b[0m", sh.last_status));
    }
    if !sh.jobs.is_empty() {
        l1.push_str(&format!(" \x1b[1;33m⚙ {}\x1b[0m", sh.jobs.len()));
    }
    let sym = if root { "#" } else { "$" };
    let l2 = format!("\x1b[{}m└─{}\x1b[0m ", ucolor, sym);
    (l1, l2)
}

fn load_history_lines(path: &str) -> Vec<String> {
    std::fs::read_to_string(path)
        .map(|s| {
            s.lines()
                .filter(|l| !l.starts_with("#V") && !l.trim().is_empty())
                .map(|l| l.to_string())
                .collect()
        })
        .unwrap_or_default()
}

fn repl(sh: &mut Shell) -> i32 {
    init_interactive(sh);
    let home = sysutil::home_dir().unwrap_or_else(|| ".".to_string());
    let hist_path = format!("{}/.nyxhistory", home);
    let rc_path = format!("{}/.nyxrc", home);

    let config = Config::builder()
        .completion_type(CompletionType::List)
        .build();
    let mut rl: Editor<NyxHelper, DefaultHistory> = match Editor::with_config(config) {
        Ok(e) => e,
        Err(e) => {
            eprintln!("nyxsh: cannot initialise the line editor: {}", e);
            return 1;
        }
    };
    rl.set_helper(Some(NyxHelper::new()));
    let _ = rl.load_history(&hist_path);
    sh.history = load_history_lines(&hist_path);

    if Path::new(&rc_path).exists() {
        exec::source_file(sh, &rc_path, Vec::new(), false);
    }

    let mut show_line1 = true;
    loop {
        exec::reap_jobs(sh);
        if let Some(h) = rl.helper_mut() {
            h.aliases = sh.aliases.keys().cloned().collect();
        }
        let (l1, l2) = prompt_lines(sh);
        if show_line1 {
            println!("{}", l1);
        }
        show_line1 = true;

        match rl.readline(&l2) {
            Ok(line) => {
                if line.trim().is_empty() {
                    continue;
                }
                let _ = rl.add_history_entry(line.as_str());
                if sh.history.last().map(|l| l != &line).unwrap_or(true) {
                    sh.history.push(line.clone());
                }
                // The "stopped jobs" warning only resets when something other
                // than `exit` is run, so a second `exit` really exits.
                let is_exit = matches!(line.split_whitespace().next(), Some("exit") | Some("quit"));
                if !is_exit {
                    sh.exit_warned = false;
                }
                let cwd_before = std::env::current_dir()
                    .map(|p| p.to_string_lossy().into_owned())
                    .unwrap_or_default();
                let started = std::time::Instant::now();
                let status = exec::execute_line(sh, &line);
                history::record(sh, &line, &cwd_before, status, started.elapsed().as_millis());
                let _ = rl.save_history(&hist_path);
                if sh.should_exit.is_some() {
                    break;
                }
            }
            Err(ReadlineError::Interrupted) => {
                show_line1 = false;
                continue;
            }
            Err(ReadlineError::Eof) => {
                if !sh.exit_warned && sh.jobs.iter().any(|j| j.stopped) {
                    eprintln!("There are stopped jobs. Press Ctrl-D again to quit.");
                    sh.exit_warned = true;
                    show_line1 = false;
                    continue;
                }
                println!("exit");
                break;
            }
            Err(e) => {
                eprintln!("nyxsh: {}", e);
                break;
            }
        }
    }
    let _ = rl.save_history(&hist_path);
    sh.should_exit.unwrap_or(sh.last_status)
}

fn run_stdin(sh: &mut Shell) -> i32 {
    let stdin = std::io::stdin();
    let mut st = 0;
    for line in stdin.lock().lines() {
        let line = match line {
            Ok(l) => l,
            Err(_) => break,
        };
        if line.trim().is_empty() || line.trim_start().starts_with('#') {
            continue;
        }
        st = exec::execute_line(sh, &line);
        if sh.should_exit.is_some() {
            break;
        }
    }
    sh.should_exit.unwrap_or(st)
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let mut sh = Shell::new();

    let code = if args.len() >= 2 {
        match args[1].as_str() {
            "-V" | "--version" => {
                println!("nyxsh {}", env!("CARGO_PKG_VERSION"));
                0
            }
            "-h" | "--help" => {
                println!("{}", USAGE);
                0
            }
            "-c" => match args.get(2) {
                Some(cmd) => {
                    sh.args = args[3..].to_vec();
                    let st = exec::execute_line(&mut sh, cmd);
                    sh.should_exit.unwrap_or(st)
                }
                None => {
                    eprintln!("nyxsh: -c requires an argument");
                    2
                }
            },
            path => {
                let st = exec::source_file(&mut sh, path, args[2..].to_vec(), true);
                sh.should_exit.unwrap_or(st)
            }
        }
    } else if sysutil::isatty(0) {
        repl(&mut sh)
    } else {
        run_stdin(&mut sh)
    };
    std::process::exit(code);
}
