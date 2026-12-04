//! Safety guard: spots destructive commands before they run.
//!
//! This is a seat belt, not a sandbox. It inspects the *expanded* argv of each
//! pipeline stage (so `rm -rf /*` is seen as `rm -rf /bin /boot ...`), and
//! asks for an explicit "yes" before continuing. It can be switched off with
//! `safe off` or NYX_SAFE=0.

pub struct StageView<'a> {
    pub argv: &'a [String],
    pub stdout: Option<&'a str>,
}

const PROTECTED: &[&str] = &[
    "/", "/bin", "/boot", "/dev", "/etc", "/home", "/lib", "/lib32", "/lib64", "/opt", "/proc",
    "/root", "/sbin", "/srv", "/sys", "/usr", "/var", "/mnt", "/media", "/usr/bin", "/usr/sbin",
    "/usr/lib", "/var/lib",
];

fn base(s: &str) -> &str {
    s.rsplit('/').next().unwrap_or(s)
}

fn is_protected(path: &str) -> bool {
    let mut p = path.to_string();
    while p.len() > 1 && p.ends_with('/') {
        p.pop();
    }
    if PROTECTED.contains(&p.as_str()) {
        return true;
    }
    let extra = &crate::policy::get().safety_protected;
    if extra.iter().any(|e| e.trim_end_matches('/') == p) {
        return true;
    }
    let home = std::env::var("HOME").unwrap_or_default();
    if !home.is_empty() && home != "/" && p == home {
        return true;
    }
    if let Ok(c) = std::fs::canonicalize(&p) {
        let cs = c.to_string_lossy().into_owned();
        if PROTECTED.contains(&cs.as_str()) {
            return true;
        }
        if extra.iter().any(|e| e.trim_end_matches('/') == cs) {
            return true;
        }
        if !home.is_empty() && home != "/" && cs == home {
            return true;
        }
    }
    false
}

fn is_block_device(p: &str) -> bool {
    ["/dev/sd", "/dev/nvme", "/dev/vd", "/dev/hd", "/dev/xvd", "/dev/mmcblk"]
        .iter()
        .any(|pre| p.starts_with(pre))
}

/// Index of the real command, skipping wrappers such as `sudo -u bob`.
fn command_start(argv: &[String]) -> usize {
    let mut i = 0;
    while i < argv.len()
        && matches!(
            base(&argv[i]),
            "sudo" | "doas" | "nohup" | "time" | "nice" | "command"
        )
    {
        i += 1;
        while i < argv.len() && argv[i].starts_with('-') {
            let takes_arg = matches!(
                argv[i].as_str(),
                "-u" | "-g" | "-C" | "-h" | "-p" | "-r" | "-t" | "-U"
            );
            i += if takes_arg { 2 } else { 1 };
        }
    }
    i.min(argv.len())
}

/// Returns a human-readable reason for every risky thing found.
pub fn check(stages: &[StageView]) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();

    for sv in stages {
        let a = sv.argv;
        if a.is_empty() {
            continue;
        }
        let s = command_start(a);
        if s >= a.len() {
            continue;
        }
        let cmd = base(&a[s]);
        let args = &a[s + 1..];

        match cmd {
            "rm" => {
                let mut recursive = false;
                let mut no_preserve = false;
                let mut dashdash = false;
                let mut targets: Vec<&str> = Vec::new();
                for x in args {
                    if dashdash {
                        targets.push(x.as_str());
                    } else if x == "--" {
                        dashdash = true;
                    } else if x == "--recursive" {
                        recursive = true;
                    } else if x == "--no-preserve-root" {
                        no_preserve = true;
                    } else if x.starts_with("--") {
                        // other long options: ignore
                    } else if x.starts_with('-') && x.len() > 1 {
                        if x.contains('r') || x.contains('R') {
                            recursive = true;
                        }
                    } else {
                        targets.push(x.as_str());
                    }
                }
                if no_preserve {
                    out.push("rm --no-preserve-root disables the safeguard for '/'".to_string());
                }
                if recursive {
                    for t in targets {
                        if is_protected(t) {
                            out.push(format!("recursive delete of protected path '{}'", t));
                        }
                    }
                }
            }
            "dd" => {
                for x in args {
                    if let Some(dev) = x.strip_prefix("of=") {
                        if dev.starts_with("/dev/")
                            && !matches!(
                                dev,
                                "/dev/null" | "/dev/zero" | "/dev/stdout" | "/dev/stderr" | "/dev/tty"
                            )
                        {
                            out.push(format!("dd writes directly onto device {}", dev));
                        }
                    }
                }
            }
            "shred" => {
                for x in args {
                    if x.starts_with("/dev/") {
                        out.push(format!("shred will destroy device {}", x));
                    }
                }
            }
            "wipefs" | "mke2fs" | "blkdiscard" => {
                out.push(format!("'{}' can destroy all data on a device", cmd));
            }
            c if c.starts_with("mkfs") => {
                out.push(format!("'{}' formats a device and destroys its data", cmd));
            }
            "chmod" | "chown" | "chgrp" => {
                let recursive = args.iter().any(|x| {
                    x == "--recursive"
                        || (x.starts_with('-') && !x.starts_with("--") && x.contains('R'))
                });
                if recursive {
                    for x in args {
                        if !x.starts_with('-') && is_protected(x) {
                            out.push(format!("recursive {} on protected path '{}'", cmd, x));
                        }
                    }
                }
            }
            "mv" => {
                let paths: Vec<&String> = args.iter().filter(|x| !x.starts_with('-')).collect();
                if paths.len() >= 2 {
                    for x in &paths[..paths.len() - 1] {
                        if is_protected(x) {
                            out.push(format!("moving protected path '{}'", x));
                        }
                    }
                }
            }
            "shutdown" | "reboot" | "poweroff" | "halt" => {
                out.push(format!("'{}' will stop or restart this machine", cmd));
            }
            "init" | "telinit" => {
                if args.iter().any(|x| x == "0" || x == "6") {
                    out.push(format!("'{}' will stop or restart this machine", cmd));
                }
            }
            "systemctl" => {
                if args
                    .iter()
                    .any(|x| matches!(x.as_str(), "reboot" | "poweroff" | "halt" | "kexec"))
                {
                    out.push("systemctl will stop or restart this machine".to_string());
                }
            }
            _ => {}
        }

        if let Some(p) = sv.stdout {
            if is_block_device(p) {
                out.push(format!("redirects output onto block device {}", p));
            }
        }
    }

    // curl ... | sh
    let names: Vec<&str> = stages
        .iter()
        .filter(|s| !s.argv.is_empty())
        .map(|s| {
            let idx = command_start(s.argv).min(s.argv.len() - 1);
            base(&s.argv[idx])
        })
        .collect();
    if names.len() >= 2 {
        let first = names[0];
        let last = names[names.len() - 1];
        if matches!(first, "curl" | "wget") && matches!(last, "sh" | "bash" | "zsh" | "dash" | "ksh")
        {
            out.push("downloads from the network and pipes it straight into a shell".to_string());
        }
    }

    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn v(args: &[&str]) -> Vec<String> {
        args.iter().map(|s| s.to_string()).collect()
    }

    fn run(args: &[&str]) -> Vec<String> {
        let a = v(args);
        check(&[StageView {
            argv: &a,
            stdout: None,
        }])
    }

    #[test]
    fn flags_rm_rf_on_protected_paths() {
        assert!(!run(&["rm", "-rf", "/etc"]).is_empty());
        assert!(!run(&["rm", "-rf", "/"]).is_empty());
        assert!(!run(&["sudo", "rm", "-fr", "/usr"]).is_empty());
    }

    #[test]
    fn allows_ordinary_rm() {
        assert!(run(&["rm", "-rf", "/tmp/nyxsh-test-dir"]).is_empty());
        assert!(run(&["rm", "file.txt"]).is_empty());
        assert!(run(&["rm", "/etc"]).is_empty()); // not recursive
    }

    #[test]
    fn flags_device_writes_and_power() {
        assert!(!run(&["dd", "if=/dev/zero", "of=/dev/sda"]).is_empty());
        assert!(run(&["dd", "if=/dev/zero", "of=/dev/null"]).is_empty());
        assert!(!run(&["reboot"]).is_empty());
        assert!(!run(&["mkfs.ext4", "/dev/sdb1"]).is_empty());
    }

    #[test]
    fn mv_only_checks_sources() {
        assert!(run(&["mv", "file", "/etc"]).is_empty());
        assert!(!run(&["mv", "/etc", "/tmp/etc.bak"]).is_empty());
    }

    #[test]
    fn flags_curl_pipe_shell() {
        let a = v(&["curl", "http://x"]);
        let b = v(&["sudo", "bash"]);
        let r = check(&[
            StageView {
                argv: &a,
                stdout: None,
            },
            StageView {
                argv: &b,
                stdout: None,
            },
        ]);
        assert!(!r.is_empty());
    }
}
