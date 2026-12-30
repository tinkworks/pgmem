#!/usr/bin/env bash
# Compares the benchmarks (crates/pgmem/benches/suite.rs) of this checkout with those of an earlier commit, in turn on
# one machine, with perf-report at the commit that ci/tools.txt pins. Report only: a slower pgmem exits 0, and a
# comparison that couldn't be made doesn't.
#
#   scripts/perf.sh BASE [CASE...]     CASE: a part of a case's name, as for `cargo bench -p pgmem -- CASE`
#
# PERF_RUNS (8): runs of each side. On fewer, perf-report can't decide on this many times.
set -euo pipefail
cd "$(dirname "$0")/.."
base=$(git rev-parse --verify --quiet "${1:?usage: scripts/perf.sh BASE [CASE...]}^{commit}") || { echo "perf.sh: no commit $1" >&2; exit 2; }
shift
work=$(mktemp -d)
cleanup() {
  # `timeout` signals the script and then its group: a second TERM must not end this half way.
  trap '' TERM
  # Also after a failure or a timeout: what there is so far.
  if [[ -n "${GITHUB_STEP_SUMMARY:-}" && -s "$work/result" ]]; then
    { echo '### Speed since the last nightly run'; echo '```text'; cat "$work/result"; echo '```'; } >>"$GITHUB_STEP_SUMMARY"
  fi
  git worktree remove --force "$work/main" 2>/dev/null || true
  rm -rf "$work"
}
trap cleanup EXIT
trap 'exit 143' TERM

if git diff --quiet "$base" -- crates Cargo.toml Cargo.lock rust-toolchain.toml; then
  echo "perf.sh: nothing that the benchmarks build changed since $(git rev-parse --short "$base")" | tee "$work/result"
  exit 0
fi

# perf-report has no release, so its pin is a commit, built once.
rev=$(awk '$1 == "perf-report" { print $2 }' ci/tools.txt)
tool=$PWD/target/tools/perf-report-${rev:?perf.sh: ci/tools.txt pins no perf-report}
if [[ ! -x "$tool/bin/perf-report" ]]; then
  cargo install --quiet --locked --git https://github.com/tinkworks/perf-report --rev "$rev" --root "$tool" perf-report
fi

git worktree add --quiet --detach "$work/main" "$base"
{
  echo "pgmem at $(git rev-parse --short HEAD) against $(git rev-parse --short "$base"). Each case has two times: its first run, then (#2) the median."
  "$tool/bin/perf-report" run --runs "${PERF_RUNS:-8}" --main "$work/main" --change . -- \
    cargo bench --locked -p pgmem -- "$@"
} | tee "$work/result"
