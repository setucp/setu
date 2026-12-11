# Overview

Setu is a self-hosted control panel for single-binary web apps on Linux servers you own. Pick an app, assign a domain and resource plan, and Setu sets up a systemd service, an isolated Postgres database, automatic HTTPS through Caddy, resource limits, and nightly backups from one binary (`setu`).

![The Setu Sites view listing running applications, domains, app versions, server placement, and live resource status](images/img-dashboard-sites.png)

## Who Setu is for

Setu targets two setups using the same codebase:

- **One-box self-hosters:** run the control panel and your sites on a single VPS.
- **Small fleets:** run the control panel on one machine and join additional servers over HTTPS, with no inbound SSH or root credentials stored on the panel.

In Phase 1 (`0.1.x`), Setu runs native compiled binaries (for example Rust, Go, Zig, Bun-compiled executables, or .NET single-file apps). Container images, remote off-box backups, and site migration across servers are planned for Phase 2; see the [Roadmap](ROADMAP.md).

## How Setu works

Setu ships as one static binary (`setu`) with two runtime modes plus a tiny privileged helper:

- **Control plane (`setu serve`):** runs the REST API, embedded web UI, job runner, and nightly backup scheduler backed by its own PostgreSQL database. Behind the installer's Caddy setup, it listens only on `/run/setu/http.sock`.
- **Server agent (`setu agent run`):** runs on each managed server as the unprivileged `setu` user. It never opens a listening port and does not receive SSH connections from the control plane; instead, it long-polls the panel over HTTPS (`GET /agent/v1/commands?wait=30`) for idempotent commands.
- **Privileged helper (`setu helper`):** invoked only through `sudo -n /opt/setu/setu helper <verb> --site <short>` using strict JSON on stdin. It creates per-site Unix users (`setu-site-<short>`), writes root-owned systemd drop-ins and env files, installs SHA-256-verified binaries, and streams backups.

```text
Browser ──HTTPS──▶ Caddy (:443) ──▶ /run/setu/http.sock ──▶ setu serve (Control Plane)
                                                                     ▲
                                                        HTTPS long-poll (/agent/v1)
                                                                     │
Managed server:   Caddy (:443) ──▶ 127.0.0.1:<port> ◀── setu-site@<short>.service
                  nftables blocks inbound 20000–29999                ▲
                  PostgreSQL (one DB + role per site) ◀────── setu agent run
```

## Supported platforms

Setu supports both `x86_64` and `aarch64` (`arm64`) Linux servers:

| Distribution | Architectures | PostgreSQL version | Notes |
|---|---|---|---|
| Ubuntu 26.04 | `x86_64`, `aarch64` | 18 (distribution) | |
| Ubuntu 24.04 | `x86_64`, `aarch64` | 16 (distribution) | |
| Ubuntu 22.04 | `x86_64`, `aarch64` | 16 (PGDG apt repository) | PGDG signing key pinned by SHA-256 |
| Debian 12 | `x86_64`, `aarch64` | 16 (PGDG apt repository) | `sudo` installed automatically if absent |
| Debian 13 | `x86_64`, `aarch64` | 17 (distribution) | |

## Where to go next

1. Install Setu and complete the `/setup` wizard in [Quick install](QUICK-INSTALL.md).
2. Publish a manifest and launch your first app in [Your first site](FIRST-SITE.md).
3. Package your own binary in [App manifests](MANIFEST.md).
4. Review day-two backups, security boundaries, and upgrades in [Backups and operations](BACKUPS.md), [Security and trust](SECURITY.md), and [Upgrading](UPGRADING.md).

## All pages

Guides: [Quick install](QUICK-INSTALL.md), [Your first site](FIRST-SITE.md), [Domains and HTTPS](DOMAINS.md), [Backups and operations](BACKUPS.md), [Upgrading](UPGRADING.md), [Troubleshooting and FAQ](TROUBLESHOOTING.md).

Reference: [Installing](INSTALL.md), [Operations](OPERATIONS.md), [App manifests](MANIFEST.md), [Agents](AGENT.md), [Trust model](TRUST.md), [Security model](SECURITY.md), [Roadmap](ROADMAP.md).
