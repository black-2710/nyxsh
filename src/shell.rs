//! Shell state: variables, aliases, jobs and settings.

use std::collections::{BTreeMap, HashMap};

use crate::audit::AuditMode;

pub struct Proc {
    pub pid: i32,
    pub done: bool,
    pub status: i32,
}

pub struct Job {
    pub id: usize,
    pub pgid: i32,
    pub procs: Vec<Proc>,
    pub cmd: String,
    pub stopped: bool,
}

pub struct Shell {
    /// Shell variables that are not exported to the environment.
    pub vars: HashMap<String, String>,
    pub aliases: BTreeMap<String, String>,
    pub last_status: i32,
    /// Positional parameters ($1, $2, ...) for scripts.
    pub args: Vec<String>,
    pub jobs: Vec<Job>,
    pub interactive: bool,
    pub shell_pgid: i32,
    pub safe_mode: bool,
    pub audit: AuditMode,
    /// Extra information attached to the next audit record (e.g. safety confirmations).
    pub audit_note: Option<String>,
    pub should_exit: Option<i32>,
    pub exit_warned: bool,
    pub history: Vec<String>,
    /// Whether the builtin that is about to run may emit ANSI colours.
    pub color: bool,
    /// True while the running stage is the last in its pipeline and its
    /// output is not redirected (so `procs` may limit itself to the top rows).
    pub stage_last: bool,
    /// A structured command can set this to give its stage a non-zero exit
    /// status while still returning data (`health` uses it).
    pub stage_status: Option<i32>,
    /// True while `undo` runs a command, so the undo is not journaled twice.
    pub journal_off: bool,
    /// Identifies this shell session in the history file.
    pub sid: String,
}

impl Shell {
    pub fn new() -> Shell {
        let audit = std::env::var("NYX_AUDIT")
            .ok()
            .and_then(|v| AuditMode::parse(&v))
            .unwrap_or(AuditMode::Elevated);
        let safe_mode = std::env::var("NYX_SAFE")
            .map(|v| v != "0" && v != "off")
            .unwrap_or(true);
        Shell {
            vars: HashMap::new(),
            aliases: BTreeMap::new(),
            last_status: 0,
            args: Vec::new(),
            jobs: Vec::new(),
            interactive: false,
            shell_pgid: 0,
            safe_mode,
            audit,
            audit_note: None,
            should_exit: None,
            exit_warned: false,
            history: Vec::new(),
            color: false,
            stage_last: false,
            stage_status: None,
            journal_off: false,
            sid: format!("{}-{}", std::process::id(), crate::sysutil::epoch_now()),
        }
    }

    pub fn get_var(&self, name: &str) -> Option<String> {
        self.vars
            .get(name)
            .cloned()
            .or_else(|| std::env::var(name).ok())
    }

    /// Sets a variable; if it is already exported it stays exported.
    pub fn set_var(&mut self, name: &str, val: &str) {
        if std::env::var_os(name).is_some() {
            std::env::set_var(name, val);
        } else {
            self.vars.insert(name.to_string(), val.to_string());
        }
    }
}
