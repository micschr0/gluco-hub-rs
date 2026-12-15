#!/usr/bin/env bash
#
# Self-test for scripts/clean-git.sh: squash-merged branch removal and gh fallback.
set -euo pipefail

repo_root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
tmp="$(mktemp -d)"
trap 'rm -rf "$tmp"' EXIT

export HOME="$tmp/home"
mkdir -p "$HOME" "$tmp/bin"
git config --global user.email "test@example.com"
git config --global user.name "Test"
git config --global init.defaultBranch main

git init --bare --quiet "$tmp/origin.git"
git init --quiet "$tmp/repo"
mkdir -p "$tmp/repo/scripts"
cp "$repo_root/scripts/clean-git.sh" "$tmp/repo/scripts/clean-git.sh"

cat > "$tmp/bin/gh" <<'EOF'
#!/usr/bin/env bash
printf '%s\n' "$*" >> "${GH_LOG:?}"
if [ "${FAKE_GH_FAIL:-0}" = "1" ]; then
    echo "gh: simulated failure" >&2
    exit 1
fi
head_ref=""
prev=""
for arg in "$@"; do
    if [ "$prev" = "--head" ]; then head_ref="$arg"; fi
    prev="$arg"
done
if [ -n "$head_ref" ] && [ "$head_ref" = "${FAKE_PR_HEAD:-}" ]; then
    printf '%s\t%s\n' "$head_ref" "${FAKE_PR_MERGE:-}"
fi
exit 0
EOF
chmod +x "$tmp/bin/gh"

cd "$tmp/repo"
git remote add origin "$tmp/origin.git"
echo base > base.txt
git add base.txt
git commit --quiet -m "base"
git push --quiet -u origin main

git switch --quiet -c feature/squash
echo one > one.txt
git add one.txt
git commit --quiet -m "one"
echo two > two.txt
git add two.txt
git commit --quiet -m "two"
git switch --quiet main
echo one > one.txt
echo two > two.txt
git add one.txt two.txt
git commit --quiet -m "squash feature/squash"
git push --quiet origin main
merge_sha="$(git rev-parse HEAD)"

# The branch must not match the pre-existing ancestor/remote/patch rules.
if git merge-base --is-ancestor feature/squash origin/main; then
    echo "fixture error: branch is an ancestor" >&2; exit 1
fi
if git show-ref --verify --quiet refs/remotes/origin/feature/squash; then
    echo "fixture error: branch was pushed" >&2; exit 1
fi
cherry="$(git cherry origin/main feature/squash)"
if ! grep -q '^+' <<<"$cherry"; then
    echo "fixture error: branch is patch-equivalent" >&2; exit 1
fi

out="$(PATH="$tmp/bin:$PATH" GH_LOG="$tmp/gh.log" FAKE_PR_HEAD=feature/squash \
    FAKE_PR_MERGE="$merge_sha" bash scripts/clean-git.sh)"
if git show-ref --verify --quiet refs/heads/feature/squash; then
    echo "FAIL: squash-merged branch was not deleted" >&2; exit 1
fi
if ! grep -q '^deleted feature/squash (squash-merged PR' <<<"$out"; then
    echo "FAIL: unexpected output: $out" >&2; exit 1
fi
echo "ok squash-merged branch deleted"

# gh failure must fall back to existing rules and keep an unmerged branch.
git switch --quiet -c feature/keep
echo keep > keep.txt
git add keep.txt
git commit --quiet -m "keep"
git switch --quiet main
out="$(PATH="$tmp/bin:$PATH" GH_LOG="$tmp/gh.log" FAKE_GH_FAIL=1 \
    FAKE_PR_HEAD=feature/keep FAKE_PR_MERGE="$merge_sha" bash scripts/clean-git.sh)"
if ! git show-ref --verify --quiet refs/heads/feature/keep; then
    echo "FAIL: branch was deleted when gh failed" >&2; exit 1
fi
if ! grep -q '^keep feature/keep (unmerged or unpushed' <<<"$out"; then
    echo "FAIL: unexpected output: $out" >&2; exit 1
fi
echo "ok gh failure keeps branch"

# A matching merged PR whose merge commit is not in origin/main must not delete.
tip="$(git rev-parse feature/keep)"
out="$(PATH="$tmp/bin:$PATH" GH_LOG="$tmp/gh.log" FAKE_PR_HEAD=feature/keep \
    FAKE_PR_MERGE="$tip" bash scripts/clean-git.sh)"
if ! git show-ref --verify --quiet refs/heads/feature/keep; then
    echo "FAIL: branch was deleted for a non-ancestor merge commit" >&2; exit 1
fi
echo "ok non-ancestor merge commit keeps branch"
