# Releases and versioning

## Branches

Use squash PRs to `main` for all project work. Verify and review changes before
merging. The former `staging` branch is no longer used. The former `develop`
branch was removed on 2026-06-07; validation runbooks use the `:main` image channel.

## Version policy

`cargo release` manages versions using [release.toml](../../release.toml) and
the release metadata in [gluco-hub/Cargo.toml](../../gluco-hub/Cargo.toml).
CalVer uses `YYYY.MDD.PATCH`: major is the year, minor is the UTC month
without a leading zero followed by the two-digit day (`month * 100 + day`),
and patch identifies same-day releases. For example, 2026-05-11 becomes
`2026.511.0` and 2026-12-30 becomes `2026.1230.0`. Tags omit the `v` prefix.
Pre-releases use `-rc.N`, `-beta.N`, or `-alpha.N`.

The workspace version and both member-package versions in `Cargo.lock` must
match. Let `cargo release` update them together and promote the
`## [Unreleased]` block in [CHANGELOG.md](../../CHANGELOG.md) to a dated heading.
CalVer year changes indicate time, not API stability.

## Release commands

Release from `main` under its protected-branch policy. The release tasks install
the version of `cargo-release` pinned in [Taskfile.yml](../../Taskfile.yml).

```bash
task release:dry    # preview today's CalVer release
task release        # commit, tag, and push today's CalVer release
task release:patch  # commit, tag, and push a same-day hotfix
```

The pre-release hook runs `task check`. Run `task check:full` when the work also
requires the container and dependency gates.

## Images

Main pushes publish the `:main` image. A CalVer tag triggers the
[release workflow](../../.github/workflows/release.yml), which publishes a
multi-architecture image to GHCR. `:latest` follows the highest final release.
See [the container documentation](../../README.md#container) for the tag scheme.
