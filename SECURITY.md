# Security policy

## Reporting a vulnerability

Please report security issues privately through GitHub's
[private vulnerability reporting](https://github.com/setucp/setu/security/advisories/new)
for this repository. Do not open a public issue.

You should get an acknowledgement within three days. Fixes for the
current minor release are published as a patch release with a security
note in the changelog; reporters are credited unless they ask not to be.

## What CI checks

Every pull request runs `cargo deny` (advisories, licences, sources), an
OSV scan of `Cargo.lock` and `ui/pnpm-lock.yaml` that fails on a new
High or Critical finding, and `pnpm audit` for the admin UI. CodeQL
scans the TypeScript/JavaScript and workflow files once the pull request
is ready for review (a draft skips it), on every push to `main` and
weekly. Every GitHub Action is
pinned by full commit SHA. An accepted exception is written down with
its reason and an expiry date in `deny.toml` or `osv-scanner.toml`.
On that date a maintainer renews or drops it by hand: cargo-deny has no
expiry, and the OSV check fails only at CVSS 7 or higher, so a lower or
unscored advisory does not fail CI by itself.

## Supported versions

| Version | Supported |
|---|---|
| 0.1.x | yes |

## Scope

In scope: anything that lets a hosted site, an agent process or a
non-owner operator do more than the trust model allows
([docs/TRUST.md](docs/TRUST.md)), secrets exposed where
[docs/SECURITY.md](docs/SECURITY.md) says they are not, and the
installer or helper writing outside the paths it documents.

Out of scope: issues that require already having root on a managed
server or owner access to the panel, and the documented sharing of the
kernel, Postgres instance and loopback services other than the site TCP
ports between hosted sites.
