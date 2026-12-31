# Security Policy

## Supported Versions

gluco-hub-rs is released from `main` using CalVer-on-SemVer tags (`YYYY.MDD.PATCH`) and published as multi-arch container images to GHCR. Security fixes are developed on `main` and included in the next release.

| Version | Supported |
| ------- | :-------: |
| Latest final release (`:latest` / `:stable`) | ✓ |
| `main` (`:main` image, development builds) | ✓ (fixes land here first) |
| Older final releases and pre-release tags | ✗ |

Only the latest final release and the current `main` branch receive security fixes. Older releases are not maintained; upgrade to the latest final tag. See the [container tag table](./README.md#container) for how `:latest`, `:stable`, and immutable tags move.

## Scope

gluco-hub-rs is a data-relay tool for self-hosting enthusiasts. It is **not** a medical device, and it handles health data only for the operator's own use — see [DISCLAIMER.md](./DISCLAIMER.md).

## Auditable Binaries

Published container images and binaries built with `task build-release` embed a dependency list via [`cargo-auditable`](https://github.com/rust-secure-code/cargo-auditable). This lets you audit the artifact directly:

```bash
# Binary built with task build-release
cargo audit bin target/release/gluco-hub

# With grype (container image)
grype ghcr.io/micschr0/gluco-hub:latest

# With trivy
trivy image ghcr.io/micschr0/gluco-hub:latest
```

The embedded data uses < 4 kB and contains crate names + versions only — no paths, URLs, or timestamps. It does **not** prevent supply-chain attacks; use [`cargo-vet`](https://github.com/mozilla/cargo-vet) for that.

## Reporting a Vulnerability

**For non-sensitive bugs** (wrong HTTP status, config parsing errors, unclear messages): [open a GitHub issue](https://github.com/micschr0/gluco-hub-rs/issues). Include the error code (e.g. `LLU003`) and the output of `check-config` if relevant.

**For sensitive issues** (credential leakage, auth bypass, secret exposure in logs): use GitHub's [private vulnerability reporting](https://github.com/micschr0/gluco-hub-rs/security/advisories/new). Do **not** open a public issue.

## What to Include

- `gluco-hub --version` output
- Rust version (`rustc --version`) and OS (or container image tag/digest)
- Steps to reproduce
- Potential impact (e.g. "token visible in structured logs")
- Any relevant config keys (redact actual secret values)

## Response Timeline

We acknowledge sensitive reports within 7 days. This small-team project has no formal CVE process, but we release fixes promptly and credit reporters in the changelog.
