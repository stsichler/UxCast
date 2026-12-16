#!/usr/bin/env bash
# Run a sender command unattended: time limit, logs, exit code, optional Xvfb.
#
# Usage: scripts/run-sender.sh [-t SECONDS] [-l LOGDIR] [-x] -- COMMAND [ARGS...]
#   -t  run time; then SIGINT, after 5 s grace SIGKILL (default 10)
#   -l  log directory (default target/test-logs/<timestamp>)
#   -x  start a private Xvfb (1280x720) and set DISPLAY for the command
#
# Writes stdout.log, stderr.log and result (key=value) to LOGDIR.
# Exit code: 0 if the command exited 0 on its own or stopped cleanly after
# SIGINT; 1 if it failed or had to be killed; 2 on usage errors.
set -u

secs=10 logdir= xvfb=0
while getopts "t:l:x" o; do
    case $o in
        t) secs=$OPTARG ;;
        l) logdir=$OPTARG ;;
        x) xvfb=1 ;;
        *) exit 2 ;;
    esac
done
shift $((OPTIND - 1))
[ "${1:-}" = "--" ] && shift
[ $# -ge 1 ] || { echo "usage: $0 [-t S] [-l DIR] [-x] -- COMMAND..." >&2; exit 2; }

export LC_ALL=C.UTF-8   # English, parseable log messages
root=$(cd "$(dirname "$0")/.." && pwd)
logdir=${logdir:-$root/target/test-logs/$(date +%Y%m%d-%H%M%S)}
mkdir -p "$logdir"

xpid=
cleanup() { [ -n "$xpid" ] && kill "$xpid" 2>/dev/null; wait 2>/dev/null; }
trap cleanup EXIT

if [ $xvfb = 1 ]; then
    # -displayfd lets Xvfb pick a free display number and report it
    exec 3< <(Xvfb -displayfd 1 -screen 0 1280x720x24 -nolisten tcp 2>"$logdir/xvfb.log")
    xpid=$!
    read -r -t 10 dnum <&3 || { echo "Xvfb did not start" >&2; exit 1; }
    export DISPLAY=:$dnum
fi

start=$(date +%s.%N)
timeout --preserve-status -s INT -k 5 "$secs" "$@" \
    >"$logdir/stdout.log" 2>"$logdir/stderr.log"
rc=$?
dur=$(echo "$(date +%s.%N) - $start" | bc)

# --preserve-status: rc is the command's own status (130 = died of SIGINT,
# 137 = SIGKILL after the grace period); the run time tells whether the
# time limit was reached
if awk -v d="$dur" -v s="$secs" 'BEGIN{exit !(d < s)}'; then
    [ $rc = 0 ] && state=exited-ok || state=failed
else
    case $rc in
        0|130) state=stopped ;;
        137)   state=killed ;;
        *)     state=failed ;;
    esac
fi

{
    echo "command=$*"
    echo "exit_code=$rc"
    echo "state=$state"
    echo "duration=$dur"
    echo "display=${DISPLAY:-}"
} >"$logdir/result"

printf '%s (exit %s, %.1fs) - logs: %s\n' "$state" "$rc" "$dur" "$logdir"
case $state in exited-ok|stopped) exit 0 ;; *) exit 1 ;; esac
