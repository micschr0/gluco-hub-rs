#!/usr/bin/env bash
set -euo pipefail

test "$GITHUB_REF" = refs/heads/test/alpine-native-trial

initial='ci: compare Alpine and Debian native images'
correction='ci: correct Alpine native trial'
case "$GITHUB_RUN_NUMBER:$GITHUB_RUN_ATTEMPT:$CREATED" in
    1:1:true)
        test "$BEFORE" = 0000000000000000000000000000000000000000
        test "$(git rev-list --parents -n1 HEAD)" = "$GITHUB_SHA $SOURCE_SHA"
        test "$(git show -s --format=%B HEAD)" = "$initial"
        ;;
    2:1:false)
        [[ $BEFORE =~ ^[0-9a-f]{40}$ ]]
        test "$(git rev-list --parents -n1 HEAD)" = "$GITHUB_SHA $BEFORE"
        test "$(git rev-list --parents -n1 "$BEFORE")" = "$BEFORE $SOURCE_SHA"
        test "$(git show -s --format=%B "$BEFORE")" = "$initial"
        test "$(git show -s --format=%B HEAD)" = "$correction"
        ;;
    *) echo 'Only the initial run and its lone correction are permitted' >&2; exit 1 ;;
esac

# No prefix exclusions: even a child path under an allowed filename fails.
expected=$(cat <<'EOF'
.github/workflows/alpine-native-trial.yml
scripts/alpine-native-trial/Dockerfile
scripts/alpine-native-trial/compare.sh
scripts/alpine-native-trial/guard.sh
scripts/alpine-native-trial/https-fixture.py
scripts/alpine-native-trial/scan.sh
EOF
)
changed=$(git diff --name-only --no-renames "$SOURCE_SHA" HEAD -- | LC_ALL=C sort)
if [[ $changed != "$expected" ]]; then
    printf 'Unexpected trial paths:\n%s\n' "$changed" >&2
    exit 1
fi

case "$ARCH:$(uname -m):$(docker info --format '{{.Architecture}}')" in
    amd64:x86_64:x86_64|arm64:aarch64:aarch64) ;;
    *) echo 'Docker and runner must use the requested native architecture' >&2; exit 1 ;;
esac
docker version
mkdir -p "$RUNNER_TEMP/native-trial-evidence"
{
    printf 'source=%s candidate=%s arch=%s\n' "$SOURCE_SHA" "$GITHUB_SHA" "$ARCH"
    sha256sum Cargo.lock Dockerfile scripts/alpine-native-trial/Dockerfile
} | tee "$RUNNER_TEMP/native-trial-evidence/inputs.txt" >> "$GITHUB_STEP_SUMMARY"
