#!/usr/bin/env bash
# End-to-end driver. Docker only.
#   tests/e2e/run.sh OUTDIR [SCENARIO ...]
# Builds the ubique image from the repository Dockerfile, runs the scenarios and writes one
# evidence log per scenario plus summary.txt into OUTDIR.
set -uo pipefail
OUT=${1:?usage: run.sh OUTDIR [SCENARIO ...]}; shift
HERE=$(cd "$(dirname "$0")" && pwd)
REPO=$(cd "$HERE/../.." && pwd)
mkdir -p "$OUT"; OUT=$(cd "$OUT" && pwd)
export E2E_OUT=$OUT E2E_DIR=$HERE E2E_IMAGE=${E2E_IMAGE:-ubique-test-ubique:dev}
SCENARIOS=("$@"); [ ${#SCENARIOS[@]} -eq 0 ] && SCENARIOS=(E1 E2 E3 E4 E5 E6 E7 E8 E9 E10 E11)

if [ -z "${E2E_SKIP_BUILD:-}" ]; then
  echo "building $E2E_IMAGE from $REPO/Dockerfile"
  docker build --label ubique-test=1 --build-arg CARGO_BUILD_JOBS="${CARGO_BUILD_JOBS:-4}" -t "$E2E_IMAGE" -f "$REPO/Dockerfile" "$REPO" > "$OUT/image-build.log" 2>&1 || { echo "image build failed, see $OUT/image-build.log"; exit 1; }
fi

: > "$OUT/summary.txt"
status=0
for s in "${SCENARIOS[@]}"; do
  script="$HERE/scenarios/$s.sh"
  [ -x "$script" ] || { echo "$s: no such scenario" | tee -a "$OUT/summary.txt"; status=1; continue; }
  echo "== $s"
  timeout -s KILL "${E2E_TIMEOUT:-1500}" "$script"
  rc=$?
  case $rc in
    0) r=PASS ;; 2) r="NOT VERIFIED" ;; 137) r="FAIL (timeout)"; status=1 ;; *) r=FAIL; status=1 ;;
  esac
  echo "$s: $r" | tee -a "$OUT/summary.txt"
done
exit $status
