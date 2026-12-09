# CI conventions

- **Timeouts:** Set `timeout-minutes` on every job. Use 5 minutes for format and static checks, 10 for MSRV, 15 for lint or unit tests, 20 for builds or scans, and 30 for container or multi-arch builds as starting points.
- **Egress:** Prefer `harden-runner` with `egress-policy: block` and explicit endpoints. Document why broader `audit` mode is needed, for example when jobs pull external container images. Typical Rust endpoints are `github.com:443`, `api.github.com:443`, `objects.githubusercontent.com:443`, `index.crates.io:443`, `static.crates.io:443`, `crates.io:443`, and `static.rust-lang.org:443`. Rust caches may also require `*.actions.githubusercontent.com:443` and `*.blob.core.windows.net:443`.
- **Grype:** Keep the `anchore/scan-action` severity cutoff aligned with `fail-on-severity` in [the Grype policy](../../.grype.yaml).
- **zizmor:** Use bare workflow filenames in [ignore rules](../../zizmor.yml).
- **Release tags:** Match the CalVer tags from [the release configuration](../../release.toml). The [release workflow](../../.github/workflows/release.yml) expects tags without a `v` prefix.
- **Test coverage:** The [CI workflow](../../.github/workflows/ci.yml) tests production and minimal features, checks all-feature compilation, and runs container tests on PRs to `main` or `staging`. Cover new production features in the production test matrix and all-feature build; keep container-dependent tests in the integration lane.
- **Tool versions:** Pin installed tools to specific versions and pin GitHub Actions to commit SHAs.
