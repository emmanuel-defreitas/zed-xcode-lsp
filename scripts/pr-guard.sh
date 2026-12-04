#!/usr/bin/env bash
# Checks a pull request's base branch, head branch name and title.
#
#   BASE=dev HEAD=feat/add-parser TITLE='feat: add parser' scripts/pr-guard.sh
#
# Rules:
#   -> dev             head is <type>/<slug>, title is a Conventional Commit
#   -> main            only from dev or release/vX.Y.Z
#   -> <type>/<slug>   stacked PR: base and head are both <type>/<slug>, title is conventional
#   dependabot/*       always passes (its branch and title cannot be renamed)

set -euo pipefail

: "${BASE:?BASE is required}" "${HEAD:?HEAD is required}"
TITLE="${TITLE-}"

TYPES='feat|fix|chore|docs|ci|refactor|test|perf|build|style|revert|ai'
BRANCH_RE="^($TYPES)/[a-z0-9][a-z0-9._-]*\$"
TITLE_RE="^($TYPES)(\\([a-z0-9._/-]+\\))?!?: .+"

die() { echo "::error::$*" >&2; exit 1; }
need_branch() {
  printf '%s' "$2" | grep -Eq "$BRANCH_RE" || die "$1 must be <type>/<slug> with type one of $TYPES (got '$2')"
}
need_title() {
  printf '%s' "$TITLE" | grep -Eq "$TITLE_RE" \
    || die "PR title must read '<type>(scope)!: summary' with type one of $TYPES (got '$TITLE')"
}

case "$HEAD" in
  dependabot/*)
    echo "guard skipped for dependabot: $HEAD -> $BASE"
    exit 0 ;;
esac

case "$BASE" in
  main)
    [ "$HEAD" = dev ] || printf '%s' "$HEAD" | grep -Eq '^release/v[0-9]+\.[0-9]+\.[0-9]+$' \
      || die "main only accepts PRs from dev or release/vX.Y.Z (got '$HEAD')"
    ;;
  dev)
    need_branch "branch" "$HEAD"
    need_title
    ;;
  */*)
    need_branch "stack base" "$BASE"
    need_branch "branch" "$HEAD"
    need_title
    ;;
  *)
    die "$BASE is not a valid base: target dev, main, or a <type>/<slug> branch"
    ;;
esac

echo "guard passed: $HEAD -> $BASE"
