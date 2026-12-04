//! Line-editor helper: context-aware tab completion and history hints.
//!
//! Completes command names (builtins, aliases, $PATH), `svc`/`logs` unit
//! names from the systemd unit directories, subcommands of `safe`, `audit`
//! and `net`, and falls back to filename completion everywhere else.

use std::borrow::Cow;
use std::collections::BTreeSet;
use std::os::unix::fs::PermissionsExt;

use rustyline::completion::{Completer, FilenameCompleter, Pair};
use rustyline::highlight::Highlighter;
use rustyline::hint::{Hinter, HistoryHinter};
use rustyline::validate::Validator;
use rustyline::{Context, Helper};

use crate::builtins;

pub struct NyxHelper {
    files: FilenameCompleter,
    hinter: HistoryHinter,
    pub aliases: Vec<String>,
}

impl NyxHelper {
    pub fn new() -> Self {
        NyxHelper {
            files: FilenameCompleter::new(),
            hinter: HistoryHinter::new(),
            aliases: Vec::new(),
        }
    }
}

const SVC_ACTIONS: &[&str] = &[
    "status", "start", "stop", "restart", "reload", "enable", "disable", "mask", "unmask",
    "is-active", "is-enabled", "cat", "list", "failed",
];

fn pairs(items: &[&str], prefix: &str) -> Vec<Pair> {
    items
        .iter()
        .filter(|i| i.starts_with(prefix))
        .map(|i| Pair {
            display: i.to_string(),
            replacement: i.to_string(),
        })
        .collect()
}

fn pairs_owned(items: BTreeSet<String>, prefix: &str) -> Vec<Pair> {
    items
        .into_iter()
        .filter(|i| i.starts_with(prefix))
        .map(|i| Pair {
            display: i.clone(),
            replacement: i,
        })
        .collect()
}

fn word_start(before: &str) -> usize {
    before
        .char_indices()
        .rev()
        .find(|&(_, c)| c.is_whitespace() || matches!(c, '|' | ';' | '&' | '('))
        .map(|(i, c)| i + c.len_utf8())
        .unwrap_or(0)
}

fn is_exec(p: &std::path::Path) -> bool {
    std::fs::metadata(p)
        .map(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
        .unwrap_or(false)
}

fn command_candidates(prefix: &str, aliases: &[String]) -> Vec<Pair> {
    let mut set: BTreeSet<String> = BTreeSet::new();
    for n in builtins::NAMES {
        if n.starts_with(prefix) {
            set.insert(n.to_string());
        }
    }
    for a in aliases {
        if a.starts_with(prefix) {
            set.insert(a.clone());
        }
    }
    if let Ok(path) = std::env::var("PATH") {
        for dir in path.split(':') {
            if let Ok(rd) = std::fs::read_dir(dir) {
                for e in rd.flatten() {
                    if let Some(name) = e.file_name().to_str() {
                        if name.starts_with(prefix) && is_exec(&e.path()) {
                            set.insert(name.to_string());
                        }
                    }
                }
            }
        }
    }
    set.into_iter()
        .map(|n| Pair {
            display: n.clone(),
            replacement: n,
        })
        .collect()
}

fn unit_names() -> BTreeSet<String> {
    let mut set = BTreeSet::new();
    for dir in [
        "/etc/systemd/system",
        "/run/systemd/system",
        "/usr/lib/systemd/system",
        "/lib/systemd/system",
    ] {
        if let Ok(rd) = std::fs::read_dir(dir) {
            for e in rd.flatten() {
                if let Some(name) = e.file_name().to_str() {
                    if let Some(base) = name.strip_suffix(".service") {
                        // skip template units such as getty@.service
                        if !base.ends_with('@') {
                            set.insert(base.to_string());
                        }
                    }
                }
            }
        }
    }
    set
}

impl Completer for NyxHelper {
    type Candidate = Pair;

    fn complete(
        &self,
        line: &str,
        pos: usize,
        ctx: &Context<'_>,
    ) -> rustyline::Result<(usize, Vec<Pair>)> {
        let before = &line[..pos];
        let start = word_start(before);
        let word = &before[start..];
        let seg_start = before[..start]
            .char_indices()
            .rev()
            .find(|&(_, c)| matches!(c, '|' | ';' | '&'))
            .map(|(i, _)| i + 1)
            .unwrap_or(0);
        let seg_words: Vec<&str> = before[seg_start..start].split_whitespace().collect();

        if seg_words.is_empty()
            && !word.contains('/')
            && !word.starts_with('.')
            && !word.starts_with('~')
        {
            return Ok((start, command_candidates(word, &self.aliases)));
        }

        match seg_words.first().copied() {
            Some("svc") => {
                if seg_words.len() == 1 {
                    return Ok((start, pairs(SVC_ACTIONS, word)));
                }
                if !word.starts_with('-') {
                    return Ok((start, pairs_owned(unit_names(), word)));
                }
            }
            Some("logs") => {
                if seg_words.len() == 1 && !word.starts_with('-') {
                    return Ok((start, pairs_owned(unit_names(), word)));
                }
            }
            Some("safe") => {
                if seg_words.len() == 1 {
                    return Ok((start, pairs(&["on", "off", "status"], word)));
                }
            }
            Some("audit") => {
                if seg_words.len() == 1 {
                    return Ok((start, pairs(&["status", "mode", "show"], word)));
                }
                if seg_words.len() == 2 && seg_words[1] == "mode" {
                    return Ok((start, pairs(&["off", "elevated", "all"], word)));
                }
            }
            Some("net") => {
                if seg_words.len() == 1 {
                    return Ok((start, pairs(&["ifaces", "listen"], word)));
                }
            }
            Some("pkg") => {
                if seg_words.len() == 1 {
                    return Ok((
                        start,
                        pairs(
                            &[
                                "install", "remove", "update", "upgrade", "search", "info",
                                "installed", "outdated",
                            ],
                            word,
                        ),
                    ));
                }
            }
            Some("fw") => {
                if seg_words.len() == 1 {
                    return Ok((
                        start,
                        pairs(
                            &["status", "allow", "deny", "enable", "disable", "reload"],
                            word,
                        ),
                    ));
                }
            }
            Some("user") => {
                if seg_words.len() == 1 {
                    return Ok((
                        start,
                        pairs(
                            &["list", "show", "add", "del", "lock", "unlock", "sudo", "unsudo"],
                            word,
                        ),
                    ));
                }
            }
            Some("why") => {
                if seg_words.len() == 1 && !word.starts_with('-') {
                    return Ok((start, pairs_owned(unit_names(), word)));
                }
            }
            Some("dry") => {
                if seg_words.len() == 1 {
                    return Ok((
                        start,
                        pairs(&["pkg", "fw", "user", "svc", "logs", "undo"], word),
                    ));
                }
            }
            Some("history") => {
                if seg_words.len() == 1 {
                    return Ok((start, pairs(&["search"], word)));
                }
            }
            Some("runbook") => {
                if seg_words.len() == 1 {
                    return Ok((start, pairs(&["export"], word)));
                }
            }
            Some("changes") => {
                if seg_words.len() == 1 {
                    return Ok((start, pairs(&["show"], word)));
                }
            }
            Some("to") => {
                if seg_words.len() == 1 {
                    return Ok((start, pairs(&["json", "csv"], word)));
                }
            }
            Some("from") => {
                if seg_words.len() == 1 {
                    return Ok((start, pairs(&["json"], word)));
                }
            }
            _ => {}
        }
        self.files.complete(line, pos, ctx)
    }
}

impl Hinter for NyxHelper {
    type Hint = String;

    fn hint(&self, line: &str, pos: usize, ctx: &Context<'_>) -> Option<String> {
        self.hinter.hint(line, pos, ctx)
    }
}

impl Highlighter for NyxHelper {
    fn highlight_hint<'h>(&self, hint: &'h str) -> Cow<'h, str> {
        Cow::Owned(format!("\x1b[90m{}\x1b[0m", hint))
    }
}

impl Validator for NyxHelper {}

impl Helper for NyxHelper {}
