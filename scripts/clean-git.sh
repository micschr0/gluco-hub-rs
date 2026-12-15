#!/usr/bin/env bash
#
# Delete local branches whose work is safe and prune stale worktree metadata.
#
# A branch is deleted only when one of these is true:
#   - its tip is an ancestor of origin/main,
#   - its tip is identical to origin/<branch>,
#   - every commit is patch-equivalent to a commit in origin/main,
#   - a merged PR for its head ref has a merge commit in origin/main (squash merge;
#     only with gh available, and gh errors fall back to the rules above).
# main, staging, the current branch and branches checked out in a worktree are
# always kept. Worktrees with uncommitted changes are listed, never removed.

set -euo pipefail

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$REPO_ROOT"

pr_merge_in_main() {
    local br="$1" rows ref oid
    command -v gh >/dev/null 2>&1 || return 1
    if ! rows="$(gh pr list --head "$br" --state merged --limit 20 \
        --json headRefName,mergeCommit \
        --jq '.[] | [.headRefName, (.mergeCommit.oid // "")] | @tsv' 2>/dev/null)"; then
        return 1
    fi
    while IFS=$'\t' read -r ref oid; do
        [ "$ref" = "$br" ] || continue
        [ -n "$oid" ] || continue
        if git merge-base --is-ancestor "$oid" origin/main 2>/dev/null; then
            return 0
        fi
    done <<<"$rows"
    return 1
}

git fetch --prune --quiet
git worktree prune

current="$(git branch --show-current)"
checked_out="$(git worktree list --porcelain | sed -n 's|^branch refs/heads/||p')"

deleted=0
for br in $(git for-each-ref --format='%(refname:short)' refs/heads/); do
    case "$br" in
        main|staging|"$current") echo "keep $br (protected)"; continue ;;
    esac
    if grep -qxF "$br" <<<"$checked_out"; then
        echo "keep $br (checked out in a worktree)"
        continue
    fi

    tip="$(git rev-parse "refs/heads/$br")"
    remote="$(git rev-parse "refs/remotes/origin/$br" 2>/dev/null || true)"
    if git merge-base --is-ancestor "$tip" origin/main; then
        reason="merged into origin/main"
    elif [ -n "$remote" ] && [ "$tip" = "$remote" ]; then
        reason="identical to origin/$br"
    elif [ -z "$(git cherry origin/main "$br" | grep '^+' || true)" ]; then
        reason="all patches already in origin/main"
    elif pr_merge_in_main "$br"; then
        reason="squash-merged PR merge commit is in origin/main"
    else
        echo "keep $br (unmerged or unpushed — check its PR before deleting)"
        continue
    fi

    git branch -D "$br" >/dev/null
    echo "deleted $br ($reason)"
    deleted=$((deleted + 1))
done

echo
dirty=0
while IFS= read -r wt; do
    if [ -n "$(git -C "$wt" status --porcelain)" ]; then
        echo "dirty worktree (kept): $wt"
        dirty=$((dirty + 1))
    fi
done < <(git worktree list --porcelain | sed -n 's/^worktree //p')

echo "$deleted branch(es) deleted; $dirty worktree(s) with uncommitted changes left untouched"
