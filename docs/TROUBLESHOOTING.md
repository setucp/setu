# Troubleshooting and FAQ

## First stop: `setu agent doctor`

Run `setu agent doctor` on any managed server (or control-plane box running an agent) to check the server's prerequisites in one table. It exits `1` if any check fails (warnings do not):

```sh
sudo setu agent doctor
```

| Check | What it verifies | Typical fix |
|---|---|---|
| `helper` | `/opt/setu/setu` is a regular file owned `root:root`, mode `0755`, in a root-owned non-group/world-writable directory | Re-install binary with `chown root:root /opt/setu /opt/setu/setu && chmod 0755 /opt/setu /opt/setu/setu` |
| `distro` | `/etc/os-release` names a supported distribution | Use one of the distributions listed in [Install](INSTALL.md) |
| `sudoers` | `visudo -cf /etc/sudoers.d/setu` succeeds | Re-run `setu agent install-system` as root with this server's panel and TLS flags (see [Upgrading](UPGRADING.md)) |
| `site-template` | `/etc/systemd/system/setu-site@.service` exists | Re-run `setu agent install-system` as root with this server's panel and TLS flags (see [Upgrading](UPGRADING.md)) |
| `protected-hardlinks` | Kernel sysctl `fs.protected_hardlinks` equals `1` | Enable via `sysctl -w fs.protected_hardlinks=1` and persist in `/etc/sysctl.d/` |
| `caddy-api` | `systemctl is-active caddy-api.service` is active | `systemctl restart caddy-api` and check `journalctl -u caddy-api` |
| `caddy-socket` | `/run/caddy/admin.sock` responds | Verify `caddy-api.service` drop-in (`--config /etc/caddy/setu.json --resume`) |
| `caddy-tcp-2019` | Nothing listens on `127.0.0.1:2019` | Disable stock `caddy.service` (`systemctl disable --now caddy`) |
| `nftables` | `nft list table inet setu` succeeds | `systemctl restart setu-nftables` |
| `nftables-site-own` | `nft list set inet setu site_own` succeeds | Missing after an upgrade until you run `setu agent install-system` as root with this server's panel and TLS flags (see [Upgrading](UPGRADING.md)) |
| `postgres` | `sudo -n -u postgres psql -X -c 'select 1'` succeeds | Ensure `postgresql.service` is running |
| `postgres-version` | Warns below PostgreSQL 17.6, 16.10, 15.14, 14.19 or 13.22 (CVE-2025-8714, CVE-2025-8715; warning only) | Install your distribution's PostgreSQL minor update |
| `state-file` | `/var/lib/setu/state.json` parses cleanly | Check permissions (`setu:setu 0600`) or inspect JSON syntax |
| `state-set-aside` | No `state.json.bad-*` beside it (warning only) | An unreadable `state.json` was moved aside and the agent started empty; repair and restore it per [Operations](OPERATIONS.md#an-unreadable-agent-state-file) before removing the `.bad-*` file |
| `server-token` | `/etc/setu/agent.toml` holds a non-empty `server_token` | Re-join using `Rotate token` and `setu agent join`, then run `systemctl start setu-agent` if stopped and check `systemctl status setu-agent` |
| `control-plane` | `GET <control_plane>/healthz` returns `2xx` | Check panel `setu.service`, DNS, TLS CA (`--ca` / `/etc/setu/ca.pem`), or firewall |

## Checking logs

- **Control plane:** `journalctl -u setu -n 100 --no-pager`
- **Server agent:** `journalctl -u setu-agent -n 100 --no-pager`
- **Caddy:** `journalctl -u caddy-api -n 100 --no-pager`
- **A specific site:** Open **Sites -> <site> -> Logs**, or run `journalctl -u 'setu-site@<short>' -n 100 --no-pager` on the host.
- **Failed provisioning/update jobs:** Open **Jobs -> <job>** to inspect step-by-step logs. A job reclaimed after a control-plane restart resumes from its saved step cursor; **Retry from failed** creates a new `provision_site` job starting at `validate`.

## Common issues

### Cannot access `/setup` (returns `409 Conflict`) or lost the setup token

- **`409 Conflict`:** An owner operator already exists in the database. `/setup` only runs once; sign in at `/login` instead.
- **Lost token before creating owner:** As `root`, read `/var/lib/setu/setup-token`. If the file is missing and no operator exists yet, `systemctl restart setu` generates a fresh token file on startup.

### Join token failed or connection dropped mid-join

Join tokens (`setu_join_...`) expire after **1 hour** and are single-use. If `setu agent install` gets no HTTP response (a network glitch), it retries once by itself with the same request, which the control plane accepts within **60 seconds**. Running the command again is a new join attempt, and it is refused if the first one went through. After a failed install:

- If the server is still `pending` under **Servers**, delete the pending server via the API (`DELETE /api/v1/servers/{id}` with your session cookie and `-H 'Origin: https://<panel-host>'`; the Servers UI has no delete button), then register it again for a fresh join token: for ordinary servers use **Servers -> Add server**; if the pending server was the setup wizard's control-plane server, re-register it via `POST /api/v1/setup/local-server` (owner session cookie, `-H 'Origin: https://<panel-host>'`, JSON body `{}`) instead so it keeps its control-plane designation and memory reserve for site placement.
- If the server already shows as joined, installation stopped before writing `/etc/setu/agent.toml` or starting `setu-agent.service` (so `setu agent join` cannot complete setup or start the stopped service). First fix the reported error from the failed run (for example, repair or remove an invalid `/etc/setu/agent.toml` — `setu agent install` parses the existing file only after consuming the join token, so retrying before fixing it burns the rotated token on the same error). Then click **Rotate token** on **Servers -> <server>**, unset `SETU_JOIN_TOKEN` (or update it to the new token; a non-empty `SETU_JOIN_TOKEN` takes precedence over stdin), and re-run `setu agent install` with the original flags (`--control-plane`, `--panel-host`, `--ca`, `--tls internal`, etc.), pasting the new join token on stdin and pressing Enter (no prompt is printed).

### Provisioning failed at a step

Open the failed job under **Jobs**, fix the underlying issue (for example DNS not resolving for ACME, wrong health path, or archive `sha256` mismatch), then go to **Sites -> <site> -> Danger** and click **Retry from failed**. Retrying preserves the allocated port, database password, and generated secrets.

### Site shows an HTTPS certificate error with `--tls internal`

Caddy signed the certificate with its private local CA. Copy `/var/lib/caddy/.local/share/caddy/pki/authorities/local/root.crt` from the server and import it into your browser/OS trust store, or switch to ACME once public DNS points at the box (see [Domains and HTTPS](DOMAINS.md)).

### API calls return `403` (`Origin`) or `429` (`rate_limited`)

- **`403`:** Every mutating `/api/v1` request requires an `Origin` header matching `public_url` (`https://<panel-host>`) or `Sec-Fetch-Site: same-origin`. Include `-H 'Origin: https://setu.example.com'` when scripting against the API.
- **`429`:** Setu limits failed logins (and failed secret reveals) to 10 attempts per client IP every 15 minutes. Failed logins are also limited to 50 per account every hour, from all addresses together; an address that account logged in from in the last 30 days is exempt from this second limit. Wait for the limit to pass and verify your password.

### Unsupported OS error during `install.sh` or `setu agent install`

Setu officially targets Ubuntu `22.04`/`24.04`/`26.04` and Debian `12`/`13` (`x86_64` and `aarch64`). To test on a compatible Debian derivative, pass `--force-distro` to apply the Debian 12 package plan.

### `domain is reserved` or `domain already in use` when creating a site

Site domains cannot duplicate another site, `localhost`, `*.localhost`, `localhost.localdomain`, your panel host, or any joined server's hostname, and must be bare hostnames (`example.com`, no `http://`, `:port`, wildcard `*`, or IP address).

## FAQ

**Can Setu run Docker or OCI containers today?**  
Not yet. Phase 1 (`0.1.x`) validates `kind = "image"` in manifests so you can prepare specs, but only `kind = "binary"` can be provisioned. Rootless Podman (`QuadletRuntime`) arrives in Phase 2 (`0.2`).

**Does Setu manage PHP, Python, or Node.js runtimes directly?**  
No. Setu is built for self-contained native executables in Phase 1 and container images in Phase 2, avoiding per-language runtime managers on the host.

**Do backups automatically upload to S3 or another server?**  
No. In Phase 1, site backups (`/var/lib/setu/backups/<short>/`) and control-plane nightly dumps (`/var/lib/setu/backups/setu/`) stay on the local box. Schedule an external copy (`rsync`, `restic`, etc.) off the server, and include `/etc/setu/setu.toml` alongside control-plane dumps.

**Can I move a running site from Server A to Server B?**  
Live cross-server `move_site` and server `drain` are Phase 2 features. Today, stop the old site and its writers before taking a final backup, keep them stopped through cutover, create a new site of the same app on Server B, and copy the backup's folder (`/var/lib/setu/backups/<short>/<backup_id>/`, with `db.dump` and `dirs.tar.zst`) from Server A to Server B as `root`, for example with `rsync -a`. Then, on Server B, restore it manually, with `backup` in the script set to the copied folder, as described in [Operations](OPERATIONS.md#site-backups).

**Is there an API reference inside the panel?**  
Authenticated operators can fetch the live OpenAPI JSON at `/api/v1/openapi.json` (or export it via `setu openapi --out openapi.json`); no Swagger UI is bundled.
