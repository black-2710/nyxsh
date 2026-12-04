# nyxsh

A Unix shell written in Rust, built for **Linux system administration**.

> Status: v0.2 is a full rewrite of the original C prototype. It was written
> without access to a Rust toolchain, so run `cargo test` first and expect to
> fix a few compile errors before the first successful build.

## Build

```bash
cargo build --release
cargo test
sudo install -m755 target/release/nyxsh /usr/local/bin/nyxsh
cp .nyxrc ~/.nyxrc        # optional startup file
```

Requires Linux and a recent stable Rust. Dependencies: `libc`, `rustyline`.

## Usage

```
nyxsh                 interactive shell
nyxsh -c 'cmd'        run one command line
nyxsh script.nyx      run a script
```

## Shell language

| Feature | Example |
|---|---|
| pipes, lists | `ps aux \| grep ssh`, `a && b`, `a \|\| b`, `a; b` |
| background + jobs | `sleep 60 &`, `jobs`, `fg %1`, `bg`, Ctrl-Z, Ctrl-C |
| redirection | `> >> < 2> 2>> 2>&1 &>` |
| variables | `X=1`, `export Y=2`, `$X`, `${X}`, `$?`, `$$`, `$1` |
| substitution | `echo $(hostname)` |
| quoting | `'literal'`, `"with $vars"`, `\escape` |
| globbing, tilde | `ls *.log`, `cd ~/src` |
| aliases | `alias ll='ls -la'` (put them in `~/.nyxrc`) |
| negation | `! grep -q foo file` |

Not supported yet: `if/for/while`, functions, here-documents, `&&`/`||` lists
in the background, `$((...))`, backticks.

## Structured data (Phase A)

Admin commands return **tables, records and lists**, not text, and the verbs
below work on them. Between nyxsh stages the data stays typed; when it reaches
an external program or a file it is rendered as plain text, so `procs | head`
and `sysinfo > file` behave as before.

```
procs | where cpu gt 50 | sort mem -r | first 5
procs | where user eq root and mem gt 1 | select pid command
disk  | where use gt 80 | count
ports | where 'exposure == "all interfaces"' | select proto listening_on process
users | where admin | get user
sysinfo | get memory.percent
procs | to json > procs.json          # and: cat procs.json | from json | ...
```

| Verb | Meaning |
|---|---|
| `where EXPR` | keep rows matching the expression |
| `select COL...` | keep only these columns |
| `sort [-r] [COL]` | sort rows (plain `sort` is untouched for text input) |
| `first [N]`, `last [N]` | keep the first / last N rows |
| `count` | number of rows |
| `sum`, `avg`, `min`, `max COL` | aggregate a numeric column (sizes stay sizes) |
| `get COL[.field]` | extract a column (a list) or a nested field |
| `to json [-c]`, `to csv` | serialise |
| `from json` | parse JSON (an array of objects becomes a table) |

**Expressions.** Comparison: `== != > >= < <= =~` (contains) `!~`, or the word
forms `eq ne gt ge lt le has`; combine with `and`, `or`, `not` and parentheses.
Because `>` and `<` are shell redirections, either write the word forms
(`where cpu gt 50`) or quote the whole expression (`where 'cpu > 50'`).
Literals: `50`, `3.5`, `500M` (size), `2h` (duration), `true`, `"text"`.
A word that is not a column and not a literal is an error (typo protection).

**Text becomes a table too.** Output of external programs enters the verbs as a
one-column table named `line`: `ls | where line =~ log | count`.

**Notes.** At a terminal `procs` shows the top 15 rows; inside a pipeline it
returns every process so filters see them all. An empty table prints just its
header; use `count` to test for "no rows".

## Diagnosis and distro-neutral verbs (Phase B)

**`health [--full] [--json]`** answers "what is wrong?" in one table: failed
units, disk and inode use, memory, swap, load against CPU count, zombies, time
sync and (on Debian-family systems) a pending reboot. `--full` adds pending
updates and failed logins (slower). Every row has a status (`ok warn crit
unknown`) and a hint naming the next command. The exit status is 0 all ok, 1
warnings, 2 critical, so it works in scripts and monitoring: `health || alert`.
It is a table like any other: `health | where status ne ok`.

**`why UNIT`** gathers what you would look at by hand for one service:
systemd state and restart count, the listening ports that belong to it (via its
cgroup), a config test for well-known daemons (nginx, sshd, apache, haproxy,
named, postfix, ...), a short "Findings" list and the recent log lines.
`why nginx -n 50`, `why nginx --json`.

**`findbig [PATH] [-n N] [--dirs] [--all-fs]`** lists the biggest files, or with
`--dirs` the biggest entries directly under PATH with directories counted in
full. It stays on one filesystem unless `--all-fs`, skips symlinks and stops on
Ctrl-C. `findbig --dirs /var | first 5`.

**`watch [-n SEC] [-t] [--count N] 'COMMAND'`** repeats a command until Ctrl-C.
Quote pipelines: `watch -n 1 'procs | first 5'`. It writes straight to the
terminal, so it cannot itself be piped.

**`pkg`, `fw`, `user`** are the same verbs on every distribution. The distro
comes from `/etc/os-release` (`ID`, `ID_LIKE`).

| Verb | Actions | Back ends |
|---|---|---|
| `pkg` | `install remove update upgrade search info installed outdated` | apt, dnf/yum, pacman, zypper, apk |
| `fw` | `status allow deny enable disable reload` | ufw, firewalld, nft (status only) |
| `user` | `list show add del lock unlock sudo unsudo` | useradd/usermod family, busybox tools on Alpine |

They are *planners*: each turns your request into the real command (`pkg
install nginx` becomes `apt-get install nginx`, `dnf install nginx`, ...) which
then runs like any other command, so job control, the safety guard and the
audit log all apply. Details:

* `--dry` prints the command instead of running it: `pkg --dry install nginx`.
* `-y` answers the package manager's questions; without it you are asked.
* If you are not root, `sudo` is added for changes (read-only actions never
  need it). No sudo, no root: it tells you instead of failing mysteriously.
* Names and ports are validated, and unknown options are refused, so nothing
  can be smuggled into the underlying command.
* `fw allow 443/tcp`, `fw allow ssh`, `fw allow 8000:8100/tcp`. `fw enable`
  refuses without `--yes`, because enabling a firewall can lock you out of SSH.
* `user del` keeps the home directory (`--purge` removes it) and refuses root
  and yourself. `user list` is the `users` table.
* Overrides for testing: `NYX_OS_RELEASE=<file>`, `NYX_FW=ufw|firewalld|nft`.

Ctrl-C now works for commands that run inside the shell (`findbig`, `watch`),
not only for external programs.

## Safe change (Phase C)

**`edit FILE`** changes a configuration file so that you cannot lose it or leave
it broken:

1. the file is **snapshotted** (`~/.nyx/snapshots/`, or `/var/lib/nyxsh/` for root)
2. `$VISUAL`/`$EDITOR` opens a **working copy**, never the live file
3. the copy is **validated** by the right tool for the file type: `sshd -t`
   (sshd_config), `visudo -c` (sudoers), the JSON parser (`*.json`),
   `systemd-analyze verify` (unit files), `named-checkconf`, `haproxy -c`,
   `findmnt --verify` (fstab), `dnsmasq --test`, `caddy validate`. If it fails you
   can fix it or discard it, and the live file is never touched. nginx and Apache
   can only test the installed config, so those are checked *after* applying and
   rolled back automatically if they fail
4. the **diff** is shown and you confirm (`--yes` skips the question)
5. the change is applied in place (owner and mode of the file are kept) and
   **journaled**
6. it offers to reload the affected service (or `--reload` does it): `svc reload sshd`

All of `edit`'s messages go to stderr. `--force` skips validation and the
protected-path check. A file with no known validator is applied with a warning
(or refused, if the policy says `require_validator = true`).

**The journal.** `svc`, `pkg`, `fw` and `user` changes and every `edit` are
recorded (only when the command succeeded; read-only actions and `--dry` runs
are not). Each entry knows how to reverse itself, using the state *before* the
change: `svc stop` is undone by `svc start` only if the service was running,
`pkg install a b` by `pkg remove` of only the packages that were missing, and
so on. Changes that cannot be reversed (`user del`, `restart`, `upgrade`) are
recorded as such, with a reason.

```
changes                      # recent changes, newest last (-n N, --all)
changes show 12              # everything about one change
undo                         # reverse the latest undoable change (shows the plan, asks)
undo 12                      # reverse change #12
undo --last 3                # reverse the last three, newest first
undo --dry                   # show the plan only
```

`undo` prints what it will do (for a file, the diff between the file now and the
snapshot) and asks; `--yes` skips the question and is required when there is no
terminal. Undoing is journaled too, so nothing is ever silently rewritten.

**`dry CMD ...`** previews `pkg`, `fw`, `user`, `svc`, `logs` and `undo`
without running anything: `dry pkg install nginx`, `dry svc restart nginx`.
`fw remove 443/tcp` (`--deny` for a deny rule) is the inverse of `fw allow`.

**The policy file** (`/etc/nyxsh/policy.toml`, then `~/.nyx/policy.toml`;
`policy` prints what is in force and any problems):

```toml
environment = "prod"                  # prod | staging | dev  (used by later phases)

[edit]
protected = ["/etc/shadow", "/boot"]   # edit refuses these unless --force
require_validator = false              # refuse files that have no validator

[journal]
enabled = true

[safety]
protected = ["/srv/data"]              # extra paths the destructive-command guard protects
```

A mistyped key or a broken file never stops the shell; it is reported as a
warning and the defaults stay in force.

## Context and records (Phase D)

**Environment tag.** Set `environment = "prod"` (or `staging`, `dev`) in the
policy file and the prompt says so: a red **PROD** badge and a red prompt
symbol on production, `[staging]` and `[dev]` in yellow and green. `policy`
shows what is in force.

**Production confirmation.** On a `prod` host, commands that *change* the
machine must be confirmed by typing the host's name (not just `yes`), so a
command typed in the wrong terminal window is stopped:

* `svc`, `pkg`, `fw` and `user` actions that modify something, `edit`, `undo`
* anything the destructive-command guard flags (`rm -rf /etc`, `dd of=/dev/..`, ...)

Read-only commands and `--dry` previews are never asked about. A script cannot
type, so on a production host a non-interactive shell refuses to change
anything unless it is told which host it believes it is on:

```bash
NYX_CONFIRM_HOST=web1 nyxsh deploy.nyx      # refused on any host not named web1
```

**History.** Every command typed at the prompt is recorded in
`~/.nyx/history.jsonl` with the time, host, user, directory, exit status,
duration in milliseconds, environment tag and a session id. `history` returns a
table:

```
history                      # the last 20 (everything inside a pipeline)
history search nginx         # case-insensitive text search
history --failed             # exit status != 0
history --here               # run in the current directory
history | where env eq prod | where ms gt 1000
```

Lines that start with a space, and lines that look like they contain a
credential (`password=...`, `--token`, ...), are never recorded.
`[history] enabled = false` in the policy turns recording off. History stays
per-user; the audit log is the system-wide record.

**`runbook export`** turns recorded commands into a script you can review and
replay. By default it takes the successful commands of the current session:

```
runbook export > deploy.nyx
runbook export --last 20            # the last 20 recorded commands, any session
runbook export --since 2h           # the last two hours (s, m, h, d, w)
runbook export --changes            # only commands that change the system
runbook export --all-sessions       # everything in the history file
```

The script starts with `#!/usr/bin/env nyxsh` and a header (host, environment,
user, time, source), re-creates directory changes with `cd`, and appends
`|| exit 1` to every line so a failure stops the run (`--no-stop` removes it).
Failed commands are listed as `# SKIPPED (failed, exit N): ...`, and `edit` is
listed as a comment because it is interactive. Shell-only commands (`history`,
`changes`, `help`, ...) are left out. Review it before running it anywhere.

## Admin commands

All of these read `/proc`, `/sys` and `/etc` directly, return structured data
(see above) and work in pipelines (`procs | grep nginx`). Colours and bars are
dropped automatically when piped.

| Command | What it does |
|---|---|
| `sysinfo` | host, OS, kernel, uptime, CPU, load, memory, swap |
| `disk [-a]` | filesystem **and inode** usage with bars, warns above 90% |
| `procs [-s cpu\|mem\|pid\|name\|threads] [-n N] [-u USER] [PATTERN]` | sampled CPU%, MEM%, zombies |
| `net` / `net ifaces` | interface state, traffic, errors, addresses |
| `net listen` / `ports` | listening TCP/UDP sockets, exposure, owning process |
| `users [-a]` | accounts, admin-group membership, password state (root) |
| `svc ACTION UNIT` | `systemctl` shorthand: `svc restart nginx`, `svc failed`, `svc list` |
| `logs UNIT [-n N] [-f] [-p LVL] [--since T]` | `journalctl` shorthand |

## Safety guard

Before running, every pipeline is checked (after expansion, so `rm -rf /*` is
caught). Risky commands print the reason and require typing `yes`:

* recursive `rm`/`chmod`/`chown` on `/`, `/etc`, `/usr`, `$HOME`, ...
* `dd of=/dev/...`, `mkfs*`, `wipefs`, `shred /dev/...`, redirects onto disks
* `shutdown`, `reboot`, `poweroff`, `halt`, `systemctl reboot`
* `curl ... | sh`

In scripts and `-c` mode there is nobody to ask, so flagged commands are
refused. Toggle with `safe on|off|status` or `NYX_SAFE=0`.
This is a seat belt, not a sandbox: it cannot see inside scripts you run.

## Audit trail

`audit status | mode off|elevated|all | show [N]`

By default (`elevated`) the shell logs every line run as root or containing
`sudo`/`su`/`doas`/`pkexec`, with timestamp, user, tty, cwd, exit status and
any safety decision. Root writes `/var/log/nyxsh-audit.log`, others
`~/.nyx_audit.log` (mode 0600). The log is written by the shell process
itself, so it is a convenience trail, **not** tamper-proof.

## Interactive niceties

Two-line prompt (red and `[ROOT]` when root, last exit status, job count),
line-editor history in `~/.nyxhistory` (plus the structured `history`), fish-style history hints, and tab completion for
commands, `svc`/`logs` unit names, subcommands and paths.

## Testing

```bash
cargo build --release
tests/run_all.sh                 # both suites against target/release/nyxsh
tests/run_tests.sh [nyxsh]       # non-interactive: pipes, redirects, $?, globbing,
                                 #   admin commands, safety guard, audit log
python3 tests/interactive_test.py [nyxsh] [-k substring]
                                 # real pty: Ctrl-C, Ctrl-Z, fg/bg, job notices,
                                 #   prompt, history, tab completion, safety prompt
```

Tests of the safety guard never touch real binaries: fake `rm`, `dd`, `sudo`,
`reboot`, ... (which only print `EXECUTED-<name>`) are placed first in `PATH`.
Tests run in a throw-away `HOME`, so your real history and audit log are not
touched (as root the audit test still appends a few lines to
`/var/log/nyxsh-audit.log`).

## What changed from the C version

| Old bug | Fix |
|---|---|
| double fork per command, exit status discarded | one spawn, real exit status, `$?` |
| SIGCHLD handler racing `waitpid` | no handler; explicit waits only |
| Ctrl-C killed the shell | process groups + terminal hand-off |
| `cd` matched `cdrecord` etc. (prefix compare) | exact builtin lookup |
| aliases in `.nyxrc` ran in a throw-away bash | aliases are shell state |
| ANSI prompt broke line wrapping | width-aware line editor |
| no quotes/pipes/redirects | real lexer + parser |

## Layout

```
src/main.rs      REPL, prompt, signals, startup
src/lexer.rs     tokens, quoting, alias expansion
src/parser.rs    lists / and-or / pipelines / commands
src/expand.rs    $vars, $(...), tilde, globbing
src/exec.rs      pipelines, redirects, job control
src/builtins.rs  shell builtins
src/value.rs     typed values, table rendering, JSON/CSV
src/verbs.rs     where select sort first last count sum avg min max get to from
src/admin.rs     sysinfo disk procs net users (values), svc logs (rewrites)
src/health.rs    health: facts -> checks -> table, exit status
src/why.rs       why UNIT
src/tools.rs     findbig, watch
src/backends.rs  pkg / fw / user planners, distro detection
src/signals.rs   Ctrl-C flag for in-process commands
src/edit.rs      edit: snapshot, validate, diff, apply
src/journal.rs   change journal and snapshots
src/changes.rs   what gets journaled, changes, undo
src/context.rs   environment tag and the production confirmation
src/history.rs   history table, runbook export
src/policy.rs    policy file    src/toml.rs  small TOML-subset reader
src/safety.rs    destructive-command guard
src/audit.rs     audit trail
src/complete.rs  tab completion and hints
```

## Ideas for next steps

`if`/`for`/`while` and functions, `watch`, multi-host SSH execution, a
`findbig` disk-hog finder, config for custom safety rules, `.nyxrc` prompts.

MIT licensed.
