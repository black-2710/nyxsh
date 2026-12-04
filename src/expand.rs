//! Word expansion: ~, $VAR, ${VAR}, $?, $$, $1.., $(cmd), field splitting
//! of unquoted expansions, and pathname globbing (*, ?, [...]).
//!
//! Globbing is implemented here in pure Rust. `$(cmd)` is run by re-invoking
//! this same executable with `-c`, so it sees exported variables and the
//! current directory but not unexported shell variables or aliases.

use std::fs;
use std::process::{Command, Stdio};

use crate::lexer::{Part, Word};
use crate::shell::Shell;
use crate::sysutil;

fn is_tilde(s: &str) -> bool {
    s == "~" || s.starts_with("~/")
}

fn home() -> String {
    sysutil::home_dir().unwrap_or_default()
}

fn lookup(sh: &Shell, name: &str) -> String {
    match name {
        "?" => sh.last_status.to_string(),
        "$" => std::process::id().to_string(),
        "0" => "nyxsh".to_string(),
        n if n.chars().all(|c| c.is_ascii_digit()) => {
            let idx: usize = n.parse().unwrap_or(0);
            if idx >= 1 {
                sh.args.get(idx - 1).cloned().unwrap_or_default()
            } else {
                String::new()
            }
        }
        _ => sh.get_var(name).unwrap_or_default(),
    }
}

fn command_sub(cmd: &str) -> String {
    let exe = match std::env::current_exe() {
        Ok(e) => e,
        Err(_) => return String::new(),
    };
    let out = Command::new(exe)
        .arg("-c")
        .arg(cmd)
        .env("NYX_NESTED", "1")
        .stdin(Stdio::null())
        .stderr(Stdio::inherit())
        .output();
    match out {
        Ok(o) => {
            let mut s = String::from_utf8_lossy(&o.stdout).into_owned();
            while s.ends_with('\n') {
                s.pop();
            }
            s
        }
        Err(_) => String::new(),
    }
}

/// Expands a word to a single string (no splitting, no globbing).
/// Used for assignments and redirection targets.
pub fn expand_to_string(sh: &Shell, w: &Word) -> String {
    let mut out = String::new();
    for (idx, part) in w.parts.iter().enumerate() {
        match part {
            Part::Lit { s, quoted } => {
                if idx == 0 && !*quoted && is_tilde(s) {
                    out.push_str(&home());
                    out.push_str(&s[1..]);
                } else {
                    out.push_str(s);
                }
            }
            Part::Var { name, .. } => out.push_str(&lookup(sh, name)),
            Part::Sub { cmd, .. } => out.push_str(&command_sub(cmd)),
        }
    }
    out
}

struct Builder {
    raw: Vec<(String, String, bool)>, // (text, glob pattern, has unquoted glob chars)
    cur: String,
    pat: String,
    glob: bool,
    started: bool,
}

impl Builder {
    fn new() -> Self {
        Builder {
            raw: Vec::new(),
            cur: String::new(),
            pat: String::new(),
            glob: false,
            started: false,
        }
    }

    fn quoted(&mut self, s: &str) {
        self.cur.push_str(s);
        for ch in s.chars() {
            if matches!(ch, '*' | '?' | '[' | ']' | '\\') {
                self.pat.push('\\');
            }
            self.pat.push(ch);
        }
        self.started = true;
    }

    fn unquoted_lit(&mut self, s: &str) {
        self.cur.push_str(s);
        self.pat.push_str(s);
        if s.chars().any(|c| matches!(c, '*' | '?' | '[')) {
            self.glob = true;
        }
        self.started = true;
    }

    /// Unquoted expansion result: split on whitespace into separate fields.
    fn split(&mut self, s: &str) {
        for ch in s.chars() {
            if ch == ' ' || ch == '\t' || ch == '\n' {
                self.end();
            } else {
                self.cur.push(ch);
                self.pat.push(ch);
                if matches!(ch, '*' | '?' | '[') {
                    self.glob = true;
                }
                self.started = true;
            }
        }
    }

    fn end(&mut self) {
        if self.started {
            let cur = std::mem::take(&mut self.cur);
            let pat = std::mem::take(&mut self.pat);
            self.raw.push((cur, pat, self.glob));
        }
        self.glob = false;
        self.started = false;
    }
}

/// Expands a word to zero or more arguments (with splitting and globbing).
pub fn expand_word(sh: &Shell, w: &Word) -> Vec<String> {
    let mut b = Builder::new();
    for (idx, part) in w.parts.iter().enumerate() {
        match part {
            Part::Lit { s, quoted } => {
                if *quoted {
                    b.quoted(s);
                } else if idx == 0 && is_tilde(s) {
                    b.quoted(&home());
                    b.unquoted_lit(&s[1..]);
                } else {
                    b.unquoted_lit(s);
                }
            }
            Part::Var { name, quoted } => {
                let v = lookup(sh, name);
                if *quoted {
                    b.quoted(&v);
                } else {
                    b.split(&v);
                }
            }
            Part::Sub { cmd, quoted } => {
                let v = command_sub(cmd);
                if *quoted {
                    b.quoted(&v);
                } else {
                    b.split(&v);
                }
            }
        }
    }
    b.end();

    let had_fields = !b.raw.is_empty();
    let mut out = Vec::new();
    for (cur, pat, glob_flag) in b.raw {
        if glob_flag {
            let m = glob(&pat);
            if m.is_empty() {
                out.push(cur);
            } else {
                out.extend(m);
            }
        } else {
            out.push(cur);
        }
    }
    if !had_fields && w.has_quotes {
        out.push(String::new());
    }
    out
}

// ---------------------------------------------------------------- globbing

fn match_class(p: &[char], c: char) -> Option<(bool, usize)> {
    // p[0] == '['. Returns (matched, number of pattern chars consumed).
    let mut i = 1;
    let mut negate = false;
    if i < p.len() && (p[i] == '!' || p[i] == '^') {
        negate = true;
        i += 1;
    }
    let mut matched = false;
    let mut first = true;
    loop {
        if i >= p.len() {
            return None; // unterminated class: treat '[' literally
        }
        if p[i] == ']' && !first {
            break;
        }
        first = false;
        let lo = p[i];
        if i + 2 < p.len() && p[i + 1] == '-' && p[i + 2] != ']' {
            let hi = p[i + 2];
            if lo <= c && c <= hi {
                matched = true;
            }
            i += 3;
        } else {
            if lo == c {
                matched = true;
            }
            i += 1;
        }
    }
    Some((matched != negate, i + 1))
}

pub fn wildmatch(p: &[char], s: &[char]) -> bool {
    if p.is_empty() {
        return s.is_empty();
    }
    match p[0] {
        '*' => {
            for k in 0..=s.len() {
                if wildmatch(&p[1..], &s[k..]) {
                    return true;
                }
            }
            false
        }
        '?' => !s.is_empty() && wildmatch(&p[1..], &s[1..]),
        '[' => {
            if s.is_empty() {
                return false;
            }
            match match_class(p, s[0]) {
                Some((m, used)) => m && wildmatch(&p[used..], &s[1..]),
                None => s[0] == '[' && wildmatch(&p[1..], &s[1..]),
            }
        }
        '\\' if p.len() > 1 => !s.is_empty() && s[0] == p[1] && wildmatch(&p[2..], &s[1..]),
        c => !s.is_empty() && s[0] == c && wildmatch(&p[1..], &s[1..]),
    }
}

fn unescape(s: &str) -> String {
    let mut out = String::new();
    let mut chars = s.chars();
    while let Some(c) = chars.next() {
        if c == '\\' {
            if let Some(n) = chars.next() {
                out.push(n);
            }
        } else {
            out.push(c);
        }
    }
    out
}

fn join(base: &str, name: &str) -> String {
    if base.is_empty() {
        name.to_string()
    } else if base.ends_with('/') {
        format!("{}{}", base, name)
    } else {
        format!("{}/{}", base, name)
    }
}

/// Expands a glob pattern into sorted matching paths (empty if none).
pub fn glob(pattern: &str) -> Vec<String> {
    let absolute = pattern.starts_with('/');
    let comps: Vec<&str> = pattern.split('/').filter(|c| !c.is_empty()).collect();
    if comps.is_empty() {
        return Vec::new();
    }
    let mut paths: Vec<String> = vec![if absolute {
        "/".to_string()
    } else {
        String::new()
    }];

    for comp in comps {
        let has_glob = comp.chars().any(|c| matches!(c, '*' | '?' | '['));
        let mut next: Vec<String> = Vec::new();
        for base in &paths {
            if !has_glob {
                let cand = join(base, &unescape(comp));
                if fs::symlink_metadata(&cand).is_ok() {
                    next.push(cand);
                }
            } else {
                let dir = if base.is_empty() { "." } else { base.as_str() };
                if let Ok(rd) = fs::read_dir(dir) {
                    let pc: Vec<char> = comp.chars().collect();
                    let mut names: Vec<String> = rd
                        .filter_map(|e| e.ok())
                        .map(|e| e.file_name().to_string_lossy().into_owned())
                        .collect();
                    names.sort();
                    for name in names {
                        if name.starts_with('.') && !comp.starts_with('.') {
                            continue;
                        }
                        let nc: Vec<char> = name.chars().collect();
                        if wildmatch(&pc, &nc) {
                            next.push(join(base, &name));
                        }
                    }
                }
            }
        }
        paths = next;
        if paths.is_empty() {
            break;
        }
    }
    paths
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lexer::{lex, Token};

    fn chars(s: &str) -> Vec<char> {
        s.chars().collect()
    }

    fn words(sh: &Shell, line: &str) -> Vec<String> {
        let mut out = Vec::new();
        for t in lex(line).unwrap() {
            if let Token::Word(w) = t {
                out.extend(expand_word(sh, &w));
            }
        }
        out
    }

    #[test]
    fn wildcards() {
        assert!(wildmatch(&chars("a*c"), &chars("abc")));
        assert!(wildmatch(&chars("*.txt"), &chars("notes.txt")));
        assert!(!wildmatch(&chars("*.txt"), &chars("notes.md")));
        assert!(wildmatch(&chars("f?o"), &chars("foo")));
        assert!(wildmatch(&chars("[a-c]x"), &chars("bx")));
        assert!(!wildmatch(&chars("[!a-c]x"), &chars("bx")));
        assert!(wildmatch(&chars("a\\*b"), &chars("a*b")));
    }

    #[test]
    fn unquoted_variable_is_split_quoted_is_not() {
        let mut sh = Shell::new();
        sh.vars.insert("X".to_string(), "a b".to_string());
        assert_eq!(words(&sh, "echo $X"), vec!["echo", "a", "b"]);
        assert_eq!(words(&sh, "echo \"$X\""), vec!["echo", "a b"]);
    }

    #[test]
    fn empty_quotes_make_an_empty_argument() {
        let sh = Shell::new();
        assert_eq!(words(&sh, "echo \"\""), vec!["echo".to_string(), String::new()]);
    }

    #[test]
    fn last_status_variable() {
        let mut sh = Shell::new();
        sh.last_status = 7;
        assert_eq!(words(&sh, "echo $?"), vec!["echo", "7"]);
    }

    #[test]
    fn glob_without_match_stays_literal() {
        let sh = Shell::new();
        assert_eq!(
            words(&sh, "echo /definitely/not/here/*.zzz"),
            vec!["echo", "/definitely/not/here/*.zzz"]
        );
    }
}
