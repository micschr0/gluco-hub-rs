## Summary

<!-- What does this change do, and why? Keep it focused. -->

## Changes

<!-- Bullet the main code, config, or documentation changes. -->

## Verification

<!-- List the exact commands you ran and their results. -->

- [ ] `task check` (or `bash scripts/check.sh` without go-task) passed
- [ ] Affected tests / `task check:full` run where applicable (list below)

```text
# paste relevant command output or checks
```

## Checklist

- [ ] I read [DISCLAIMER.md](https://github.com/micschr0/gluco-hub-rs/blob/main/DISCLAIMER.md) and the change fits the project scope (no clinical or medical decision features).
- [ ] User-visible behavior changes have an entry under `## [Unreleased]` in [CHANGELOG.md](https://github.com/micschr0/gluco-hub-rs/blob/main/CHANGELOG.md).
- [ ] Documentation and `config.example.toml` were updated for behavior or config changes.
- [ ] No secrets, tokens, patient IDs, or personal health data appear in code, tests, logs, or this PR.
- [ ] Security-sensitive reports were handled per [SECURITY.md](https://github.com/micschr0/gluco-hub-rs/blob/main/SECURITY.md), not in a public issue.
