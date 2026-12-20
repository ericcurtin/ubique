#!/usr/bin/env bash
# Shared helpers for the end-to-end scenarios. Docker only.
#
# A scenario is an executable script that sources this file. It is started by run.sh with:
#   E2E_OUT    directory that receives the evidence log
#   E2E_IMAGE  the ubique image (built from the repository Dockerfile)
#   E2E_DIR    this directory
# Exit status: 0 passed, 2 not verified (reason in the log), anything else failed.
set -uo pipefail

: "${E2E_OUT:?}" "${E2E_IMAGE:?}" "${E2E_DIR:?}"
SCEN=${SCEN:?}
mkdir -p "$E2E_OUT"
LOG="$E2E_OUT/$SCEN.log"
STATE="$E2E_OUT/.$SCEN.created"
: > "$LOG"
: > "$STATE"
P="ubique-e2e-$(echo "$SCEN" | tr 'A-Z' 'a-z')"

ev() { printf '%s %s\n' "$(date -u +%H:%M:%S)" "$*" | tee -a "$LOG" >&2; }
evrun() { ev "\$ $*"; "$@" 2>&1 | tee -a "$LOG" >&2; return "${PIPESTATUS[0]}"; }
# like evrun but keeps stdout for capture and logs it too
evcap() { ev "\$ $*"; local out; out=$("$@" 2>&1); local rc=$?; printf '%s\n' "$out" | tee -a "$LOG" >&2; printf '%s' "$out" > "$E2E_OUT/.last"; return $rc; }

mknet() { # mknet SUFFIX [docker network create options...]
  local n="$P-$1"; shift
  docker network create --label ubique-test=1 "$@" "$n" >/dev/null || return 1
  echo "network $n" >> "$STATE"; echo "$n"
}
mkctr() { # mkctr NAME docker-run-options... IMAGE [command...]
  local n="$1"; shift
  docker run -d --label ubique-test=1 --name "$n" "$@" >/dev/null || return 1
  echo "container $n" >> "$STATE"
}
mkimg() { # mkimg TAG docker-build-args...   (tag must start with ubique-)
  local t="$1"; shift
  docker build --label ubique-test=1 -t "$t" "$@" >> "$LOG" 2>&1 || return 1
  echo "image $t" >> "$STATE"
}

cleanup() {
  # remove only what this scenario created
  tac "$STATE" 2>/dev/null | while read -r kind name; do
    case $kind in
      container) docker rm -f -v "$name" >/dev/null 2>&1 ;;
      network)   docker network rm "$name" >/dev/null 2>&1 ;;
    esac
  done
}
trap cleanup EXIT

pass() { ev "RESULT: PASS - $*"; exit 0; }
fail() { ev "RESULT: FAIL - $*"; exit 1; }
notverified() { ev "RESULT: NOT VERIFIED - $*"; exit 2; }

# wait_for SECONDS DESCRIPTION command...
wait_for() {
  local secs=$1 what=$2; shift 2
  local end=$((SECONDS + secs))
  until "$@" >/dev/null 2>&1; do
    [ $SECONDS -ge $end ] && { ev "timed out waiting for $what"; return 1; }
    sleep 1
  done
}

# grepq ARGS... : grep -q for the right side of a pipe. It reads all of its input, so the command on
# the left never dies of a broken pipe (exit 141), which "set -o pipefail" would report as a failure
# even though the pattern matched. Do not use grep -q, grep -m, head or "read" to end a pipeline.
grepq() { grep "$@" >/dev/null; }

# ub NODE args... : run the ubique CLI inside a node container
ub() { local n=$1; shift; docker exec "$n" ubique "$@"; }
# counter NODE NAME : a counter from "ubique status --json"
counter() { docker exec "$1" ubique status --json 2>/dev/null | sed -n "s/.*\"$2\": *\([0-9]*\).*/\1/p" | sed -n 1p; }
ubique_ready() { docker exec "$1" ubique status >/dev/null 2>&1; }
