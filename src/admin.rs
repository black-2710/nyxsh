//! Linux administration commands.
//!
//! Structured sources (return typed values, read /proc, /sys and /etc
//! directly, no external tools):
//!   sysinfo, disk, procs, net, ports, users
//! Command rewrites that expand into real external commands (so they work in
//! pipelines and under job control):
//!   svc  -> systemctl,  logs -> journalctl

use std::cmp::Ordering;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::ffi::{CStr, CString};
use std::fs;
use std::net::{Ipv4Addr, Ipv6Addr};
use std::os::unix::fs::MetadataExt;
use std::thread;
use std::time::{Duration, Instant};

use crate::shell::Shell;
use crate::sysutil;
use crate::value::{Column, Table, Value};

pub type SourceFn = fn(&mut Shell, &[String]) -> Result<Value, i32>;

pub fn lookup_source(name: &str) -> Option<SourceFn> {
    let f: SourceFn = match name {
        "sysinfo" => sysinfo,
        "disk" => disk,
        "procs" => procs,
        "net" => net,
        "ports" => ports,
        "users" => users,
        "health" => crate::health::health,
        "why" => crate::why::why,
        "findbig" => crate::tools::findbig,
        "watch" => crate::tools::watch,
        "changes" => crate::changes::changes,
        "undo" => crate::changes::undo,
        "edit" => crate::edit::edit,
        "policy" => crate::policy::policy,
        "history" => crate::history::history,
        "runbook" => crate::history::runbook,
        _ => return None,
    };
    Some(f)
}

fn read_trim(path: &str) -> String {
    fs::read_to_string(path)
        .map(|s| s.trim().to_string())
        .unwrap_or_default()
}

fn meminfo() -> HashMap<String, u64> {
    let mut m = HashMap::new();
    if let Ok(s) = fs::read_to_string("/proc/meminfo") {
        for l in s.lines() {
            if let Some((k, v)) = l.split_once(':') {
                let n = v
                    .split_whitespace()
                    .next()
                    .and_then(|x| x.parse::<u64>().ok())
                    .unwrap_or(0);
                m.insert(k.trim().to_string(), n);
            }
        }
    }
    m
}

fn os_pretty_name() -> String {
    if let Ok(s) = fs::read_to_string("/etc/os-release") {
        for l in s.lines() {
            if let Some(v) = l.strip_prefix("PRETTY_NAME=") {
                return v.trim_matches('"').to_string();
            }
        }
    }
    "Linux".to_string()
}

fn s(x: &str) -> String {
    x.to_string()
}

// ------------------------------------------------------------------ sysinfo

pub fn sysinfo(_sh: &mut Shell, _args: &[String]) -> Result<Value, i32> {
    let uptime_s: f64 = read_trim("/proc/uptime")
        .split_whitespace()
        .next()
        .and_then(|x| x.parse().ok())
        .unwrap_or(0.0);
    let load = read_trim("/proc/loadavg");
    let lf: Vec<f64> = load
        .split_whitespace()
        .take(3)
        .map(|x| x.parse::<f64>().unwrap_or(0.0))
        .collect();
    let cpuinfo = fs::read_to_string("/proc/cpuinfo").unwrap_or_default();
    let ncpu = cpuinfo
        .lines()
        .filter(|l| l.starts_with("processor"))
        .count()
        .max(1);
    let model = cpuinfo
        .lines()
        .find(|l| l.starts_with("model name"))
        .and_then(|l| l.split(':').nth(1))
        .map(|x| x.trim().to_string())
        .unwrap_or_else(|| "unknown".to_string());

    let mi = meminfo();
    let total = mi.get("MemTotal").copied().unwrap_or(0) * 1024;
    let avail = mi.get("MemAvailable").copied().unwrap_or(0) * 1024;
    let used = total.saturating_sub(avail);
    let stotal = mi.get("SwapTotal").copied().unwrap_or(0) * 1024;
    let sfree = mi.get("SwapFree").copied().unwrap_or(0) * 1024;
    let sused = stotal.saturating_sub(sfree);

    let usage = |used: u64, total: u64| -> Value {
        let pct = if total > 0 {
            used as f64 * 100.0 / total as f64
        } else {
            0.0
        };
        Value::Record(vec![
            (s("used"), Value::Size(used)),
            (s("total"), Value::Size(total)),
            (s("percent"), Value::Float(pct)),
        ])
    };

    Ok(Value::Record(vec![
        (s("host"), Value::Str(sysutil::hostname())),
        (s("os"), Value::Str(os_pretty_name())),
        (s("kernel"), Value::Str(read_trim("/proc/sys/kernel/osrelease"))),
        (s("uptime"), Value::Duration(uptime_s)),
        (s("cpu"), Value::Str(model)),
        (s("threads"), Value::Int(ncpu as i64)),
        (
            s("load"),
            Value::List(lf.iter().map(|x| Value::Float(*x)).collect()),
        ),
        (s("memory"), usage(used, total)),
        (s("swap"), usage(sused, stotal)),
    ]))
}

// --------------------------------------------------------------------- disk

pub struct DiskRow {
    pub dev: String,
    pub fstype: String,
    pub mount: String,
    pub total: u64,
    pub used: u64,
    pub avail: u64,
    pub pct: f64,
    pub ipct: f64,
}

/// Mounted filesystems with usage (pseudo filesystems are skipped unless `all`).
pub fn disk_rows(all: bool) -> Vec<DiskRow> {
    let mounts = fs::read_to_string("/proc/self/mounts")
        .or_else(|_| fs::read_to_string("/proc/mounts"))
        .unwrap_or_default();
    let skip_types = [
        "proc", "sysfs", "devpts", "securityfs", "cgroup", "cgroup2", "pstore", "debugfs",
        "tracefs", "configfs", "fusectl", "mqueue", "hugetlbfs", "bpf", "autofs", "binfmt_misc",
        "efivarfs", "nsfs", "ramfs", "rpc_pipefs", "squashfs", "overlay", "devtmpfs",
    ];

    let mut rows: Vec<DiskRow> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    for line in mounts.lines() {
        let f: Vec<&str> = line.split_whitespace().collect();
        if f.len() < 3 {
            continue;
        }
        let dev = f[0];
        let mount = f[1].replace("\\040", " ");
        let fstype = f[2];
        if !all && skip_types.contains(&fstype) {
            continue;
        }
        if !all && fstype == "tmpfs" && mount != "/tmp" && mount != "/dev/shm" {
            continue;
        }
        if !all && dev.starts_with('/') && !seen.insert(dev.to_string()) {
            continue;
        }
        let cpath = match CString::new(mount.clone()) {
            Ok(p) => p,
            Err(_) => continue,
        };
        let mut sv: libc::statvfs = unsafe { std::mem::zeroed() };
        if unsafe { libc::statvfs(cpath.as_ptr(), &mut sv) } != 0 {
            continue;
        }
        let frsize = sv.f_frsize as u64;
        let total = sv.f_blocks as u64 * frsize;
        if total == 0 && !all {
            continue;
        }
        let free = sv.f_bfree as u64 * frsize;
        let avail = sv.f_bavail as u64 * frsize;
        let used = total.saturating_sub(free);
        let pct = if used + avail > 0 {
            used as f64 * 100.0 / (used + avail) as f64
        } else {
            0.0
        };
        let files = sv.f_files as u64;
        let ffree = sv.f_ffree as u64;
        let ipct = if files > 0 {
            files.saturating_sub(ffree) as f64 * 100.0 / files as f64
        } else {
            0.0
        };
        rows.push(DiskRow {
            dev: dev.to_string(),
            fstype: fstype.to_string(),
            mount,
            total,
            used,
            avail,
            pct,
            ipct,
        });
    }
    rows.sort_by(|a, b| a.mount.cmp(&b.mount));
    rows
}

pub fn disk(_sh: &mut Shell, args: &[String]) -> Result<Value, i32> {
    let all = args.iter().any(|a| a == "-a" || a == "--all");
    let rows = disk_rows(all);
    let mut t = Table::new(vec![
        Column::plain("filesystem"),
        Column::plain("type"),
        Column::plain("size"),
        Column::plain("used"),
        Column::plain("avail"),
        Column::heat("use", 75.0, 90.0, true),
        Column::heat("iuse", 75.0, 90.0, false),
        Column::plain("mounted_on"),
    ]);
    let mut worst = 0.0f64;
    for r in rows {
        if r.pct > worst {
            worst = r.pct;
        }
        t.rows.push(vec![
            Value::Str(r.dev),
            Value::Str(r.fstype),
            Value::Size(r.total),
            Value::Size(r.used),
            Value::Size(r.avail),
            Value::Float(r.pct),
            Value::Float(r.ipct),
            Value::Str(r.mount),
        ]);
    }
    if worst >= 90.0 {
        t.notes
            .push("! at least one filesystem is over 90% full".to_string());
    }
    Ok(Value::Table(t))
}

// -------------------------------------------------------------------- procs

struct Pr {
    pid: i32,
    ppid: i32,
    name: String,
    state: char,
    uid: u32,
    ticks: u64,
    rss: u64,
    threads: u32,
    cmdline: String,
}

fn read_proc(pid: i32, page: u64) -> Option<Pr> {
    let base = format!("/proc/{}", pid);
    let stat = fs::read_to_string(format!("{}/stat", base)).ok()?;
    let l = stat.find('(')?;
    let r = stat.rfind(')')?;
    if r <= l || r + 2 > stat.len() {
        return None;
    }
    let name = stat[l + 1..r].to_string();
    let rest: Vec<&str> = stat[r + 2..].split_whitespace().collect();
    if rest.len() < 18 {
        return None;
    }
    let state = rest[0].chars().next().unwrap_or('?');
    let ppid: i32 = rest[1].parse().unwrap_or(0);
    let ut: u64 = rest[11].parse().unwrap_or(0);
    let st: u64 = rest[12].parse().unwrap_or(0);
    let threads: u32 = rest[17].parse().unwrap_or(1);
    let rss_pages: u64 = fs::read_to_string(format!("{}/statm", base))
        .ok()
        .and_then(|x| x.split_whitespace().nth(1).and_then(|y| y.parse().ok()))
        .unwrap_or(0);
    let uid = fs::metadata(&base).map(|m| m.uid()).unwrap_or(0);
    let cmdline = fs::read(format!("{}/cmdline", base))
        .map(|b| String::from_utf8_lossy(&b).replace('\0', " ").trim().to_string())
        .unwrap_or_default();
    Some(Pr {
        pid,
        ppid,
        state,
        uid,
        ticks: ut + st,
        rss: rss_pages * page,
        threads,
        cmdline: if cmdline.is_empty() {
            format!("[{}]", name)
        } else {
            cmdline
        },
        name,
    })
}

fn snapshot(page: u64) -> HashMap<i32, Pr> {
    let mut m = HashMap::new();
    if let Ok(rd) = fs::read_dir("/proc") {
        for e in rd.flatten() {
            if let Some(pid) = e.file_name().to_str().and_then(|x| x.parse::<i32>().ok()) {
                if let Some(p) = read_proc(pid, page) {
                    m.insert(pid, p);
                }
            }
        }
    }
    m
}

const PROCS_USAGE: &str =
    "usage: procs [-s cpu|mem|pid|name|threads] [-n N | -a] [-u USER] [PATTERN]";

/// Process table. At a terminal (nothing downstream) it shows the top 15 by
/// default; inside a pipeline it returns every process so filters see them all.
pub fn procs(sh: &mut Shell, args: &[String]) -> Result<Value, i32> {
    let mut sort = "cpu".to_string();
    let mut limit: Option<usize> = None;
    let mut user: Option<String> = None;
    let mut pattern: Option<String> = None;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "-s" | "--sort" => {
                i += 1;
                match args.get(i) {
                    Some(v) => sort = v.clone(),
                    None => {
                        eprintln!("procs: -s needs a value\n{}", PROCS_USAGE);
                        return Err(2);
                    }
                }
            }
            "-n" | "--top" => {
                i += 1;
                match args.get(i).and_then(|v| v.parse::<usize>().ok()) {
                    Some(n) => limit = Some(n),
                    None => {
                        eprintln!("procs: -n needs a number\n{}", PROCS_USAGE);
                        return Err(2);
                    }
                }
            }
            "-a" | "--all" => limit = Some(usize::MAX),
            "-u" | "--user" => {
                i += 1;
                match args.get(i) {
                    Some(v) => user = Some(v.clone()),
                    None => {
                        eprintln!("procs: -u needs a user\n{}", PROCS_USAGE);
                        return Err(2);
                    }
                }
            }
            "-h" | "--help" => {
                return Ok(Value::Str(PROCS_USAGE.to_string()));
            }
            other => {
                if other.starts_with('-') {
                    eprintln!("procs: unknown option {}\n{}", other, PROCS_USAGE);
                    return Err(2);
                }
                pattern = Some(other.to_lowercase());
            }
        }
        i += 1;
    }
    if !matches!(sort.as_str(), "cpu" | "mem" | "pid" | "name" | "threads") {
        eprintln!("procs: unknown sort key '{}'\n{}", sort, PROCS_USAGE);
        return Err(2);
    }
    let limit = match limit {
        Some(n) => n,
        None => {
            if sh.stage_last {
                15
            } else {
                usize::MAX
            }
        }
    };

    let page = unsafe { libc::sysconf(libc::_SC_PAGESIZE) }.max(4096) as u64;
    let mut hz = unsafe { libc::sysconf(libc::_SC_CLK_TCK) } as f64;
    if hz <= 0.0 {
        hz = 100.0;
    }

    let s1 = snapshot(page);
    let t0 = Instant::now();
    thread::sleep(Duration::from_millis(250));
    let s2 = snapshot(page);
    let dt = t0.elapsed().as_secs_f64().max(0.001);

    let memtotal = meminfo().get("MemTotal").copied().unwrap_or(1).max(1) * 1024;
    let names = sysutil::uid_names();

    struct Row<'a> {
        p: &'a Pr,
        user: String,
        cpu: f64,
        mem: f64,
    }
    let mut rows: Vec<Row> = Vec::new();
    let mut zombies = 0usize;
    for (pid, p) in &s2 {
        if p.state == 'Z' {
            zombies += 1;
        }
        let uname = names
            .get(&p.uid)
            .cloned()
            .unwrap_or_else(|| p.uid.to_string());
        if let Some(u) = &user {
            if &uname != u && &p.uid.to_string() != u {
                continue;
            }
        }
        if let Some(pat) = &pattern {
            if !p.cmdline.to_lowercase().contains(pat.as_str())
                && !p.name.to_lowercase().contains(pat.as_str())
            {
                continue;
            }
        }
        let cpu = match s1.get(pid) {
            Some(old) => p.ticks.saturating_sub(old.ticks) as f64 / hz / dt * 100.0,
            None => 0.0,
        };
        rows.push(Row {
            p,
            user: uname,
            cpu,
            mem: p.rss as f64 * 100.0 / memtotal as f64,
        });
    }

    rows.sort_by(|a, b| match sort.as_str() {
        "mem" => b.p.rss.cmp(&a.p.rss),
        "pid" => a.p.pid.cmp(&b.p.pid),
        "name" => a.p.name.cmp(&b.p.name),
        "threads" => b.p.threads.cmp(&a.p.threads),
        _ => b
            .cpu
            .partial_cmp(&a.cpu)
            .unwrap_or(Ordering::Equal)
            .then(b.p.rss.cmp(&a.p.rss)),
    });

    let total_matching = rows.len();
    let mut t = Table::new(vec![
        Column::plain("pid"),
        Column::plain("ppid"),
        Column::plain("user"),
        Column::heat("cpu", 20.0, 50.0, false),
        Column::heat("mem", 10.0, 25.0, false),
        Column::plain("rss"),
        Column::plain("threads"),
        Column::status("state"),
        Column::plain("command"),
    ]);
    for r in rows.into_iter().take(limit) {
        t.rows.push(vec![
            Value::Int(r.p.pid as i64),
            Value::Int(r.p.ppid as i64),
            Value::Str(r.user),
            Value::Float(r.cpu),
            Value::Float(r.mem),
            Value::Size(r.p.rss),
            Value::Int(r.p.threads as i64),
            Value::Str(r.p.state.to_string()),
            Value::Str(r.p.cmdline.clone()),
        ]);
    }
    if t.rows.len() < total_matching {
        t.notes.push(format!(
            "{} of {} processes shown, sorted by {}",
            t.rows.len(),
            total_matching,
            sort
        ));
    }
    if zombies > 0 {
        t.notes
            .push(format!("! {} zombie process(es) present", zombies));
    }
    Ok(Value::Table(t))
}

// ---------------------------------------------------------------------- net

#[allow(clippy::missing_safety_doc)]
unsafe fn iface_addrs() -> BTreeMap<String, Vec<String>> {
    let mut map: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut ifap: *mut libc::ifaddrs = std::ptr::null_mut();
    if libc::getifaddrs(&mut ifap) != 0 {
        return map;
    }
    let mut cur = ifap;
    while !cur.is_null() {
        let ifa = &*cur;
        if !ifa.ifa_addr.is_null() && !ifa.ifa_name.is_null() {
            let name = CStr::from_ptr(ifa.ifa_name).to_string_lossy().into_owned();
            let fam = (*ifa.ifa_addr).sa_family as i32;
            if fam == libc::AF_INET {
                let sin = &*(ifa.ifa_addr as *const libc::sockaddr_in);
                let ip = Ipv4Addr::from(u32::from_be(sin.sin_addr.s_addr));
                map.entry(name).or_default().push(ip.to_string());
            } else if fam == libc::AF_INET6 {
                let sin6 = &*(ifa.ifa_addr as *const libc::sockaddr_in6);
                let ip = Ipv6Addr::from(sin6.sin6_addr.s6_addr);
                map.entry(name).or_default().push(ip.to_string());
            }
        }
        cur = ifa.ifa_next;
    }
    libc::freeifaddrs(ifap);
    map
}

fn net_ifaces() -> Result<Value, i32> {
    let addrs = unsafe { iface_addrs() };
    let dev = fs::read_to_string("/proc/net/dev").unwrap_or_default();
    let mut t = Table::new(vec![
        Column::plain("interface"),
        Column::status("state"),
        Column::plain("rx"),
        Column::plain("tx"),
        Column::plain("errs"),
        Column::plain("drops"),
        Column::plain("addresses"),
    ]);
    for line in dev.lines().skip(2) {
        let (name, rest) = match line.split_once(':') {
            Some(x) => x,
            None => continue,
        };
        let name = name.trim();
        let f: Vec<u64> = rest
            .split_whitespace()
            .map(|x| x.parse::<u64>().unwrap_or(0))
            .collect();
        if f.len() < 12 {
            continue;
        }
        let state = read_trim(&format!("/sys/class/net/{}/operstate", name));
        let a: Vec<Value> = addrs
            .get(name)
            .map(|v| v.iter().map(|x| Value::Str(x.clone())).collect())
            .unwrap_or_default();
        t.rows.push(vec![
            Value::Str(name.to_string()),
            Value::Str(state),
            Value::Size(f[0]),
            Value::Size(f[8]),
            Value::Int((f[2] + f[10]) as i64),
            Value::Int((f[3] + f[11]) as i64),
            Value::List(a),
        ]);
    }
    Ok(Value::Table(t))
}

struct Sock {
    proto: &'static str,
    addr: String,
    port: u16,
    inode: u64,
    v6: bool,
}

fn parse_addr(h: &str, v6: bool) -> Option<String> {
    if !h.is_ascii() {
        return None;
    }
    if !v6 {
        if h.len() != 8 {
            return None;
        }
        let v = u32::from_str_radix(h, 16).ok()?;
        Some(Ipv4Addr::from(v.to_ne_bytes()).to_string())
    } else {
        if h.len() != 32 {
            return None;
        }
        let mut b = [0u8; 16];
        for i in 0..4 {
            let word = u32::from_str_radix(&h[i * 8..i * 8 + 8], 16).ok()?;
            b[i * 4..i * 4 + 4].copy_from_slice(&word.to_ne_bytes());
        }
        Some(Ipv6Addr::from(b).to_string())
    }
}

fn parse_sockets(file: &str, proto: &'static str, state: &str, v6: bool) -> Vec<Sock> {
    let text = fs::read_to_string(file).unwrap_or_default();
    text.lines()
        .skip(1)
        .filter_map(|l| {
            let f: Vec<&str> = l.split_whitespace().collect();
            if f.len() < 10 || f[3] != state {
                return None;
            }
            let (a, p) = f[1].split_once(':')?;
            let port = u16::from_str_radix(p, 16).ok()?;
            let addr = parse_addr(a, v6)?;
            let inode: u64 = f[9].parse().ok()?;
            Some(Sock {
                proto,
                addr,
                port,
                inode,
                v6,
            })
        })
        .collect()
}

fn socket_owners() -> HashMap<u64, (i32, String)> {
    let mut m: HashMap<u64, (i32, String)> = HashMap::new();
    let rd = match fs::read_dir("/proc") {
        Ok(r) => r,
        Err(_) => return m,
    };
    for e in rd.flatten() {
        let pid = match e.file_name().to_str().and_then(|x| x.parse::<i32>().ok()) {
            Some(p) => p,
            None => continue,
        };
        let fds = match fs::read_dir(format!("/proc/{}/fd", pid)) {
            Ok(r) => r,
            Err(_) => continue, // not permitted or process vanished
        };
        let mut comm: Option<String> = None;
        for fd in fds.flatten() {
            if let Ok(target) = fs::read_link(fd.path()) {
                let ts = target.to_string_lossy().into_owned();
                if let Some(rest) = ts.strip_prefix("socket:[") {
                    if let Some(num) = rest.strip_suffix(']') {
                        if let Ok(inode) = num.parse::<u64>() {
                            let name = comm
                                .get_or_insert_with(|| read_trim(&format!("/proc/{}/comm", pid)))
                                .clone();
                            m.entry(inode).or_insert((pid, name));
                        }
                    }
                }
            }
        }
    }
    m
}

pub fn net_listen() -> Result<Value, i32> {
    let mut socks: Vec<Sock> = Vec::new();
    socks.extend(parse_sockets("/proc/net/tcp", "tcp", "0A", false));
    socks.extend(parse_sockets("/proc/net/tcp6", "tcp6", "0A", true));
    socks.extend(parse_sockets("/proc/net/udp", "udp", "07", false));
    socks.extend(parse_sockets("/proc/net/udp6", "udp6", "07", true));
    socks.sort_by(|a, b| a.port.cmp(&b.port).then(a.proto.cmp(b.proto)));
    let owners = socket_owners();

    let mut t = Table::new(vec![
        Column::plain("proto"),
        Column::plain("listening_on"),
        Column::plain("port"),
        Column::status("exposure"),
        Column::plain("pid"),
        Column::plain("process"),
    ]);
    let mut unknown_owner = false;
    for sk in &socks {
        let local = sk.addr == "::1" || sk.addr.starts_with("127.");
        let any = sk.addr == "0.0.0.0" || sk.addr == "::";
        let exposure = if local {
            "local only"
        } else if any {
            "all interfaces"
        } else {
            "bound address"
        };
        let listening = if sk.v6 {
            format!("[{}]:{}", sk.addr, sk.port)
        } else {
            format!("{}:{}", sk.addr, sk.port)
        };
        let (pid, process) = match owners.get(&sk.inode) {
            Some((pid, name)) => (Value::Int(*pid as i64), Value::Str(name.clone())),
            None => {
                unknown_owner = true;
                (Value::Null, Value::Str("-".to_string()))
            }
        };
        t.rows.push(vec![
            Value::Str(sk.proto.to_string()),
            Value::Str(listening),
            Value::Int(sk.port as i64),
            Value::Str(exposure.to_string()),
            pid,
            process,
        ]);
    }
    if unknown_owner && sysutil::euid() != 0 {
        t.notes
            .push("(run as root to see the owning process of every socket)".to_string());
    }
    Ok(Value::Table(t))
}

const NET_USAGE: &str = "usage: net [ifaces | listen]\n  ifaces   interface state, traffic, errors and addresses (default)\n  listen   listening TCP/UDP sockets and who owns them";

pub fn net(_sh: &mut Shell, args: &[String]) -> Result<Value, i32> {
    match args.first().map(|x| x.as_str()) {
        None | Some("ifaces") | Some("if") => net_ifaces(),
        Some("listen") | Some("ports") => net_listen(),
        Some("-h") | Some("--help") | Some("help") => Ok(Value::Str(NET_USAGE.to_string())),
        Some(x) => {
            eprintln!("net: unknown subcommand '{}' (try: net help)", x);
            Err(2)
        }
    }
}

pub fn ports(_sh: &mut Shell, _args: &[String]) -> Result<Value, i32> {
    net_listen()
}

// -------------------------------------------------------------------- users

pub fn users(_sh: &mut Shell, args: &[String]) -> Result<Value, i32> {
    let all = args.iter().any(|a| a == "-a" || a == "--all");
    let entries = sysutil::parse_passwd();

    let mut admin_names: HashSet<String> = HashSet::new();
    let mut admin_gids: HashSet<u32> = HashSet::new();
    if let Ok(g) = fs::read_to_string("/etc/group") {
        for line in g.lines() {
            let f: Vec<&str> = line.split(':').collect();
            if f.len() >= 4 && matches!(f[0], "sudo" | "wheel" | "admin") {
                if let Ok(gid) = f[2].parse::<u32>() {
                    admin_gids.insert(gid);
                }
                for m in f[3].split(',') {
                    if !m.is_empty() {
                        admin_names.insert(m.to_string());
                    }
                }
            }
        }
    }

    let shadow = fs::read_to_string("/etc/shadow").ok();
    let mut pw_state: HashMap<String, String> = HashMap::new();
    if let Some(text) = &shadow {
        for line in text.lines() {
            let f: Vec<&str> = line.split(':').collect();
            if f.len() >= 2 {
                let st = if f[1].is_empty() {
                    "NO PASSWORD"
                } else if f[1].starts_with('!') || f[1].starts_with('*') {
                    "locked"
                } else {
                    "set"
                };
                pw_state.insert(f[0].to_string(), st.to_string());
            }
        }
    }

    let mut t = Table::new(vec![
        Column::plain("user"),
        Column::plain("uid"),
        Column::plain("gid"),
        Column::plain("admin"),
        Column::status("password"),
        Column::plain("shell"),
        Column::plain("home"),
    ]);
    for e in &entries {
        let nologin = e.shell.ends_with("nologin") || e.shell.ends_with("/false");
        let human = e.uid == 0 || (e.uid >= 1000 && e.uid < 65534 && !nologin);
        if !all && !human {
            continue;
        }
        let is_admin = e.uid == 0 || admin_names.contains(&e.name) || admin_gids.contains(&e.gid);
        let pw = match pw_state.get(&e.name) {
            Some(x) => x.clone(),
            None => "-".to_string(),
        };
        t.rows.push(vec![
            Value::Str(e.name.clone()),
            Value::Int(e.uid as i64),
            Value::Int(e.gid as i64),
            Value::Bool(is_admin),
            Value::Str(pw),
            Value::Str(e.shell.clone()),
            Value::Str(e.home.clone()),
        ]);
    }
    if shadow.is_none() {
        t.notes
            .push("(run as root to see password status)".to_string());
    }
    Ok(Value::Table(t))
}

// ------------------------------------------------- svc / logs (rewrites)

const SVC_USAGE: &str = "usage: svc <status|start|stop|restart|reload|enable|disable|mask|unmask|is-active|is-enabled|cat> UNIT [options]\n       svc list | svc failed";

fn unit_name(u: &str) -> String {
    if u.contains('.') {
        u.to_string()
    } else {
        format!("{}.service", u)
    }
}

fn svc(a: &[String]) -> Result<Vec<String>, String> {
    let action = match a.first() {
        Some(x) => x.as_str(),
        None => return Err(SVC_USAGE.to_string()),
    };
    let mut v: Vec<String> = vec!["systemctl".to_string(), "--no-pager".to_string()];
    match action {
        "list" => {
            v.push("list-units".to_string());
            v.push("--type=service".to_string());
            v.extend(a[1..].iter().cloned());
        }
        "failed" => {
            v.push("--failed".to_string());
            v.extend(a[1..].iter().cloned());
        }
        "status" | "start" | "stop" | "restart" | "reload" | "enable" | "disable" | "mask"
        | "unmask" | "is-active" | "is-enabled" | "cat" => {
            v.push(action.to_string());
            let mut have_unit = false;
            for x in &a[1..] {
                if x.starts_with('-') {
                    v.push(x.clone());
                } else {
                    v.push(unit_name(x));
                    have_unit = true;
                }
            }
            if !have_unit && action != "status" {
                return Err(format!("svc {}: which unit?\n{}", action, SVC_USAGE));
            }
        }
        _ => {
            return Err(format!("svc: unknown action '{}'\n{}", action, SVC_USAGE));
        }
    }
    Ok(v)
}

const LOGS_USAGE: &str = "usage: logs [UNIT] [-n LINES] [-f] [-p PRIORITY] [--since TIME] [-b]";

fn logs(a: &[String]) -> Result<Vec<String>, String> {
    let mut v: Vec<String> = vec!["journalctl".to_string(), "--no-pager".to_string()];
    let mut have_n = false;
    let mut follow = false;
    let mut i = 0;
    while i < a.len() {
        match a[i].as_str() {
            "-n" | "-p" | "--since" | "--until" => {
                let flag = a[i].clone();
                i += 1;
                match a.get(i) {
                    Some(val) => {
                        if flag == "-n" {
                            have_n = true;
                        }
                        v.push(flag);
                        v.push(val.clone());
                    }
                    None => return Err(format!("logs: {} needs a value\n{}", flag, LOGS_USAGE)),
                }
            }
            "-f" => {
                follow = true;
                v.push("-f".to_string());
            }
            "-b" => v.push("-b".to_string()),
            "-h" | "--help" => return Err(LOGS_USAGE.to_string()),
            other => {
                if other.starts_with('-') {
                    return Err(format!("logs: unknown option {}\n{}", other, LOGS_USAGE));
                }
                v.push("-u".to_string());
                v.push(unit_name(other));
            }
        }
        i += 1;
    }
    if !have_n && !follow {
        v.push("-n".to_string());
        v.push("100".to_string());
    }
    Ok(v)
}

const DRY_USAGE: &str = "usage: dry <pkg|fw|user|svc|logs|undo> ARGS...   show what a command would do, without doing it";

/// `dry CMD ...`: the planned command line instead of running it.
fn dry(argv: &[String]) -> Result<Vec<String>, String> {
    let verb = match argv.first() {
        Some(v) => v.as_str(),
        None => return Err(DRY_USAGE.to_string()),
    };
    match verb {
        "pkg" | "fw" | "user" => {
            let mut a = vec![verb.to_string(), "--dry".to_string()];
            a.extend(argv[1..].iter().cloned());
            match crate::backends::rewrite(&a) {
                Some(r) => r,
                None => Err(DRY_USAGE.to_string()),
            }
        }
        "svc" | "logs" => {
            let planned = if verb == "svc" {
                svc(&argv[1..])?
            } else {
                logs(&argv[1..])?
            };
            Ok(vec![
                "printf".to_string(),
                "%s\\n".to_string(),
                format!("would run: {}", planned.join(" ")),
            ])
        }
        "undo" => {
            let mut a = vec!["undo".to_string(), "--dry".to_string()];
            a.extend(argv[1..].iter().cloned());
            Ok(a)
        }
        other => Err(format!(
            "dry: do not know how to preview '{}'\n{}",
            other, DRY_USAGE
        )),
    }
}

/// Rewrites admin shorthand commands into real argv. `None` = not a rewrite.
pub fn rewrite(argv: &[String]) -> Option<Result<Vec<String>, String>> {
    match argv.first().map(|s| s.as_str()) {
        Some("svc") => Some(svc(&argv[1..])),
        Some("logs") => Some(logs(&argv[1..])),
        Some("pkg") | Some("fw") | Some("user") => crate::backends::rewrite(argv),
        Some("dry") => Some(dry(&argv[1..])),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn v(a: &[&str]) -> Vec<String> {
        a.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn svc_restart_adds_service_suffix() {
        let r = svc(&v(&["restart", "nginx"])).unwrap();
        assert_eq!(r, v(&["systemctl", "--no-pager", "restart", "nginx.service"]));
    }

    #[test]
    fn svc_requires_unit_for_mutating_actions() {
        assert!(svc(&v(&["restart"])).is_err());
        assert!(svc(&v(&["status"])).is_ok());
        assert!(svc(&v(&["bogus"])).is_err());
    }

    #[test]
    fn logs_defaults_to_100_lines() {
        let r = logs(&v(&["sshd"])).unwrap();
        assert!(r.contains(&"sshd.service".to_string()));
        assert!(r.contains(&"100".to_string()));
    }

    #[test]
    fn logs_follow_has_no_default_line_count() {
        let r = logs(&v(&["sshd", "-f"])).unwrap();
        assert!(!r.contains(&"100".to_string()));
    }

    #[test]
    fn address_parsing() {
        assert_eq!(parse_addr("0100007F", false), Some("127.0.0.1".to_string()));
        assert_eq!(parse_addr("00000000", false), Some("0.0.0.0".to_string()));
        assert!(parse_addr("zz", false).is_none());
    }
}
