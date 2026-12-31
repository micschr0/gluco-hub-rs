# Support

gluco-hub-rs is a self-hosted relay for CGM data. It is **not a medical device** and must not be used for therapy, dosing, diagnosis, or as a replacement for approved tools — see [DISCLAIMER.md](./DISCLAIMER.md).

## Where to look first

- [README.md](./README.md) — features, quick start, configuration, and container usage
- [docs/OPERATIONS.md](./docs/OPERATIONS.md) — CLI, endpoints, environment variables, and the [troubleshooting table](./docs/OPERATIONS.md#troubleshooting)
- [docs/ARCHITECTURE.md](./docs/ARCHITECTURE.md) — data flow, error codes, and configuration reference
- [docs/VERIFICATION.md](./docs/VERIFICATION.md) and [docs/V3_VALIDATION.md](./docs/V3_VALIDATION.md) — verification and release checks
- [CONTRIBUTING.md](./CONTRIBUTING.md) — development setup and pre-PR checks

## Reporting a bug or requesting a feature

Use the [issue templates](https://github.com/micschr0/gluco-hub-rs/issues/new/choose):

- **Bug report** — reproducible defects, wrong status codes, config errors, unclear messages
- **Feature request** — proposed sources, sinks, or operational improvements that fit the project scope

Include:

- `gluco-hub --version` output
- Deployment method and version (container image tag/digest, or native `rustc --version` and OS)
- Relevant configuration keys with secrets redacted
- Error codes (for example `LLU003`, `NS002`) and `check-config` output where applicable
- Structured logs with credentials, tokens, patient IDs, and glucose readings removed

Never post passwords, API secrets, bearer tokens, patient IDs, or personal health data in a public issue.

## Security reports

Do **not** open a public issue for credential leakage, auth bypass, or secret exposure. Use GitHub's [private vulnerability reporting](https://github.com/micschr0/gluco-hub-rs/security/advisories/new) as described in [SECURITY.md](./SECURITY.md).

## Scope and conduct

This is a small maintainer-led, best-effort project with no support SLA. Issues asking for medical advice or clinical decision features will be closed. Participation is governed by the [Code of Conduct](./CODE_OF_CONDUCT.md).
