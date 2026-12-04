//! `findbig` (what is eating the disk?) and `watch` (repeat a command).
//! Both run inside the shell process and stop on Ctrl-C (see signals.rs).

use std::cmp::Reverse;
use std::collections::BinaryHeap;
use std::fs;
use std::io::Write;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::thread;
use std::time::{Duration, Instant};

use crate::shell::Shell;
use crate::signals;
use crate::sysutil;
use crate::value::{Column, Table, Value};

// ---------------------------------------------------------------- findbig

const FINDBIG_USAGE: &str = "usage: findbig [PATH] [-n N] [--dirs] [--all-fs]\n  default       the N biggest files under PATH (default: .)\n  --dirs        the biggest entries directly under PATH, directories counted in full\n  --all-fs      also descend into other mounted filesystems (default: stay on one)";

struct Walk {
    dev: u64,
    all_fs: bool,
    seen: u64,
    unreadable: u64,
}

/// Disk usage of a file in bytes (allocated blocks, so sparse files count right).
fn used_bytes(md: &fs::Metadata) -> u64 {
    md.blocks() * 512
}

/// Keeps the `n` biggest (size, path) pairs. Returns false if interrupted.
fn scan_files(
    root: &Path,
    w: &mut Walk,
    heap: &mut BinaryHeap<Reverse<(u64, String)>>,
    n: usize,
) -> bool {
    let mut stack: Vec<PathBuf> = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        if signals::interrupted() {
            return false;
        }
        let rd = match fs::read_dir(&dir) {
            Ok(r) => r,
            Err(_) => {
                w.unreadable += 1;
                continue;
            }
        };
        for e in rd.flatten() {
            w.seen += 1;
            let md = match e.metadata() {
                Ok(m) => m,
                Err(_) => {
                    w.unreadable += 1;
                    continue;
                }
            };
            let ft = md.file_type();
            if ft.is_symlink() {
                continue;
            }
            if ft.is_dir() {
                if !w.all_fs && md.dev() != w.dev {
                    continue;
                }
                stack.push(e.path());
            } else if ft.is_file() {
                heap.push(Reverse((
                    used_bytes(&md),
                    e.path().to_string_lossy().into_owned(),
                )));
                if heap.len() > n {
                    heap.pop();
                }
            }
        }
    }
    true
}

/// Total bytes under `root` (a file counts as itself). `None` if interrupted.
fn dir_total(root: &Path, w: &mut Walk) -> Option<u64> {
    let mut total = 0u64;
    let mut stack: Vec<PathBuf> = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        if signals::interrupted() {
            return None;
        }
        let rd = match fs::read_dir(&dir) {
            Ok(r) => r,
            Err(_) => {
                w.unreadable += 1;
                continue;
            }
        };
        for e in rd.flatten() {
            w.seen += 1;
            let md = match e.metadata() {
                Ok(m) => m,
                Err(_) => {
                    w.unreadable += 1;
                    continue;
                }
            };
            let ft = md.file_type();
            if ft.is_symlink() {
                continue;
            }
            if ft.is_dir() {
                if !w.all_fs && md.dev() != w.dev {
                    continue;
                }
                total += used_bytes(&md);
                stack.push(e.path());
            } else if ft.is_file() {
                total += used_bytes(&md);
            }
        }
    }
    Some(total)
}

pub fn findbig(_sh: &mut Shell, args: &[String]) -> Result<Value, i32> {
    let mut path = ".".to_string();
    let mut n: usize = 15;
    let mut dirs = false;
    let mut all_fs = false;
    let mut have_path = false;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "-n" => {
                i += 1;
                match args.get(i).and_then(|x| x.parse::<usize>().ok()) {
                    Some(v) if v > 0 => n = v,
                    _ => {
                        eprintln!("findbig: -n needs a positive number\n{}", FINDBIG_USAGE);
                        return Err(2);
                    }
                }
            }
            "--dirs" => dirs = true,
            "--all-fs" => all_fs = true,
            "-h" | "--help" => return Ok(Value::Str(FINDBIG_USAGE.to_string())),
            other => {
                if other.starts_with('-') || have_path {
                    eprintln!("findbig: unexpected argument '{}'\n{}", other, FINDBIG_USAGE);
                    return Err(2);
                }
                path = other.to_string();
                have_path = true;
            }
        }
        i += 1;
    }

    let root = Path::new(&path);
    let md = match fs::symlink_metadata(root) {
        Ok(m) => m,
        Err(e) => {
            eprintln!("findbig: cannot access '{}': {}", path, e);
            return Err(2);
        }
    };
    let mut w = Walk {
        dev: md.dev(),
        all_fs,
        seen: 0,
        unreadable: 0,
    };

    let mut rows: Vec<(u64, &'static str, String)> = Vec::new();
    if md.is_file() {
        rows.push((used_bytes(&md), "file", path.clone()));
    } else if dirs {
        let rd = match fs::read_dir(root) {
            Ok(r) => r,
            Err(e) => {
                eprintln!("findbig: cannot read '{}': {}", path, e);
                return Err(2);
            }
        };
        for e in rd.flatten() {
            let m = match e.metadata() {
                Ok(m) => m,
                Err(_) => {
                    w.unreadable += 1;
                    continue;
                }
            };
            let ft = m.file_type();
            if ft.is_symlink() {
                continue;
            }
            let p = e.path();
            if ft.is_dir() {
                if !all_fs && m.dev() != w.dev {
                    continue;
                }
                match dir_total(&p, &mut w) {
                    Some(t) => rows.push((
                        t + used_bytes(&m),
                        "dir",
                        p.to_string_lossy().into_owned(),
                    )),
                    None => {
                        eprintln!("findbig: interrupted");
                        return Err(130);
                    }
                }
            } else if ft.is_file() {
                rows.push((used_bytes(&m), "file", p.to_string_lossy().into_owned()));
            }
        }
        rows.sort_by(|a, b| b.0.cmp(&a.0));
        rows.truncate(n);
    } else {
        let mut heap: BinaryHeap<Reverse<(u64, String)>> = BinaryHeap::new();
        if !scan_files(root, &mut w, &mut heap, n) {
            eprintln!("findbig: interrupted");
            return Err(130);
        }
        let mut found: Vec<(u64, String)> = heap.into_iter().map(|Reverse(x)| x).collect();
        found.sort_by(|a, b| b.0.cmp(&a.0));
        for (size, p) in found {
            rows.push((size, "file", p));
        }
    }

    let mut t = Table::new(vec![
        Column::plain("size"),
        Column::plain("kind"),
        Column::plain("path"),
    ]);
    for (size, kind, p) in rows {
        t.rows.push(vec![
            Value::Size(size),
            Value::Str(kind.to_string()),
            Value::Str(p),
        ]);
    }
    t.notes.push(format!(
        "scanned {} entries ({} unreadable)",
        w.seen, w.unreadable
    ));
    Ok(Value::Table(t))
}

// ------------------------------------------------------------------ watch

const WATCH_USAGE: &str = "usage: watch [-n SECONDS] [-t] [--count N] COMMAND...\n  runs COMMAND every SECONDS (default 2) until Ctrl-C; quote pipelines: watch 'procs | first 5'\n  -t no title line, --count N stop after N runs, -d is accepted and ignored\n  output goes straight to the terminal, so watch itself cannot be piped";

pub fn watch(sh: &mut Shell, args: &[String]) -> Result<Value, i32> {
    let mut interval = 2.0f64;
    let mut no_title = false;
    let mut count: Option<usize> = None;
    let mut cmd: Vec<String> = Vec::new();
    let mut i = 0;
    while i < args.len() {
        if !cmd.is_empty() {
            cmd.push(args[i].clone());
            i += 1;
            continue;
        }
        match args[i].as_str() {
            "-n" | "--interval" => {
                i += 1;
                match args.get(i).and_then(|x| x.parse::<f64>().ok()) {
                    Some(v) if v >= 0.05 => interval = v,
                    _ => {
                        eprintln!("watch: -n needs a number of seconds (at least 0.05)\n{}", WATCH_USAGE);
                        return Err(2);
                    }
                }
            }
            "--count" => {
                i += 1;
                match args.get(i).and_then(|x| x.parse::<usize>().ok()) {
                    Some(v) if v > 0 => count = Some(v),
                    _ => {
                        eprintln!("watch: --count needs a positive number\n{}", WATCH_USAGE);
                        return Err(2);
                    }
                }
            }
            "-t" | "--no-title" => no_title = true,
            "-d" | "--differences" => {}
            "-h" | "--help" => return Ok(Value::Str(WATCH_USAGE.to_string())),
            other => {
                if other.starts_with('-') {
                    eprintln!("watch: unknown option '{}'\n{}", other, WATCH_USAGE);
                    return Err(2);
                }
                cmd.push(other.to_string());
            }
        }
        i += 1;
    }
    if cmd.is_empty() {
        eprintln!("{}", WATCH_USAGE);
        return Err(2);
    }
    let cmdline = cmd.join(" ");
    let tty = sysutil::isatty(1);
    let mut runs = 0usize;
    loop {
        if signals::interrupted() {
            return Err(130);
        }
        if tty {
            print!("\x1b[H\x1b[2J");
        }
        if !no_title {
            let ts = sysutil::utc_timestamp();
            println!("Every {}s: {}   {}", interval, cmdline, &ts[11..19]);
            println!();
        }
        let _ = std::io::stdout().flush();
        crate::exec::run_line(sh, &cmdline);
        let _ = std::io::stdout().flush();
        runs += 1;
        if let Some(c) = count {
            if runs >= c {
                break;
            }
        }
        let end = Instant::now() + Duration::from_secs_f64(interval);
        while Instant::now() < end {
            if signals::interrupted() {
                return Err(130);
            }
            thread::sleep(Duration::from_millis(50));
        }
    }
    Ok(Value::Null)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmpdir(name: &str) -> PathBuf {
        let p = std::env::temp_dir().join(format!("nyxsh-tools-{}-{}", name, std::process::id()));
        let _ = fs::remove_dir_all(&p);
        fs::create_dir_all(&p).unwrap();
        p
    }

    fn write_file(path: &Path, bytes: usize) {
        let mut f = fs::File::create(path).unwrap();
        f.write_all(&vec![b'x'; bytes]).unwrap();
    }

    fn sh() -> Shell {
        Shell::new()
    }

    fn paths(v: &Value) -> Vec<String> {
        match v {
            Value::Table(t) => t
                .rows
                .iter()
                .map(|r| crate::value::display(&r[2]))
                .collect(),
            _ => panic!("expected a table"),
        }
    }

    #[test]
    fn findbig_lists_the_biggest_files_first() {
        let d = tmpdir("files");
        write_file(&d.join("small.bin"), 1_000);
        write_file(&d.join("big.bin"), 800_000);
        fs::create_dir_all(d.join("sub")).unwrap();
        write_file(&d.join("sub/medium.bin"), 200_000);
        let args = vec![d.to_string_lossy().into_owned(), "-n".to_string(), "2".to_string()];
        let v = findbig(&mut sh(), &args).unwrap();
        let p = paths(&v);
        assert_eq!(p.len(), 2);
        assert!(p[0].ends_with("big.bin"));
        assert!(p[1].ends_with("medium.bin"));
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn findbig_dirs_counts_directories_in_full() {
        let d = tmpdir("dirs");
        fs::create_dir_all(d.join("fat")).unwrap();
        fs::create_dir_all(d.join("thin")).unwrap();
        write_file(&d.join("fat/a.bin"), 400_000);
        write_file(&d.join("fat/b.bin"), 400_000);
        write_file(&d.join("thin/c.bin"), 100_000);
        let args = vec![d.to_string_lossy().into_owned(), "--dirs".to_string()];
        let v = findbig(&mut sh(), &args).unwrap();
        let p = paths(&v);
        assert!(p[0].ends_with("fat"));
        assert!(p[1].ends_with("thin"));
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn findbig_errors() {
        assert!(findbig(&mut sh(), &["/definitely/not/here".to_string()]).is_err());
        assert!(findbig(&mut sh(), &["-n".to_string(), "x".to_string()]).is_err());
        assert!(findbig(&mut sh(), &["a".to_string(), "b".to_string()]).is_err());
    }

    #[test]
    fn findbig_on_a_single_file() {
        let d = tmpdir("single");
        let f = d.join("one.bin");
        write_file(&f, 5_000);
        let v = findbig(&mut sh(), &[f.to_string_lossy().into_owned()]).unwrap();
        assert_eq!(paths(&v).len(), 1);
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn watch_argument_errors() {
        assert!(watch(&mut sh(), &[]).is_err());
        assert!(watch(&mut sh(), &["-n".to_string(), "abc".to_string(), "x".to_string()]).is_err());
        assert!(watch(&mut sh(), &["--bogus".to_string(), "x".to_string()]).is_err());
    }
}
