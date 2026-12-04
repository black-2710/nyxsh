//! Distribution-neutral verbs: `pkg`, `fw`, `user`.
//!
//! Each verb is a *planner*: a pure function from (arguments, environment) to
//! the argv of the real command (apt-get, dnf, ufw, useradd, ...). The
//! executor then runs that argv like any other command, so job control,
//! pipes, the safety guard and the audit log all apply. Because planners are
//! pure, unit tests check every distribution without running anything.
//!
//! Common flags: `--dry` prints the command instead of running it, `-y` /
//! `--yes` answers the package manager's confirmation questions.
//! Test and override hooks: NYX_OS_RELEASE (path of an os-release file) and
//! NYX_FW (ufw | firewalld | nft).

use crate::sysutil;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Family {
    Debian,
    RedHat,
    Arch,
    Suse,
    Alpine,
    Unknown,
}

pub struct Env {
    pub family: Family,
    pub has_dnf: bool,
    pub root: bool,
    pub has_sudo: bool,
    /// Available firewall back ends in order of preference: ufw, firewalld, nft.
    pub fw_backends: Vec<String>,
    pub current_user: String,
}

impl Env {
    pub fn detect() -> Env {
        let path =
            std::env::var("NYX_OS_RELEASE").unwrap_or_else(|_| "/etc/os-release".to_string());
        let text = std::fs::read_to_string(path).unwrap_or_default();
        let fw_backends: Vec<String> = match std::env::var("NYX_FW") {
            Ok(v) if !v.is_empty() => vec![v],
            _ => {
                let mut v = Vec::new();
                if sysutil::find_in_path("ufw").is_some() {
                    v.push("ufw".to_string());
                }
                if sysutil::find_in_path("firewall-cmd").is_some() {
                    v.push("firewalld".to_string());
                }
                if sysutil::find_in_path("nft").is_some() {
                    v.push("nft".to_string());
                }
                v
            }
        };
        Env {
            family: family_from_os_release(&text),
            has_dnf: sysutil::find_in_path("dnf").is_some(),
            root: sysutil::euid() == 0,
            has_sudo: sysutil::find_in_path("sudo").is_some(),
            fw_backends,
            current_user: sysutil::user_name(sysutil::uid()),
        }
    }
}

// ------------------------------------------------------------ distribution

/// Returns (ID, ID_LIKE words) from the text of an os-release file.
pub fn parse_os_release(text: &str) -> (String, Vec<String>) {
    let mut id = String::new();
    let mut like: Vec<String> = Vec::new();
    for line in text.lines() {
        let line = line.trim();
        if let Some((k, v)) = line.split_once('=') {
            let v = v.trim().trim_matches('"').trim_matches('\'').to_string();
            match k {
                "ID" => id = v.to_lowercase(),
                "ID_LIKE" => {
                    like = v.split_whitespace().map(|x| x.to_lowercase()).collect();
                }
                _ => {}
            }
        }
    }
    (id, like)
}

fn family_of_name(n: &str) -> Option<Family> {
    Some(match n {
        "debian" | "ubuntu" | "linuxmint" | "raspbian" | "pop" | "kali" => Family::Debian,
        "rhel" | "centos" | "fedora" | "rocky" | "almalinux" | "ol" | "amzn" => Family::RedHat,
        "arch" | "manjaro" | "endeavouros" | "artix" => Family::Arch,
        "alpine" => Family::Alpine,
        x if x.starts_with("opensuse") || x == "suse" || x == "sles" || x == "sled" => {
            Family::Suse
        }
        _ => return None,
    })
}

pub fn family_from_os_release(text: &str) -> Family {
    let (id, like) = parse_os_release(text);
    std::iter::once(id)
        .chain(like)
        .find_map(|n| family_of_name(&n))
        .unwrap_or(Family::Unknown)
}

// ---------------------------------------------------------------- helpers

struct Flags {
    yes: bool,
    dry: bool,
    purge: bool,
    all: bool,
    deny: bool,
    words: Vec<String>,
}

fn parse_flags(verb: &str, args: &[String]) -> Result<Flags, String> {
    let mut f = Flags {
        yes: false,
        dry: false,
        purge: false,
        all: false,
        deny: false,
        words: Vec::new(),
    };
    for a in args {
        match a.as_str() {
            "-y" | "--yes" => f.yes = true,
            "--dry" | "--dry-run" => f.dry = true,
            "--purge" => f.purge = true,
            "-a" | "--all" => f.all = true,
            "--deny" => f.deny = true,
            x if x.starts_with('-') => {
                return Err(format!("{}: unknown option '{}'", verb, x));
            }
            _ => f.words.push(a.clone()),
        }
    }
    Ok(f)
}

fn v(a: &[&str]) -> Vec<String> {
    a.iter().map(|x| x.to_string()).collect()
}

/// Adds sudo when root is needed, or turns the plan into a printable line.
fn finish(
    mut argv: Vec<String>,
    needs_root: bool,
    env: &Env,
    dry: bool,
    verb: &str,
) -> Result<Vec<String>, String> {
    if needs_root && !env.root {
        if env.has_sudo {
            argv.insert(0, "sudo".to_string());
        } else {
            return Err(format!("{}: this needs root, and sudo was not found", verb));
        }
    }
    if dry {
        return Ok(vec![
            "printf".to_string(),
            "%s\\n".to_string(),
            format!("would run: {}", argv.join(" ")),
        ]);
    }
    Ok(argv)
}

fn valid_pkg_name(s: &str) -> bool {
    let mut chars = s.chars();
    match chars.next() {
        Some(c) if c.is_ascii_alphanumeric() => {}
        _ => return false,
    }
    chars.all(|c| c.is_ascii_alphanumeric() || "+._:@=~-".contains(c))
}

fn valid_user_name(s: &str) -> bool {
    if s.is_empty() || s.len() > 32 {
        return false;
    }
    let mut chars = s.chars();
    match chars.next() {
        Some(c) if c.is_ascii_lowercase() || c == '_' => {}
        _ => return false,
    }
    chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_' || c == '-')
}

// -------------------------------------------------------------------- pkg

const PKG_USAGE: &str = "usage: pkg <install|remove|update|upgrade|search|info|installed|outdated> [PACKAGE...] [-y] [--dry]\n  update   refresh package lists      upgrade   install pending upgrades\n  installed / outdated  list installed / upgradable packages";

fn unknown_action(verb: &str, action: &str, usage: &str) -> String {
    format!("{}: unknown action '{}'\n{}", verb, action, usage)
}

pub fn plan_pkg(args: &[String], env: &Env) -> Result<Vec<String>, String> {
    let p = parse_flags("pkg", args)?;
    let action = match p.words.first() {
        Some(a) => a.as_str(),
        None => return Err(PKG_USAGE.to_string()),
    };
    let pkgs: Vec<String> = p.words[1..].to_vec();
    for x in &pkgs {
        if !valid_pkg_name(x) {
            return Err(format!(
                "pkg: '{}' is not a valid package name or search term",
                x
            ));
        }
    }
    let needs_args = matches!(action, "install" | "remove" | "search" | "info");
    if needs_args && pkgs.is_empty() {
        return Err(format!("pkg {}: which package?\n{}", action, PKG_USAGE));
    }
    if !needs_args && !pkgs.is_empty() {
        return Err(format!("pkg {} takes no arguments", action));
    }
    let (mut argv, root) = pkg_argv(env, action, p.yes)?;
    argv.extend(pkgs);
    finish(argv, root, env, p.dry, "pkg")
}

/// The command for `action` without package arguments, and whether it needs root.
fn pkg_argv(env: &Env, action: &str, yes: bool) -> Result<(Vec<String>, bool), String> {
    let mutating = matches!(action, "install" | "remove" | "upgrade");
    match env.family {
        Family::Debian => {
            let (mut argv, root) = match action {
                "install" => (v(&["apt-get", "install"]), true),
                "remove" => (v(&["apt-get", "remove"]), true),
                "update" => (v(&["apt-get", "update"]), true),
                "upgrade" => (v(&["apt-get", "upgrade"]), true),
                "search" => (v(&["apt-cache", "search"]), false),
                "info" => (v(&["apt-cache", "show"]), false),
                "installed" => (v(&["dpkg-query", "-W", "-f", "${Package}\t${Version}\n"]), false),
                "outdated" => (v(&["apt", "list", "--upgradable"]), false),
                _ => return Err(unknown_action("pkg", action, PKG_USAGE)),
            };
            if yes && mutating {
                argv.push("-y".to_string());
            }
            Ok((argv, root))
        }
        Family::RedHat => {
            let tool = if env.has_dnf { "dnf" } else { "yum" };
            let (mut argv, root) = match action {
                "install" => (v(&[tool, "install"]), true),
                "remove" => (v(&[tool, "remove"]), true),
                "update" => (v(&[tool, "makecache"]), true),
                "upgrade" => (v(&[tool, "upgrade"]), true),
                "search" => (v(&[tool, "search"]), false),
                "info" => (v(&[tool, "info"]), false),
                "installed" => (
                    v(&["rpm", "-qa", "--qf", "%{NAME}\t%{VERSION}-%{RELEASE}\n"]),
                    false,
                ),
                "outdated" => (v(&[tool, "check-update"]), false),
                _ => return Err(unknown_action("pkg", action, PKG_USAGE)),
            };
            if yes && mutating {
                argv.push("-y".to_string());
            }
            Ok((argv, root))
        }
        Family::Arch => {
            let (mut argv, root) = match action {
                "install" => (v(&["pacman", "-S"]), true),
                "remove" => (v(&["pacman", "-R"]), true),
                "update" => (v(&["pacman", "-Sy"]), true),
                "upgrade" => (v(&["pacman", "-Syu"]), true),
                "search" => (v(&["pacman", "-Ss"]), false),
                "info" => (v(&["pacman", "-Si"]), false),
                "installed" => (v(&["pacman", "-Q"]), false),
                "outdated" => (v(&["pacman", "-Qu"]), false),
                _ => return Err(unknown_action("pkg", action, PKG_USAGE)),
            };
            if yes && mutating {
                argv.push("--noconfirm".to_string());
            }
            Ok((argv, root))
        }
        Family::Suse => {
            let (mut argv, root) = match action {
                "install" => (v(&["zypper", "install"]), true),
                "remove" => (v(&["zypper", "remove"]), true),
                "update" => (v(&["zypper", "refresh"]), true),
                "upgrade" => (v(&["zypper", "update"]), true),
                "search" => (v(&["zypper", "search"]), false),
                "info" => (v(&["zypper", "info"]), false),
                "installed" => (
                    v(&["rpm", "-qa", "--qf", "%{NAME}\t%{VERSION}-%{RELEASE}\n"]),
                    false,
                ),
                "outdated" => (v(&["zypper", "list-updates"]), false),
                _ => return Err(unknown_action("pkg", action, PKG_USAGE)),
            };
            if yes && mutating {
                // a global option: it must come before the sub-command
                argv.insert(1, "--non-interactive".to_string());
            }
            Ok((argv, root))
        }
        Family::Alpine => {
            let (argv, root) = match action {
                "install" => (v(&["apk", "add"]), true),
                "remove" => (v(&["apk", "del"]), true),
                "update" => (v(&["apk", "update"]), true),
                "upgrade" => (v(&["apk", "upgrade"]), true),
                "search" => (v(&["apk", "search"]), false),
                "info" => (v(&["apk", "info"]), false),
                "installed" => (v(&["apk", "info", "-v"]), false),
                "outdated" => (v(&["apk", "version", "-l", "<"]), false),
                _ => return Err(unknown_action("pkg", action, PKG_USAGE)),
            };
            Ok((argv, root))
        }
        Family::Unknown => Err(
            "pkg: unsupported distribution (see /etc/os-release; NYX_OS_RELEASE overrides the file)"
                .to_string(),
        ),
    }
}

// --------------------------------------------------------------------- fw

const FW_USAGE: &str = "usage: fw <status|allow|deny|remove|enable|disable|reload> [PORT[/tcp|udp] | SERVICE] [--yes] [--dry]\n  fw allow 443/tcp    fw allow ssh    fw allow 8000:8100/tcp\n  fw remove 443/tcp   removes the allow rule (add --deny to remove a deny rule)\n  fw enable needs --yes: enabling a firewall can lock you out of SSH";

#[derive(Debug, PartialEq)]
enum Spec {
    Port {
        from: u16,
        to: Option<u16>,
        proto: Option<String>,
    },
    Service(String),
}

fn parse_spec(s: &str) -> Result<Spec, String> {
    let (portpart, proto) = match s.split_once('/') {
        Some((a, b)) => (a, Some(b)),
        None => (s, None),
    };
    if let Some(pr) = proto {
        if pr != "tcp" && pr != "udp" {
            return Err(format!("fw: protocol must be tcp or udp, not '{}'", pr));
        }
    }
    let numeric = portpart
        .chars()
        .next()
        .map(|c| c.is_ascii_digit())
        .unwrap_or(false);
    if numeric {
        let (a, b) = match portpart.split_once(|c: char| c == ':' || c == '-') {
            Some((x, y)) => (x, Some(y)),
            None => (portpart, None),
        };
        let bad = || format!("fw: '{}' is not a valid port or port range", s);
        let from: u16 = a.parse().map_err(|_| bad())?;
        if from == 0 {
            return Err(bad());
        }
        let to = match b {
            Some(y) => {
                let t: u16 = y.parse().map_err(|_| bad())?;
                if t < from {
                    return Err(bad());
                }
                Some(t)
            }
            None => None,
        };
        Ok(Spec::Port {
            from,
            to,
            proto: proto.map(|p| p.to_string()),
        })
    } else {
        if proto.is_some() {
            return Err("fw: service names take no protocol".to_string());
        }
        let mut chars = portpart.chars();
        let ok = match chars.next() {
            Some(c) if c.is_ascii_lowercase() => {
                portpart.len() <= 32
                    && chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_' || c == '-')
            }
            _ => false,
        };
        if !ok {
            return Err(format!("fw: '{}' is not a valid port or service name", s));
        }
        Ok(Spec::Service(portpart.to_string()))
    }
}

fn ufw_spec(spec: &Spec) -> Result<String, String> {
    match spec {
        Spec::Service(n) => Ok(n.clone()),
        Spec::Port { from, to, proto } => {
            let ports = match to {
                Some(t) => format!("{}:{}", from, t),
                None => from.to_string(),
            };
            match proto {
                Some(p) => Ok(format!("{}/{}", ports, p)),
                None => {
                    if to.is_some() {
                        Err("fw: ufw needs a protocol for port ranges, e.g. 8000:8100/tcp".to_string())
                    } else {
                        Ok(ports)
                    }
                }
            }
        }
    }
}

pub fn plan_fw(args: &[String], env: &Env) -> Result<Vec<String>, String> {
    let p = parse_flags("fw", args)?;
    let action = match p.words.first() {
        Some(a) => a.as_str(),
        None => return Err(FW_USAGE.to_string()),
    };
    if !matches!(
        action,
        "status" | "list" | "allow" | "deny" | "remove" | "enable" | "disable" | "reload"
    ) {
        return Err(unknown_action("fw", action, FW_USAGE));
    }
    let needs_spec = matches!(action, "allow" | "deny" | "remove");
    if needs_spec {
        if p.words.len() != 2 {
            return Err(format!(
                "fw {}: which port or service? (e.g. fw {} 443/tcp)",
                action, action
            ));
        }
    } else if p.words.len() != 1 {
        return Err(format!("fw {} takes no arguments", action));
    }
    if action == "enable" && !p.yes {
        return Err(
            "fw enable: enabling a firewall can lock you out of SSH. Allow ssh first (fw allow ssh), then run: fw enable --yes"
                .to_string(),
        );
    }
    let backend = match env.fw_backends.first() {
        Some(b) => b.as_str(),
        None => {
            return Err("fw: no supported firewall found (ufw, firewalld or nft)".to_string());
        }
    };
    let spec = if needs_spec {
        Some(parse_spec(&p.words[1])?)
    } else {
        None
    };

    let argv: Vec<String> = match backend {
        "ufw" => match action {
            "status" | "list" => v(&["ufw", "status", "verbose"]),
            "allow" | "deny" => {
                let s = ufw_spec(spec.as_ref().unwrap_or(&Spec::Service(String::new())))?;
                vec!["ufw".to_string(), action.to_string(), s]
            }
            "remove" => {
                let s = ufw_spec(spec.as_ref().unwrap_or(&Spec::Service(String::new())))?;
                vec![
                    "ufw".to_string(),
                    "delete".to_string(),
                    if p.deny { "deny" } else { "allow" }.to_string(),
                    s,
                ]
            }
            "enable" => v(&["ufw", "--force", "enable"]),
            "disable" => v(&["ufw", "disable"]),
            _ => v(&["ufw", "reload"]),
        },
        "firewalld" => match action {
            "status" | "list" => v(&["firewall-cmd", "--list-all"]),
            "allow" | "deny" | "remove" => {
                let verb = if action == "allow" { "add" } else { "remove" };
                let (kind, value) = match spec.as_ref() {
                    Some(Spec::Service(n)) => ("service", n.clone()),
                    Some(Spec::Port { from, to, proto }) => {
                        let pr = match proto {
                            Some(p) => p.clone(),
                            None => {
                                return Err(
                                    "fw: firewalld needs a protocol, e.g. 443/tcp".to_string()
                                );
                            }
                        };
                        let ports = match to {
                            Some(t) => format!("{}-{}", from, t),
                            None => from.to_string(),
                        };
                        ("port", format!("{}/{}", ports, pr))
                    }
                    None => return Err("fw: missing port or service".to_string()),
                };
                // Inputs are validated above, so building one sh -c line is safe.
                vec![
                    "sh".to_string(),
                    "-c".to_string(),
                    format!(
                        "firewall-cmd --permanent --{}-{}={} && firewall-cmd --reload",
                        verb, kind, value
                    ),
                ]
            }
            "enable" => v(&["systemctl", "enable", "--now", "firewalld"]),
            "disable" => v(&["systemctl", "disable", "--now", "firewalld"]),
            _ => v(&["firewall-cmd", "--reload"]),
        },
        "nft" => match action {
            "status" | "list" => v(&["nft", "list", "ruleset"]),
            _ => {
                return Err(format!(
                    "fw {}: not supported for plain nftables; use ufw or firewalld, or edit /etc/nftables.conf and run: svc reload nftables",
                    action
                ));
            }
        },
        other => return Err(format!("fw: unknown firewall back end '{}'", other)),
    };
    finish(argv, true, env, p.dry, "fw")
}

// ------------------------------------------------------------------- user

const USER_USAGE: &str = "usage: user <list|show|add|del|lock|unlock|sudo|unsudo> [NAME] [--purge] [--dry]\n  user list [-a]     local accounts (same as: users)\n  user sudo NAME     grant admin rights (group sudo or wheel)\n  user del NAME      remove the account, keeping the home directory (--purge removes it)";

fn admin_group(family: Family) -> Option<&'static str> {
    match family {
        Family::Debian => Some("sudo"),
        Family::RedHat | Family::Arch | Family::Suse | Family::Alpine => Some("wheel"),
        Family::Unknown => None,
    }
}

pub fn plan_user(args: &[String], env: &Env) -> Result<Vec<String>, String> {
    let p = parse_flags("user", args)?;
    let action = match p.words.first() {
        Some(a) => a.as_str(),
        None => return Err(USER_USAGE.to_string()),
    };
    if action == "list" {
        let mut argv = vec!["users".to_string()];
        if p.all {
            argv.push("-a".to_string());
        }
        return Ok(argv);
    }
    if !matches!(action, "show" | "add" | "del" | "lock" | "unlock" | "sudo" | "unsudo") {
        return Err(unknown_action("user", action, USER_USAGE));
    }
    if p.words.len() != 2 {
        return Err(format!("user {}: which user?\n{}", action, USER_USAGE));
    }
    let name = p.words[1].as_str();
    if !valid_user_name(name) {
        return Err(format!("user: '{}' is not a valid account name", name));
    }
    if matches!(action, "del" | "lock" | "unsudo") && name == "root" {
        return Err(format!("user {}: refusing to touch root", action));
    }
    if matches!(action, "del" | "lock") && name == env.current_user {
        return Err(format!("user {}: refusing to do that to yourself ({})", action, name));
    }
    let group = admin_group(env.family);
    let alpine = env.family == Family::Alpine;
    let (argv, root): (Vec<String>, bool) = match action {
        "show" => (v(&["id", name]), false),
        "add" => {
            if alpine {
                (v(&["adduser", "-D", "-s", "/bin/ash", name]), true)
            } else {
                (v(&["useradd", "-m", "-s", "/bin/bash", name]), true)
            }
        }
        "del" => {
            if alpine {
                let mut a = v(&["deluser"]);
                if p.purge {
                    a.push("--remove-home".to_string());
                }
                a.push(name.to_string());
                (a, true)
            } else {
                let mut a = v(&["userdel"]);
                if p.purge {
                    a.push("-r".to_string());
                }
                a.push(name.to_string());
                (a, true)
            }
        }
        "lock" => {
            if alpine {
                (v(&["passwd", "-l", name]), true)
            } else {
                (v(&["usermod", "-L", name]), true)
            }
        }
        "unlock" => {
            if alpine {
                (v(&["passwd", "-u", name]), true)
            } else {
                (v(&["usermod", "-U", name]), true)
            }
        }
        "sudo" => match group {
            Some(g) => {
                if alpine {
                    (v(&["addgroup", name, g]), true)
                } else {
                    (v(&["usermod", "-aG", g, name]), true)
                }
            }
            None => return Err("user sudo: unsupported distribution".to_string()),
        },
        _ => match group {
            Some(g) => {
                if alpine {
                    (v(&["delgroup", name, g]), true)
                } else {
                    (v(&["gpasswd", "-d", name, g]), true)
                }
            }
            None => return Err("user unsudo: unsupported distribution".to_string()),
        },
    };
    finish(argv, root, env, p.dry, "user")
}

/// Entry point used by the executor's command rewriting.
pub fn rewrite(argv: &[String]) -> Option<Result<Vec<String>, String>> {
    match argv.first().map(|s| s.as_str()) {
        Some("pkg") => Some(plan_pkg(&argv[1..], &Env::detect())),
        Some("fw") => Some(plan_fw(&argv[1..], &Env::detect())),
        Some("user") => Some(plan_user(&argv[1..], &Env::detect())),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env(family: Family) -> Env {
        Env {
            family,
            has_dnf: true,
            root: true,
            has_sudo: true,
            fw_backends: vec!["ufw".to_string()],
            current_user: "alice".to_string(),
        }
    }

    fn a(x: &[&str]) -> Vec<String> {
        x.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn os_release_parsing_and_families() {
        let ubuntu = "NAME=\"Ubuntu\"\nID=ubuntu\nID_LIKE=debian\n";
        assert_eq!(family_from_os_release(ubuntu), Family::Debian);
        assert_eq!(family_from_os_release("ID=fedora\n"), Family::RedHat);
        assert_eq!(family_from_os_release("ID=rocky\nID_LIKE=\"rhel centos fedora\"\n"), Family::RedHat);
        assert_eq!(family_from_os_release("ID=arch\n"), Family::Arch);
        assert_eq!(
            family_from_os_release("ID=\"opensuse-leap\"\nID_LIKE=\"suse opensuse\"\n"),
            Family::Suse
        );
        assert_eq!(family_from_os_release("ID=alpine\n"), Family::Alpine);
        assert_eq!(family_from_os_release("ID=plan9\n"), Family::Unknown);
        assert_eq!(family_from_os_release("ID=somethingnew\nID_LIKE=ubuntu\n"), Family::Debian);
    }

    #[test]
    fn pkg_install_per_family() {
        assert_eq!(
            plan_pkg(&a(&["install", "nginx"]), &env(Family::Debian)).unwrap(),
            a(&["apt-get", "install", "nginx"])
        );
        assert_eq!(
            plan_pkg(&a(&["install", "-y", "nginx", "curl"]), &env(Family::Debian)).unwrap(),
            a(&["apt-get", "install", "-y", "nginx", "curl"])
        );
        assert_eq!(
            plan_pkg(&a(&["install", "nginx", "--yes"]), &env(Family::RedHat)).unwrap(),
            a(&["dnf", "install", "-y", "nginx"])
        );
        assert_eq!(
            plan_pkg(&a(&["install", "nginx", "-y"]), &env(Family::Arch)).unwrap(),
            a(&["pacman", "-S", "--noconfirm", "nginx"])
        );
        assert_eq!(
            plan_pkg(&a(&["install", "nginx", "-y"]), &env(Family::Suse)).unwrap(),
            a(&["zypper", "--non-interactive", "install", "nginx"])
        );
        assert_eq!(
            plan_pkg(&a(&["install", "nginx"]), &env(Family::Alpine)).unwrap(),
            a(&["apk", "add", "nginx"])
        );
    }

    #[test]
    fn pkg_other_actions() {
        let d = env(Family::Debian);
        assert_eq!(plan_pkg(&a(&["update"]), &d).unwrap(), a(&["apt-get", "update"]));
        assert_eq!(plan_pkg(&a(&["search", "web", "server"]), &d).unwrap(), a(&["apt-cache", "search", "web", "server"]));
        assert_eq!(plan_pkg(&a(&["outdated"]), &d).unwrap(), a(&["apt", "list", "--upgradable"]));
        let mut r = env(Family::RedHat);
        r.has_dnf = false;
        assert_eq!(plan_pkg(&a(&["upgrade"]), &r).unwrap(), a(&["yum", "upgrade"]));
        assert_eq!(plan_pkg(&a(&["remove", "nginx"]), &env(Family::Arch)).unwrap(), a(&["pacman", "-R", "nginx"]));
    }

    #[test]
    fn pkg_privilege_handling() {
        let mut e = env(Family::Debian);
        e.root = false;
        assert_eq!(
            plan_pkg(&a(&["install", "nginx"]), &e).unwrap(),
            a(&["sudo", "apt-get", "install", "nginx"])
        );
        // read-only actions never need sudo
        assert_eq!(plan_pkg(&a(&["search", "nginx"]), &e).unwrap(), a(&["apt-cache", "search", "nginx"]));
        e.has_sudo = false;
        assert!(plan_pkg(&a(&["install", "nginx"]), &e).is_err());
        assert!(plan_pkg(&a(&["search", "nginx"]), &e).is_ok());
    }

    #[test]
    fn pkg_dry_run_prints_the_plan() {
        let p = plan_pkg(&a(&["install", "nginx", "--dry"]), &env(Family::Debian)).unwrap();
        assert_eq!(p[0], "printf");
        assert_eq!(p[2], "would run: apt-get install nginx");
    }

    #[test]
    fn pkg_rejects_bad_input() {
        let d = env(Family::Debian);
        assert!(plan_pkg(&[], &d).is_err());
        assert!(plan_pkg(&a(&["install"]), &d).is_err());
        assert!(plan_pkg(&a(&["bogus"]), &d).is_err());
        assert!(plan_pkg(&a(&["install", "bad;name"]), &d).is_err());
        assert!(plan_pkg(&a(&["install", "--allow-unauthenticated", "x"]), &d).is_err());
        assert!(plan_pkg(&a(&["update", "extra"]), &d).is_err());
        assert!(plan_pkg(&a(&["install", "nginx"]), &env(Family::Unknown)).is_err());
    }

    #[test]
    fn port_specs() {
        assert_eq!(
            parse_spec("443/tcp").unwrap(),
            Spec::Port { from: 443, to: None, proto: Some("tcp".to_string()) }
        );
        assert_eq!(
            parse_spec("8000:8100/udp").unwrap(),
            Spec::Port { from: 8000, to: Some(8100), proto: Some("udp".to_string()) }
        );
        assert_eq!(parse_spec("ssh").unwrap(), Spec::Service("ssh".to_string()));
        assert!(parse_spec("0").is_err());
        assert!(parse_spec("99999").is_err());
        assert!(parse_spec("100:50").is_err());
        assert!(parse_spec("443/icmp").is_err());
        assert!(parse_spec("ssh/tcp").is_err());
        assert!(parse_spec("x;rm").is_err());
        assert!(parse_spec("Ssh").is_err());
    }

    #[test]
    fn fw_ufw() {
        let e = env(Family::Debian);
        assert_eq!(plan_fw(&a(&["status"]), &e).unwrap(), a(&["ufw", "status", "verbose"]));
        assert_eq!(plan_fw(&a(&["allow", "443/tcp"]), &e).unwrap(), a(&["ufw", "allow", "443/tcp"]));
        assert_eq!(plan_fw(&a(&["deny", "8000:8100/tcp"]), &e).unwrap(), a(&["ufw", "deny", "8000:8100/tcp"]));
        assert_eq!(plan_fw(&a(&["allow", "ssh"]), &e).unwrap(), a(&["ufw", "allow", "ssh"]));
        assert!(plan_fw(&a(&["allow", "8000:8100"]), &e).is_err());
    }

    #[test]
    fn fw_enable_needs_confirmation() {
        let e = env(Family::Debian);
        assert!(plan_fw(&a(&["enable"]), &e).is_err());
        assert_eq!(plan_fw(&a(&["enable", "--yes"]), &e).unwrap(), a(&["ufw", "--force", "enable"]));
    }

    #[test]
    fn fw_firewalld_and_nft() {
        let mut e = env(Family::RedHat);
        e.fw_backends = vec!["firewalld".to_string()];
        let p = plan_fw(&a(&["allow", "443/tcp"]), &e).unwrap();
        assert_eq!(p[0], "sh");
        assert!(p[2].contains("--permanent --add-port=443/tcp"));
        assert!(p[2].ends_with("firewall-cmd --reload"));
        let p = plan_fw(&a(&["deny", "ssh"]), &e).unwrap();
        assert!(p[2].contains("--remove-service=ssh"));
        assert!(plan_fw(&a(&["allow", "443"]), &e).is_err());
        e.fw_backends = vec!["nft".to_string()];
        assert_eq!(plan_fw(&a(&["status"]), &e).unwrap(), a(&["nft", "list", "ruleset"]));
        assert!(plan_fw(&a(&["allow", "22/tcp"]), &e).is_err());
        e.fw_backends = vec![];
        assert!(plan_fw(&a(&["status"]), &e).is_err());
    }

    #[test]
    fn fw_remove_deletes_the_rule() {
        let e = env(Family::Debian);
        assert_eq!(
            plan_fw(&a(&["remove", "443/tcp"]), &e).unwrap(),
            a(&["ufw", "delete", "allow", "443/tcp"])
        );
        assert_eq!(
            plan_fw(&a(&["remove", "22/tcp", "--deny"]), &e).unwrap(),
            a(&["ufw", "delete", "deny", "22/tcp"])
        );
        let mut f = env(Family::RedHat);
        f.fw_backends = vec!["firewalld".to_string()];
        let p = plan_fw(&a(&["remove", "443/tcp"]), &f).unwrap();
        assert!(p[2].contains("--remove-port=443/tcp"));
        let mut n = env(Family::Debian);
        n.fw_backends = vec!["nft".to_string()];
        assert!(plan_fw(&a(&["remove", "22/tcp"]), &n).is_err());
        assert!(plan_fw(&a(&["remove"]), &e).is_err());
    }

    #[test]
    fn fw_adds_sudo_when_needed() {
        let mut e = env(Family::Debian);
        e.root = false;
        assert_eq!(
            plan_fw(&a(&["status"]), &e).unwrap(),
            a(&["sudo", "ufw", "status", "verbose"])
        );
    }

    #[test]
    fn user_actions() {
        let d = env(Family::Debian);
        assert_eq!(plan_user(&a(&["add", "bob"]), &d).unwrap(), a(&["useradd", "-m", "-s", "/bin/bash", "bob"]));
        assert_eq!(plan_user(&a(&["del", "bob"]), &d).unwrap(), a(&["userdel", "bob"]));
        assert_eq!(plan_user(&a(&["del", "bob", "--purge"]), &d).unwrap(), a(&["userdel", "-r", "bob"]));
        assert_eq!(plan_user(&a(&["lock", "bob"]), &d).unwrap(), a(&["usermod", "-L", "bob"]));
        assert_eq!(plan_user(&a(&["unlock", "bob"]), &d).unwrap(), a(&["usermod", "-U", "bob"]));
        assert_eq!(plan_user(&a(&["sudo", "bob"]), &d).unwrap(), a(&["usermod", "-aG", "sudo", "bob"]));
        assert_eq!(plan_user(&a(&["unsudo", "bob"]), &d).unwrap(), a(&["gpasswd", "-d", "bob", "sudo"]));
        assert_eq!(plan_user(&a(&["show", "bob"]), &d).unwrap(), a(&["id", "bob"]));
        assert_eq!(
            plan_user(&a(&["sudo", "bob"]), &env(Family::RedHat)).unwrap(),
            a(&["usermod", "-aG", "wheel", "bob"])
        );
    }

    #[test]
    fn user_alpine_uses_busybox_tools() {
        let e = env(Family::Alpine);
        assert_eq!(plan_user(&a(&["add", "bob"]), &e).unwrap(), a(&["adduser", "-D", "-s", "/bin/ash", "bob"]));
        assert_eq!(plan_user(&a(&["sudo", "bob"]), &e).unwrap(), a(&["addgroup", "bob", "wheel"]));
        assert_eq!(plan_user(&a(&["del", "bob", "--purge"]), &e).unwrap(), a(&["deluser", "--remove-home", "bob"]));
    }

    #[test]
    fn user_list_maps_to_the_users_table() {
        let d = env(Family::Debian);
        assert_eq!(plan_user(&a(&["list"]), &d).unwrap(), a(&["users"]));
        assert_eq!(plan_user(&a(&["list", "-a"]), &d).unwrap(), a(&["users", "-a"]));
    }

    #[test]
    fn user_safety_rules() {
        let d = env(Family::Debian);
        assert!(plan_user(&a(&["del", "root"]), &d).is_err());
        assert!(plan_user(&a(&["lock", "root"]), &d).is_err());
        assert!(plan_user(&a(&["del", "alice"]), &d).is_err()); // yourself
        assert!(plan_user(&a(&["add", "Bad Name"]), &d).is_err());
        assert!(plan_user(&a(&["add", "x;y"]), &d).is_err());
        assert!(plan_user(&a(&["add"]), &d).is_err());
        assert!(plan_user(&a(&["bogus", "bob"]), &d).is_err());
    }

    #[test]
    fn user_dry_run() {
        let p = plan_user(&a(&["add", "bob", "--dry"]), &env(Family::Debian)).unwrap();
        assert_eq!(p[2], "would run: useradd -m -s /bin/bash bob");
    }
}
