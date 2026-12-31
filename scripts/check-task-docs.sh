#!/usr/bin/env bash
#
# Fail when a public Taskfile task is missing from the docs/DEVELOPMENT.md Commands table.
set -euo pipefail

cd "$(dirname "${BASH_SOURCE[0]}")/.."

# Taskfile entrypoint alias; not a project command shortcut.
allowed_internal=(default)

# Public tasks are those with a desc and without internal: true, like task --list.
public_tasks="$(awk '
  /^tasks:[[:space:]]*$/ { in_tasks=1; next }
  in_tasks && /^[^[:space:]]/ { in_tasks=0 }
  in_tasks && /^  [A-Za-z0-9_.:-]+:[[:space:]]*$/ {
    if (name != "" && desc && !internal) print name
    name=$0
    sub(/^  /, "", name)
    sub(/:[[:space:]]*$/, "", name)
    desc=0
    internal=0
    next
  }
  in_tasks && /^    desc:/ { desc=1 }
  in_tasks && /^    internal:[[:space:]]*true/ { internal=1 }
  END { if (name != "" && desc && !internal) print name }
' Taskfile.yml)"

documented_tasks="$(awk '
  /^## Commands[[:space:]]*$/ { in_section=1; next }
  in_section && /^## / { exit }
  in_section && /^\|/ {
    n=split($0, parts, "|")
    if (n >= 3) print parts[2]
  }
' docs/DEVELOPMENT.md | grep -oE "\`task [A-Za-z0-9_.:-]+\`" | sed -E "s/^\`task (.*)\`\$/\1/" | sort -u || true)"

missing=0
while IFS= read -r task; do
    [ -n "$task" ] || continue
    internal=0
    for allowed in "${allowed_internal[@]}"; do
        if [ "$task" = "$allowed" ]; then
            internal=1
            break
        fi
    done
    [ "$internal" -eq 1 ] && continue
    if ! grep -qxF "$task" <<<"$documented_tasks"; then
        echo "✗ Taskfile task '$task' is missing from the docs/DEVELOPMENT.md Commands table" >&2
        missing=1
    fi
done <<<"$public_tasks"

if [ "$missing" -ne 0 ]; then
    exit 1
fi
echo "✓ all public Taskfile tasks are documented in docs/DEVELOPMENT.md"
