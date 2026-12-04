//! `why UNIT`: everything you would look at to find out why a service is
//! misbehaving, in one place: systemd state, the listening ports that belong
//! to it, a config test for well-known daemons, the recent log lines, and a
//! short list of findings.
//!
//! Hooks used by the tests: NYX_CGROUP_ROOT (default /sys/fs/cgroup).

use std::collections::{HashMap, HashSet};
use std::fs;

use crate::health::{run_capture, run_capture_all};
use crate::shell::Shell;
use crate::sysutil;
use crate::value::{paint, to_json, Column, Table, Value};

#[derive(Clone, Debug)]
pub struct ConfigResult {
    pub command: String,
    pub ok: bool,
    pub output: String,
}

#[derive(Clone, Debug, Default)]
pub struct Why {
    pub unit: String,
    pub description: String,
    pub load_state: String,
    pub active: String,
    pub sub: String,
    pub pid: i64,
    pub restarts: i64,
    pub result: String,
    pub exit_status: i64,
    /// (proto, listening on, exposure, process)
    pub ports: Vec<(String, String, String, String)>,
    pub logs: Vec<String>,
    pub config: Option<ConfigResult>,
}

pub fn unit_name(u: &str) -> String {
    if u.contains('.') {
        u.to_string()
    } else {
        format!("{}.service", u)
    }
}

/// `key=value` lines of `systemctl show`.
pub fn parse_show(text: &str) -> HashMap<String, String> {
    let mut m = HashMap::new();
    for l in text.lines() {
        if let Some((k, v)) = l.split_once('=') {
            m.insert(k.trim().to_string(), v.trim().to_string());
        }
    }
    m
}

/// The command that checks the configuration of well-known daemons.
pub fn config_test(unit: &str) -> Option<Vec<String>> {
    let base = unit.trim_end_matches(".service");
    let a: &[&str] = match base {
        "nginx" => &["nginx", "-t"],
        "sshd" | "ssh" => &["sshd", "-t"],
        "apache2" => &["apache2ctl", "configtest"],
        "httpd" => &["apachectl", "configtest"],
        "haproxy" => &["haproxy", "-c", "-f", "/etc/haproxy/haproxy.cfg"],
        "named" | "bind9" => &["named-checkconf"],
        "postfix" => &["postfix", "check"],
        "dnsmasq" => &["dnsmasq", "--test"],
        "rsyslog" => &["rsyslogd", "-N1"],
        "unbound" => &["unbound-checkconf"],
        "squid" => &["squid", "-k", "parse"],
        "fail2ban" => &["fail2ban-client", "-t"],
        "caddy" => &["caddy", "validate", "--config", "/etc/caddy/Caddyfile"],
        x if x.starts_with("php") && x.ends_with("fpm") => &["php-fpm", "-t"],
        _ => return None,
    };
    Some(a.iter().map(|x| x.to_string()).collect())
}

fn cgroup_pids(cg: &str) -> Vec<i64> {
    if cg.is_empty() {
        return Vec::new();
    }
    let root = std::env::var("NYX_CGROUP_ROOT").unwrap_or_else(|_| "/sys/fs/cgroup".to_string());
    let candidates = [
        format!("{}{}/cgroup.procs", root, cg),
        format!("{}/systemd{}/cgroup.procs", root, cg),
    ];
    for c in candidates.iter() {
        if let Ok(t) = fs::read_to_string(c) {
            return t.lines().filter_map(|l| l.trim().parse::<i64>().ok()).collect();
        }
    }
    Vec::new()
}

fn prop_i64(m: &HashMap<String, String>, k: &str) -> i64 {
    m.get(k).and_then(|v| v.parse::<i64>().ok()).unwrap_or(0)
}

fn prop_str(m: &HashMap<String, String>, k: &str) -> String {
    m.get(k).cloned().unwrap_or_default()
}

/// The short list of conclusions drawn from the gathered facts.
pub fn findings(w: &Why) -> Vec<String> {
    let mut f: Vec<String> = Vec::new();
    if w.load_state == "not-found" {
        f.push("unit file not found".to_string());
        return f;
    }
    if w.active == "failed" {
        let mut s = format!("service FAILED (result: {}", w.result);
        if w.exit_status != 0 {
            s.push_str(&format!(", exit status {}", w.exit_status));
        }
        s.push(')');
        f.push(s);
    }
    if w.active == "activating" && w.sub == "auto-restart" {
        f.push("crash loop: the service keeps restarting".to_string());
    }
    if w.restarts >= 3 {
        f.push(format!("restarted {} times since it was started", w.restarts));
    }
    if let Some(c) = &w.config {
        if !c.ok {
            f.push(format!(
                "config test FAILED ({}): fix it before restarting",
                c.command
            ));
        }
    }
    if f.is_empty() {
        f.push("no problems found".to_string());
    }
    f
}

pub fn render_text(w: &Why, color: bool) -> String {
    let mut o = String::new();
    let head = if w.description.is_empty() {
        w.unit.clone()
    } else {
        format!("{} - {}", w.unit, w.description)
    };
    o.push_str(&paint(color, "1;37", &head));
    o.push('\n');

    let state_code = match w.active.as_str() {
        "active" => "1;32",
        "failed" => "1;31",
        _ => "1;33",
    };
    let mut state = format!("{} ({})", w.active, w.sub);
    if w.pid > 0 {
        state.push_str(&format!("   pid {}", w.pid));
    }
    state.push_str(&format!("   restarts {}", w.restarts));
    o.push_str(&format!(
        "  {}  {}\n",
        paint(color, "1;36", "State "),
        paint(color, state_code, &state)
    ));

    if w.ports.is_empty() {
        o.push_str(&format!("  {}  none\n", paint(color, "1;36", "Ports ")));
    } else {
        for (i, (proto, on, exposure, _)) in w.ports.iter().enumerate() {
            let label = if i == 0 { "Ports " } else { "      " };
            o.push_str(&format!(
                "  {}  {:<5} {:<24} {}\n",
                paint(color, "1;36", label),
                proto,
                on,
                exposure
            ));
        }
    }

    match &w.config {
        None => o.push_str(&format!(
            "  {}  no config test known for this unit\n",
            paint(color, "1;36", "Config")
        )),
        Some(c) => {
            let verdict = if c.ok {
                paint(color, "1;32", "OK")
            } else {
                paint(color, "1;31", "FAILED")
            };
            o.push_str(&format!(
                "  {}  {} ({})\n",
                paint(color, "1;36", "Config"),
                verdict,
                c.command
            ));
            if !c.ok {
                for l in c.output.lines().take(8) {
                    o.push_str(&format!("          {}\n", l));
                }
            }
        }
    }

    o.push('\n');
    o.push_str(&paint(color, "1;36", "Findings"));
    o.push('\n');
    for f in findings(w) {
        o.push_str(&format!("  - {}\n", f));
    }

    o.push('\n');
    o.push_str(&paint(
        color,
        "1;36",
        &format!("Recent log lines ({})", w.logs.len()),
    ));
    o.push('\n');
    if w.logs.is_empty() {
        o.push_str("  (none)\n");
    }
    for l in &w.logs {
        o.push_str(&format!("  {}\n", l));
    }
    o
}

pub fn to_value(w: &Why) -> Value {
    let mut ports = Table::new(vec![
        Column::plain("proto"),
        Column::plain("listening_on"),
        Column::status("exposure"),
        Column::plain("process"),
    ]);
    for (a, b, c, d) in &w.ports {
        ports.rows.push(vec![
            Value::Str(a.clone()),
            Value::Str(b.clone()),
            Value::Str(c.clone()),
            Value::Str(d.clone()),
        ]);
    }
    let config = match &w.config {
        None => Value::Null,
        Some(c) => Value::Record(vec![
            ("command".to_string(), Value::Str(c.command.clone())),
            ("ok".to_string(), Value::Bool(c.ok)),
            ("output".to_string(), Value::Str(c.output.clone())),
        ]),
    };
    Value::Record(vec![
        ("unit".to_string(), Value::Str(w.unit.clone())),
        ("description".to_string(), Value::Str(w.description.clone())),
        ("active".to_string(), Value::Str(w.active.clone())),
        ("sub".to_string(), Value::Str(w.sub.clone())),
        ("pid".to_string(), Value::Int(w.pid)),
        ("restarts".to_string(), Value::Int(w.restarts)),
        ("result".to_string(), Value::Str(w.result.clone())),
        ("exit_status".to_string(), Value::Int(w.exit_status)),
        ("ports".to_string(), Value::Table(ports)),
        (
            "logs".to_string(),
            Value::List(w.logs.iter().map(|l| Value::Str(l.clone())).collect()),
        ),
        ("config".to_string(), config),
        (
            "findings".to_string(),
            Value::List(findings(w).into_iter().map(Value::Str).collect()),
        ),
    ])
}

const WHY_USAGE: &str = "usage: why UNIT [-n LOG_LINES] [--json]";

pub fn why(sh: &mut Shell, args: &[String]) -> Result<Value, i32> {
    let mut unit: Option<String> = None;
    let mut nlogs: usize = 15;
    let mut json = false;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "-n" => {
                i += 1;
                match args.get(i).and_then(|x| x.parse::<usize>().ok()) {
                    Some(n) => nlogs = n,
                    None => {
                        eprintln!("why: -n needs a number\n{}", WHY_USAGE);
                        return Err(2);
                    }
                }
            }
            "--json" => json = true,
            "-h" | "--help" => return Ok(Value::Str(WHY_USAGE.to_string())),
            other => {
                if other.starts_with('-') || unit.is_some() {
                    eprintln!("why: unexpected argument '{}'\n{}", other, WHY_USAGE);
                    return Err(2);
                }
                unit = Some(other.to_string());
            }
        }
        i += 1;
    }
    let unit = match unit {
        Some(u) => unit_name(&u),
        None => {
            eprintln!("{}", WHY_USAGE);
            return Err(2);
        }
    };

    let show_args: Vec<String> = [
        "systemctl",
        "show",
        unit.as_str(),
        "--no-pager",
        "-p",
        "Id",
        "-p",
        "Description",
        "-p",
        "LoadState",
        "-p",
        "ActiveState",
        "-p",
        "SubState",
        "-p",
        "MainPID",
        "-p",
        "NRestarts",
        "-p",
        "Result",
        "-p",
        "ExecMainStatus",
        "-p",
        "ControlGroup",
    ]
    .iter()
    .map(|x| x.to_string())
    .collect();
    let props = match run_capture(&show_args) {
        Some((0, out)) => parse_show(&out),
        _ => {
            eprintln!("why: cannot query systemd (is systemctl available and is systemd running?)");
            return Err(1);
        }
    };

    let mut w = Why {
        unit: unit.clone(),
        description: prop_str(&props, "Description"),
        load_state: prop_str(&props, "LoadState"),
        active: prop_str(&props, "ActiveState"),
        sub: prop_str(&props, "SubState"),
        pid: prop_i64(&props, "MainPID"),
        restarts: prop_i64(&props, "NRestarts"),
        result: prop_str(&props, "Result"),
        exit_status: prop_i64(&props, "ExecMainStatus"),
        ..Default::default()
    };
    if w.load_state == "not-found" {
        eprintln!("why: unit '{}' not found", unit);
        return Err(1);
    }

    // log lines
    let log_args: Vec<String> = vec![
        "journalctl".to_string(),
        "-u".to_string(),
        unit.clone(),
        "-n".to_string(),
        nlogs.to_string(),
        "--no-pager".to_string(),
        "-q".to_string(),
    ];
    if let Some((_, out)) = run_capture(&log_args) {
        w.logs = out.lines().map(|l| l.to_string()).collect();
    }

    // listening ports that belong to this unit
    let mut pids: HashSet<i64> = HashSet::new();
    if w.pid > 0 {
        pids.insert(w.pid);
    }
    for p in cgroup_pids(&prop_str(&props, "ControlGroup")) {
        pids.insert(p);
    }
    if !pids.is_empty() {
        if let Ok(Value::Table(t)) = crate::admin::net_listen() {
            let ip = t.col_index("pid");
            let il = t.col_index("listening_on");
            let ipr = t.col_index("proto");
            let ie = t.col_index("exposure");
            let inm = t.col_index("process");
            if let (Some(ip), Some(il), Some(ipr), Some(ie), Some(inm)) = (ip, il, ipr, ie, inm) {
                for r in &t.rows {
                    if let Value::Int(pid) = &r[ip] {
                        if pids.contains(pid) {
                            w.ports.push((
                                crate::value::display(&r[ipr]),
                                crate::value::display(&r[il]),
                                crate::value::display(&r[ie]),
                                crate::value::display(&r[inm]),
                            ));
                        }
                    }
                }
            }
        }
    }

    // config test
    if let Some(argv) = config_test(&unit) {
        if let Some((code, out)) = run_capture_all(&argv) {
            w.config = Some(ConfigResult {
                command: argv.join(" "),
                ok: code == 0,
                output: out.trim().to_string(),
            });
        }
    }

    if json {
        return Ok(Value::Str(to_json(&to_value(&w), true)));
    }
    let color = sh.stage_last && sysutil::isatty(1) && std::env::var_os("NO_COLOR").is_none();
    Ok(Value::Str(render_text(&w, color)))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn base() -> Why {
        Why {
            unit: "nginx.service".to_string(),
            active: "active".to_string(),
            sub: "running".to_string(),
            load_state: "loaded".to_string(),
            pid: 100,
            ..Default::default()
        }
    }

    #[test]
    fn unit_names() {
        assert_eq!(unit_name("nginx"), "nginx.service");
        assert_eq!(unit_name("cron.timer"), "cron.timer");
    }

    #[test]
    fn show_output_parsing() {
        let m = parse_show("ActiveState=active\nMainPID=42\nDescription=A web server\nEmpty=\n");
        assert_eq!(m["ActiveState"], "active");
        assert_eq!(prop_i64(&m, "MainPID"), 42);
        assert_eq!(prop_str(&m, "Description"), "A web server");
        assert_eq!(prop_i64(&m, "Missing"), 0);
    }

    #[test]
    fn config_tests_for_known_daemons() {
        assert_eq!(config_test("nginx.service").unwrap(), vec!["nginx".to_string(), "-t".to_string()]);
        assert_eq!(config_test("ssh").unwrap()[0], "sshd");
        assert_eq!(config_test("php8.2-fpm").unwrap()[0], "php-fpm");
        assert!(config_test("cron").is_none());
    }

    #[test]
    fn findings_for_a_healthy_service() {
        assert_eq!(findings(&base()), vec!["no problems found".to_string()]);
    }

    #[test]
    fn findings_for_a_failed_service() {
        let mut w = base();
        w.active = "failed".to_string();
        w.result = "exit-code".to_string();
        w.exit_status = 1;
        let f = findings(&w);
        assert!(f[0].contains("FAILED"));
        assert!(f[0].contains("exit status 1"));
    }

    #[test]
    fn findings_for_a_crash_loop_and_bad_config() {
        let mut w = base();
        w.active = "activating".to_string();
        w.sub = "auto-restart".to_string();
        w.restarts = 7;
        w.config = Some(ConfigResult {
            command: "nginx -t".to_string(),
            ok: false,
            output: "emerg".to_string(),
        });
        let f = findings(&w);
        assert!(f.iter().any(|x| x.contains("crash loop")));
        assert!(f.iter().any(|x| x.contains("restarted 7 times")));
        assert!(f.iter().any(|x| x.contains("config test FAILED")));
    }

    #[test]
    fn missing_unit() {
        let mut w = base();
        w.load_state = "not-found".to_string();
        assert_eq!(findings(&w), vec!["unit file not found".to_string()]);
    }

    #[test]
    fn text_rendering_has_no_escapes_when_plain() {
        let mut w = base();
        w.logs = vec!["line one".to_string()];
        w.ports = vec![(
            "tcp".to_string(),
            "0.0.0.0:80".to_string(),
            "all interfaces".to_string(),
            "nginx".to_string(),
        )];
        let t = render_text(&w, false);
        assert!(!t.contains('\x1b'));
        assert!(t.contains("nginx.service"));
        assert!(t.contains("0.0.0.0:80"));
        assert!(t.contains("Findings"));
        assert!(t.contains("line one"));
    }

    #[test]
    fn value_form_is_structured() {
        let mut w = base();
        w.ports = vec![("tcp".into(), "127.0.0.1:80".into(), "local only".into(), "nginx".into())];
        match to_value(&w) {
            Value::Record(f) => {
                assert!(f.iter().any(|(k, _)| k == "ports"));
                assert!(f.iter().any(|(k, _)| k == "findings"));
            }
            _ => panic!("expected a record"),
        }
    }
}
