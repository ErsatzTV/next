#!/usr/bin/env bash
# Reruns a workflow run's failed jobs while every failed job is one no hosted runner
# picked up (macOS arm64 capacity). Any other failure, or a newer run on the branch, stops it.
#
#   retry-unacquired.sh <run-id>    env: GITHUB_REPOSITORY, GH_TOKEN, MAX_RERUNS, POLL_SECONDS
set -euo pipefail

run="${1:?usage: retry-unacquired.sh <run-id>}"
repo="${GITHUB_REPOSITORY:?}"
max="${MAX_RERUNS:-10}"
poll="${POLL_SECONDS:-60}"

log() { printf '%s %s\n' "$(date -u +%H:%M:%S)" "$*"; }
field() { gh api "repos/$repo/actions/runs/$run" -q "$1"; }

only_unacquired() {
  local attempt=$1 jobs id name msgs
  jobs=$(gh api --paginate "repos/$repo/actions/runs/$run/attempts/$attempt/jobs?per_page=100" \
    -q '.jobs[] | select(.conclusion == "failure" or .conclusion == "cancelled" or .conclusion == "timed_out")
        | "\(.id)\t\(.name)"')
  [ -n "$jobs" ] || { log "no failed jobs"; return 1; }
  while IFS=$'\t' read -r id name; do
    msgs=$(gh api "repos/$repo/check-runs/$id/annotations" -q '.[].message')
    if grep -q 'not acquired by Runner' <<<"$msgs"; then
      log "no runner: $name"
    else
      log "failed for another reason: $name"
      return 1
    fi
  done <<<"$jobs"
}

# a rerun rejoins the run's concurrency group, and pr.yml cancels in progress
superseded() {
  local workflow branch latest
  workflow=$(field .workflow_id)
  branch=$(field .head_branch)
  latest=$(gh api "repos/$repo/actions/workflows/$workflow/runs?branch=$branch&per_page=1" -q '.workflow_runs[0].id')
  [ "$latest" != "$run" ]
}

attempt=$(field .run_attempt)
reruns=0
while :; do
  only_unacquired "$attempt" || exit 0
  if superseded; then log "a newer run exists on this branch"; exit 0; fi
  if [ "$reruns" -ge "$max" ]; then
    echo "::warning::run $run still has no runner after $max reruns"
    exit 1
  fi

  gh api -X POST "repos/$repo/actions/runs/$run/rerun-failed-jobs" >/dev/null
  reruns=$((reruns + 1))
  log "rerun $reruns/$max requested"

  until [ "$(field .run_attempt)" -gt "$attempt" ]; do sleep 10; done
  attempt=$(field .run_attempt)
  until [ "$(field .status)" = completed ]; do sleep "$poll"; done
  if [ "$(field .conclusion)" = success ]; then log "attempt $attempt succeeded"; exit 0; fi
done
