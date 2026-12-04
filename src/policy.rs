//! The policy file: what this machine's administrators want nyxsh to enforce.
//!
//! Files (later ones override earlier keys): /etc/nyxsh/policy.toml, then
//! ~/.nyx/policy.toml. NYX_POLICY=<file> replaces both (used by the tests).
//!
//! ```toml
//! environment = "prod"                 # prod | staging | dev
//!
//! [edit]
//! protected = ["/etc/shadow", "/boot"]  # `edit` refuses these unless --force
//! require_validator = false             # refuse files that have no validator
//!
//! [journal]
//! enabled = true                        # record changes for `changes` / `undo`
//!
//! [safety]
//! protected = ["/srv/data"]             # extra paths the destructive-command guard protects
//!
//! [history]
//! enabled = true                        # record commands for `history` / `runbook`
//! ```
//!
//! A mistyped key or a broken file never stops the shell: it produces a
//! warning (shown by `policy`) and the defaults stay in force.

use std::sync::OnceLock;

use crate::shell::Shell;
use crate::sysutil;
use crate::toml::{self, TomlValue};
use crate::value::Value;

#[derive(Clone, Debug, Default)]
pub struct Policy {
    pub files: Vec<String>,
    pub environment: String,
    pub edit_protected: Vec<String>,
    pub edit_require_validator: bool,
    pub journal_enabled: bool,
    pub safety_protected: Vec<String>,
    pub history_enabled: bool,
    pub warnings: Vec<String>,
}

pub fn defaults() -> Policy {
    Policy {
        journal_enabled: true,
        history_enabled: true,
        ..Default::default()
    }
}

/// Applies parsed settings on top of `p`.
pub fn apply(mut p: Policy, pairs: &[(String, TomlValue)]) -> Policy {
    for (k, v) in pairs {
        match (k.as_str(), v) {
            ("environment", TomlValue::Str(s)) => {
                if matches!(s.as_str(), "prod" | "staging" | "dev") {
                    p.environment = s.clone();
                } else {
                    p.warnings.push(format!(
                        "environment must be prod, staging or dev, not '{}'",
                        s
                    ));
                }
            }
            ("edit.protected", TomlValue::List(l)) => p.edit_protected = l.clone(),
            ("edit.require_validator", TomlValue::Bool(b)) => p.edit_require_validator = *b,
            ("journal.enabled", TomlValue::Bool(b)) => p.journal_enabled = *b,
            ("safety.protected", TomlValue::List(l)) => p.safety_protected = l.clone(),
            ("history.enabled", TomlValue::Bool(b)) => p.history_enabled = *b,
            (key, _) => p
                .warnings
                .push(format!("unknown setting or wrong value type: '{}'", key)),
        }
    }
    p
}

impl Policy {
    /// True if `path` is one of the protected paths or lies below one.
    pub fn is_edit_protected(&self, path: &str) -> bool {
        self.edit_protected.iter().any(|e| {
            let e = e.trim_end_matches('/');
            !e.is_empty() && (path == e || path.starts_with(&format!("{}/", e)))
        })
    }
}

fn policy_paths() -> Vec<String> {
    match std::env::var("NYX_POLICY") {
        Ok(p) if !p.is_empty() => vec![p],
        _ => {
            let mut v = vec!["/etc/nyxsh/policy.toml".to_string()];
            if let Some(h) = sysutil::home_dir() {
                v.push(format!("{}/.nyx/policy.toml", h));
            }
            v
        }
    }
}

pub fn load() -> Policy {
    let mut p = defaults();
    for path in policy_paths() {
        if let Ok(text) = std::fs::read_to_string(&path) {
            match toml::parse(&text) {
                Ok(pairs) => {
                    p.files.push(path.clone());
                    p = apply(p, &pairs);
                }
                Err(e) => p.warnings.push(format!("{}: {}", path, e)),
            }
        }
    }
    p
}

static POLICY: OnceLock<Policy> = OnceLock::new();

/// The policy for this process (loaded once).
pub fn get() -> &'static Policy {
    POLICY.get_or_init(|| {
        let p = load();
        if std::env::var_os("NYX_NESTED").is_none() {
            for w in &p.warnings {
                eprintln!("nyxsh: policy: {}", w);
            }
        }
        p
    })
}

fn list(v: &[String]) -> Value {
    Value::List(v.iter().map(|s| Value::Str(s.clone())).collect())
}

/// `policy`: the effective policy and where it came from.
pub fn policy(_sh: &mut Shell, _args: &[String]) -> Result<Value, i32> {
    let p = get();
    Ok(Value::Record(vec![
        ("files".to_string(), list(&p.files)),
        (
            "environment".to_string(),
            if p.environment.is_empty() {
                Value::Null
            } else {
                Value::Str(p.environment.clone())
            },
        ),
        ("edit_protected".to_string(), list(&p.edit_protected)),
        (
            "edit_require_validator".to_string(),
            Value::Bool(p.edit_require_validator),
        ),
        ("journal_enabled".to_string(), Value::Bool(p.journal_enabled)),
        ("history_enabled".to_string(), Value::Bool(p.history_enabled)),
        ("safety_protected".to_string(), list(&p.safety_protected)),
        ("warnings".to_string(), list(&p.warnings)),
    ]))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn p(text: &str) -> Policy {
        apply(defaults(), &toml::parse(text).unwrap())
    }

    #[test]
    fn defaults_are_permissive_but_journal_on() {
        let d = defaults();
        assert!(d.journal_enabled);
        assert!(d.history_enabled);
        assert!(d.edit_protected.is_empty());
        assert!(!d.edit_require_validator);
        assert_eq!(d.environment, "");
    }

    #[test]
    fn settings_are_applied() {
        let x = p("environment = \"prod\"\n[edit]\nprotected = [\"/etc/shadow\"]\nrequire_validator = true\n[journal]\nenabled = false\n[safety]\nprotected = [\"/srv/data\"]\n[history]\nenabled = false\n");
        assert!(!x.history_enabled);
        assert_eq!(x.environment, "prod");
        assert_eq!(x.edit_protected, vec!["/etc/shadow".to_string()]);
        assert!(x.edit_require_validator);
        assert!(!x.journal_enabled);
        assert_eq!(x.safety_protected, vec!["/srv/data".to_string()]);
        assert!(x.warnings.is_empty());
    }

    #[test]
    fn typos_and_wrong_types_become_warnings() {
        let x = p("environmnet = \"prod\"\n[edit]\nprotected = true\n");
        assert_eq!(x.warnings.len(), 2);
        let y = p("environment = \"production\"\n");
        assert_eq!(y.warnings.len(), 1);
        assert_eq!(y.environment, "");
    }

    #[test]
    fn protected_paths_cover_their_subtree() {
        let x = p("[edit]\nprotected = [\"/etc/shadow\", \"/boot/\"]\n");
        assert!(x.is_edit_protected("/etc/shadow"));
        assert!(x.is_edit_protected("/boot"));
        assert!(x.is_edit_protected("/boot/grub/grub.cfg"));
        assert!(!x.is_edit_protected("/etc/shadow-backup"));
        assert!(!x.is_edit_protected("/bootleg"));
        assert!(!x.is_edit_protected("/etc/hosts"));
    }
}
