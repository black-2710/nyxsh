//! The change journal: an append-only JSON-lines record of what was changed
//! through nyxsh, with enough information to undo it where that is possible.
//!
//! State directory: $NYX_STATE_DIR, else /var/lib/nyxsh for root, else
//! ~/.nyx (mode 0700). Files: journal.jsonl, snapshots/ (copies of files
//! before `edit` changed them), tmp/ (working copies while editing).
//!
//! Undoing is itself journaled (kind "undo", `reverts` = the entry's id), and
//! an entry counts as undone once such a record exists.

use std::collections::HashSet;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

use crate::sysutil;
use crate::value::{from_json, to_json, Value};

#[derive(Clone, Debug, PartialEq)]
pub enum Undo {
    /// Run this nyxsh command line (as separate words).
    Command(Vec<String>),
    /// Put a snapshot back over a file.
    Restore { file: String, snapshot: String },
    /// Remove a file that the change created.
    Delete { file: String },
}

impl Undo {
    pub fn describe(&self) -> String {
        match self {
            Undo::Command(a) => format!("run: {}", sysutil::shell_join(a)),
            Undo::Restore { file, snapshot } => format!("restore {} from {}", file, snapshot),
            Undo::Delete { file } => format!("delete {}", file),
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Entry {
    pub id: u64,
    pub time: String,
    pub user: String,
    pub kind: String,
    pub summary: String,
    pub argv: Vec<String>,
    pub undo: Option<Undo>,
    pub reverts: Option<u64>,
    pub note: String,
}

// -------------------------------------------------------------- JSON form

fn strs(v: &[String]) -> Value {
    Value::List(v.iter().map(|s| Value::Str(s.clone())).collect())
}

pub fn entry_to_value(e: &Entry) -> Value {
    let undo = match &e.undo {
        None => Value::Null,
        Some(Undo::Command(a)) => Value::Record(vec![
            ("type".to_string(), Value::Str("command".to_string())),
            ("argv".to_string(), strs(a)),
        ]),
        Some(Undo::Restore { file, snapshot }) => Value::Record(vec![
            ("type".to_string(), Value::Str("restore".to_string())),
            ("file".to_string(), Value::Str(file.clone())),
            ("snapshot".to_string(), Value::Str(snapshot.clone())),
        ]),
        Some(Undo::Delete { file }) => Value::Record(vec![
            ("type".to_string(), Value::Str("delete".to_string())),
            ("file".to_string(), Value::Str(file.clone())),
        ]),
    };
    Value::Record(vec![
        ("id".to_string(), Value::Int(e.id as i64)),
        ("time".to_string(), Value::Str(e.time.clone())),
        ("user".to_string(), Value::Str(e.user.clone())),
        ("kind".to_string(), Value::Str(e.kind.clone())),
        ("summary".to_string(), Value::Str(e.summary.clone())),
        ("argv".to_string(), strs(&e.argv)),
        ("undo".to_string(), undo),
        (
            "reverts".to_string(),
            match e.reverts {
                Some(r) => Value::Int(r as i64),
                None => Value::Null,
            },
        ),
        ("note".to_string(), Value::Str(e.note.clone())),
    ])
}

fn field<'a>(f: &'a [(String, Value)], key: &str) -> Option<&'a Value> {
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

fn str_list(v: Option<&Value>) -> Vec<String> {
    match v {
        Some(Value::List(items)) => items
            .iter()
            .filter_map(|i| match i {
                Value::Str(s) => Some(s.clone()),
                _ => None,
            })
            .collect(),
        _ => Vec::new(),
    }
}

pub fn entry_from_value(v: &Value) -> Option<Entry> {
    let f = match v {
        Value::Record(f) => f,
        _ => return None,
    };
    let id = match field(f, "id") {
        Some(Value::Int(i)) if *i >= 0 => *i as u64,
        _ => return None,
    };
    let undo = match field(f, "undo") {
        Some(Value::Record(u)) => match field(u, "type") {
            Some(Value::Str(t)) => match t.as_str() {
                "command" => Some(Undo::Command(str_list(field(u, "argv")))),
                "restore" => Some(Undo::Restore {
                    file: text(field(u, "file")),
                    snapshot: text(field(u, "snapshot")),
                }),
                "delete" => Some(Undo::Delete {
                    file: text(field(u, "file")),
                }),
                _ => None,
            },
            _ => None,
        },
        _ => None,
    };
    let reverts = match field(f, "reverts") {
        Some(Value::Int(i)) if *i >= 0 => Some(*i as u64),
        _ => None,
    };
    Some(Entry {
        id,
        time: text(field(f, "time")),
        user: text(field(f, "user")),
        kind: text(field(f, "kind")),
        summary: text(field(f, "summary")),
        argv: str_list(field(f, "argv")),
        undo,
        reverts,
        note: text(field(f, "note")),
    })
}

// ----------------------------------------------------------------- storage

pub fn state_dir() -> PathBuf {
    if let Ok(d) = std::env::var("NYX_STATE_DIR") {
        if !d.is_empty() {
            return PathBuf::from(d);
        }
    }
    if sysutil::euid() == 0 {
        PathBuf::from("/var/lib/nyxsh")
    } else {
        PathBuf::from(sysutil::home_dir().unwrap_or_else(|| "/tmp".to_string())).join(".nyx")
    }
}

pub fn journal_path() -> PathBuf {
    state_dir().join("journal.jsonl")
}

pub fn snapshot_dir() -> PathBuf {
    state_dir().join("snapshots")
}

pub fn tmp_dir() -> PathBuf {
    state_dir().join("tmp")
}

/// Creates the directory (and parents) and makes it private.
pub fn ensure_dir(p: &Path) -> std::io::Result<()> {
    fs::create_dir_all(p)?;
    fs::set_permissions(p, fs::Permissions::from_mode(0o700))
}

/// Writes a file readable only by its owner.
pub fn write_private(path: &Path, data: &[u8]) -> std::io::Result<()> {
    let mut f = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(path)?;
    f.write_all(data)
}

pub fn read_from(path: &Path) -> Vec<Entry> {
    let text = fs::read_to_string(path).unwrap_or_default();
    text.lines()
        .filter(|l| !l.trim().is_empty())
        .filter_map(|l| from_json(l).ok())
        .filter_map(|v| entry_from_value(&v))
        .collect()
}

pub fn read_all() -> Vec<Entry> {
    read_from(&journal_path())
}

pub fn append_to(path: &Path, e: &Entry) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        ensure_dir(parent)?;
    }
    let mut f = OpenOptions::new()
        .append(true)
        .create(true)
        .mode(0o600)
        .open(path)?;
    writeln!(f, "{}", to_json(&entry_to_value(e), false))
}

pub fn next_id(entries: &[Entry]) -> u64 {
    entries.iter().map(|e| e.id).max().unwrap_or(0) + 1
}

/// Ids of entries that a later "undo" entry has reverted.
pub fn undone_ids(entries: &[Entry]) -> HashSet<u64> {
    entries.iter().filter_map(|e| e.reverts).collect()
}

/// Appends an entry with an explicit id. `None` when journaling is switched
/// off by policy or the file cannot be written (a warning is printed).
pub fn record_with_id(
    id: u64,
    kind: &str,
    summary: &str,
    argv: &[String],
    undo: Option<Undo>,
    reverts: Option<u64>,
    note: &str,
) -> Option<u64> {
    if !crate::policy::get().journal_enabled {
        return None;
    }
    let e = Entry {
        id,
        time: sysutil::utc_timestamp(),
        user: sysutil::user_name(sysutil::uid()),
        kind: kind.to_string(),
        summary: summary.to_string(),
        argv: argv.to_vec(),
        undo,
        reverts,
        note: note.to_string(),
    };
    let path = journal_path();
    match append_to(&path, &e) {
        Ok(()) => Some(id),
        Err(err) => {
            eprintln!("nyxsh: journal: cannot write {}: {}", path.display(), err);
            None
        }
    }
}

pub fn record(
    kind: &str,
    summary: &str,
    argv: &[String],
    undo: Option<Undo>,
    note: &str,
) -> Option<u64> {
    let id = next_id(&read_all());
    record_with_id(id, kind, summary, argv, undo, None, note)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("nyxsh-journal-{}-{}", name, std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        d
    }

    fn entry(id: u64, undo: Option<Undo>, reverts: Option<u64>) -> Entry {
        Entry {
            id,
            time: "2026-01-01T00:00:00Z".to_string(),
            user: "alice".to_string(),
            kind: "svc".to_string(),
            summary: "svc stop nginx".to_string(),
            argv: vec!["svc".to_string(), "stop".to_string(), "nginx".to_string()],
            undo,
            reverts,
            note: "a \"quoted\" note\nwith a newline".to_string(),
        }
    }

    #[test]
    fn every_undo_kind_survives_a_json_round_trip() {
        let kinds = vec![
            None,
            Some(Undo::Command(vec!["svc".to_string(), "start".to_string(), "nginx".to_string()])),
            Some(Undo::Restore {
                file: "/etc/ssh/sshd_config".to_string(),
                snapshot: "/home/a/.nyx/snapshots/3-sshd_config".to_string(),
            }),
            Some(Undo::Delete {
                file: "/etc/new.conf".to_string(),
            }),
        ];
        for u in kinds {
            let e = entry(7, u, Some(3));
            let text = to_json(&entry_to_value(&e), false);
            assert!(!text.contains('\n'), "a journal line must be one line");
            let back = entry_from_value(&from_json(&text).unwrap()).unwrap();
            assert_eq!(back, e);
        }
    }

    #[test]
    fn append_and_read_back_in_order() {
        let d = tmp("append");
        let path = d.join("state/journal.jsonl");
        append_to(&path, &entry(1, None, None)).unwrap();
        append_to(&path, &entry(2, None, None)).unwrap();
        let all = read_from(&path);
        assert_eq!(all.iter().map(|e| e.id).collect::<Vec<_>>(), vec![1, 2]);
        assert_eq!(next_id(&all), 3);
        let mode = fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn bad_lines_are_skipped() {
        let d = tmp("bad");
        let path = d.join("journal.jsonl");
        append_to(&path, &entry(1, None, None)).unwrap();
        let mut f = OpenOptions::new().append(true).open(&path).unwrap();
        writeln!(f, "this is not json").unwrap();
        writeln!(f, "{{\"id\": \"not a number\"}}").unwrap();
        append_to(&path, &entry(2, None, None)).unwrap();
        assert_eq!(read_from(&path).len(), 2);
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn ids_start_at_one_and_undone_entries_are_found() {
        assert_eq!(next_id(&[]), 1);
        let es = vec![
            entry(1, None, None),
            entry(2, None, None),
            entry(3, None, Some(1)),
        ];
        let u = undone_ids(&es);
        assert!(u.contains(&1));
        assert!(!u.contains(&2));
    }

    #[test]
    fn descriptions_are_readable() {
        assert_eq!(
            Undo::Command(vec!["fw".to_string(), "remove".to_string(), "443/tcp".to_string()]).describe(),
            "run: fw remove 443/tcp"
        );
        assert!(Undo::Delete { file: "/x".to_string() }.describe().contains("delete /x"));
    }
}
