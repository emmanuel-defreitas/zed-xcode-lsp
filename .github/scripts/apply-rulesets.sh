#!/usr/bin/env bash
# Push .github/rulesets/*.json to GitHub (matched by `name`, so re-running updates in place).
#
#   .github/scripts/apply-rulesets.sh diff    list the rulesets GitHub has: id, name, enforcement
#   .github/scripts/apply-rulesets.sh apply   create or update every ruleset file
#
# Environment:
#   GH_REPO    owner/name (default: current repo)
#   DRY_RUN=1  print the rulesets that would be sent
#
# Needs gh (admin on the repository) and jq. Repository admins bypass every ruleset
# (actor_id 5 in each file), which is how scripts/release.sh pushes its tag.

set -euo pipefail

cd "$(dirname "${BASH_SOURCE[0]}")/../.."
command -v gh >/dev/null && command -v jq >/dev/null || { echo "needs gh and jq" >&2; exit 1; }
REPO="${GH_REPO:-$(gh repo view --json nameWithOwner --jq .nameWithOwner)}"

cmd_diff() {
  gh api "repos/$REPO/rulesets" --jq '.[] | "\(.id)\t\(.name)\t\(.enforcement)"'
}

cmd_apply() {
  local f name id
  for f in .github/rulesets/*.json; do
    name="$(jq -r .name "$f")"
    if [ "${DRY_RUN:-}" = 1 ]; then
      echo "DRY_RUN ruleset '$name' ($(jq -r '.rules | length' "$f") rules)"
      continue
    fi
    id="$(gh api "repos/$REPO/rulesets" --jq ".[] | select(.name==\"$name\") | .id")"
    if [ -n "$id" ]; then
      gh api -X PUT "repos/$REPO/rulesets/$id" --input "$f" >/dev/null
      echo "updated $name"
    else
      gh api -X POST "repos/$REPO/rulesets" --input "$f" >/dev/null
      echo "created $name"
    fi
  done
}

case "${1:-}" in
  diff)  cmd_diff ;;
  apply) cmd_apply ;;
  *)     sed -n '2,12p' "${BASH_SOURCE[0]}" | sed 's/^# \{0,1\}//'; [ -z "${1:-}" ] || exit 2 ;;
esac
