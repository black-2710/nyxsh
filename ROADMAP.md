# nyxsh roadmap

Goal: a shell shaped around the admin loop: look, diagnose, change, verify, record.

Rules for every phase: it ships with tests added to `tests/`, the whole suite
stays green before the next phase starts, root-only features degrade
gracefully, and the README gets a section.

| Phase | Theme | Status |
|---|---|---|
| 0 | Rust rewrite: job control, parser, admin commands, safety guard, audit | done, 127 tests green |
| A | Structured data: typed values, `where select sort first last count sum avg min max get to from` | done, verified (v0.3.0) |
| B | Diagnosis and distro-neutral verbs: `health`, `why UNIT`, `findbig`, `watch`, `pkg`, `fw`, `user` | done, verified (v0.3.0) |
| C | Safe change: `edit` with snapshot + validation + rollback, change journal (`changes`, `undo`), `dry`, policy file | done, verified (v0.4.0) |
| D | Context and records: environment tag (prod/staging/dev), production confirmation, rich history, runbook export | written, awaiting first build and test run |
| E | Fleet: inventory, `on TARGETS CMD` over ssh (parallel, rolling, result table) | planned |
| F | Scripting: `test`/`[ ]`, `$(( ))`, `if for while case`, functions, multi-line input | planned |
| G | Polish: syntax highlighting, completion for hosts/packages, man page, static binaries, CI | planned |

## Phase A: done when
* `procs | where cpu gt 50 | sort mem -r | first 5` works
* all earlier tests still pass (interactive output and `| head` unchanged)
* new tests cover every verb and the error paths

## Phase B outline
* `health [--json]`: failed units, disk/inode use, memory and swap pressure, load vs cores, zombies,
  time sync, pending updates, reboot required, failed logins. Exit code 0/1/2.
* `why UNIT`: status, recent logs, listening ports, config test together.
* `findbig`, `watch`.
* Distro backends chosen from `/etc/os-release`: `pkg` (apt dnf pacman zypper apk), `fw` (ufw firewalld nft),
  `user`. Requests become argv via pure functions that unit tests can check without running anything.

## Phase C outline
* `edit FILE`: snapshot, `$EDITOR`, validator by file type (`sshd -t`, `nginx -t`, `visudo -cf`, ...), diff, apply or roll back.
* JSONL change journal; `changes` and `undo [N]`; `dry CMD`.
* TOML policy file for protected paths and per-environment strictness.

## Phase D outline
* Environment tag in the prompt; typing the hostname to confirm destructive commands on prod.
* JSONL history with host, cwd, status, duration; `history search`; `runbook export`.

## Phase E outline
* TOML inventory; targets `web[1-3]`, `@group`, `tag:prod`.
* `on TARGETS CMD` via system `ssh` (ControlMaster): `-j N`, `--rolling N --stop-on-fail`, `--timeout`.
* Result table per host; guard runs locally before sending; everything audited.

## Phase F outline
* `test`/`[ ]`, `$(( ))`, `if/elif/else`, `for`, `while`, `until`, `case`, `break`, `continue`.
* Functions with `return` and `local`; multi-line REPL continuation; script files parsed whole.
* Structured loops: `for p in (procs | where state eq Z)` with field access.
