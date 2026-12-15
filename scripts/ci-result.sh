#!/usr/bin/env bash
# The one required check of a workflow: red if any job it needs failed or was cancelled (a skipped
# job is fine: a dispatch that ran a subset, a PR-only job on main). On a push to main it also
# reports which merges this run covers. Main CI never cancels a running run: a push while one runs
# waits, and a newer push replaces the waiting one, so one run covers every merge since the last
# finished run. The summary lists that range so a red main can be bisected.
#
# Env: NEEDS (toJSON(needs)), EVENT, WORKFLOW (file name, e.g. ci.yml), REPO, SHA, RUN_ID,
# GH_TOKEN; GITHUB_STEP_SUMMARY when set.
set -euo pipefail

summary=${GITHUB_STEP_SUMMARY:-/dev/stdout}

failed=$(jq -r 'to_entries[] | select(.value.result == "failure" or .value.result == "cancelled") | .key' <<<"$NEEDS")
skipped=$(jq -r 'to_entries[] | select(.value.result == "skipped") | .key' <<<"$NEEDS" | paste -sd' ' -)
if [[ -n "$failed" ]]; then state=red; else state=green; fi

{
  echo "## ${WORKFLOW%.yml}: $state at ${SHA:0:9}"
  if [[ -n "$failed" ]]; then
    echo
    echo "Failed: $(paste -sd' ' - <<<"$failed")"
  fi
  [[ -z "$skipped" ]] || { echo; echo "Skipped: $skipped"; }
} >>"$summary"

if [[ "$EVENT" == push ]]; then
  # The last run on main that finished with a verdict (cancelled ones were superseded).
  prev=$(gh api "repos/$REPO/actions/workflows/$WORKFLOW/runs?branch=main&event=push&status=completed&per_page=20" \
    --jq "[.workflow_runs[] | select(.id != $RUN_ID) | select(.conclusion == \"success\" or .conclusion == \"failure\")][0] | \"\(.head_sha) \(.conclusion)\"" ||
    true)
  prev_sha=${prev%% *}
  prev_state=${prev##* }
  if [[ -n "$prev_sha" && "$prev_sha" != "$SHA" ]]; then
    commits=$(gh api "repos/$REPO/compare/$prev_sha...$SHA" \
      --jq '.commits[] | "- `\(.sha[0:9])` \(.commit.message | split("\n")[0])"' || true)
    n=$(grep -c . <<<"$commits" || true)
    [[ "$prev_state" == success ]] && prev_state=green || prev_state=red
    {
      echo
      echo "Covers $n merge(s) since ${prev_sha:0:9} ($prev_state):"
      echo
      echo "$commits"
      if [[ "$state" == red && "$prev_state" == green ]]; then
        echo
        echo "Main turned red in this range. Bisect one job at one commit:"
        echo
        echo '```bash'
        for job in $failed; do echo "gh workflow run $WORKFLOW -f job=$job -f ref=<sha>"; done
        echo '```'
      fi
    } >>"$summary"
    if [[ "$state" == red ]]; then
      echo "::error title=main is red::${WORKFLOW%.yml} red at ${SHA:0:9}; $n merge(s) since ${prev_sha:0:9} ($prev_state). Failed: $(paste -sd' ' - <<<"$failed")"
    fi
  fi
fi

[[ "$state" == green ]]
