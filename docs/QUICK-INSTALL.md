# Quick install

You can install Setu on a single machine (control plane + first managed server) in a few minutes using `install.sh` and the browser setup wizard at `/setup`.

## Prerequisites

- A fresh server running a supported distribution (`Ubuntu 22.04/24.04/26.04` or `Debian 12/13`, on `x86_64` or `aarch64`).
- `root` shell access.
- Ports `80` and `443` reachable from the internet (for ACME HTTPS certificates) or reachable from your network (for `--tls internal`).
- A DNS A/AAAA record pointing your chosen panel hostname (for example `setu.example.com`) to the server's public IP when using public ACME certificates.

You do not need to pre-install PostgreSQL or Caddy; Setu installs and configures both.

## 1. Run the installer

Run as `root` on your control-plane server:

```sh
curl -fsSLO https://github.com/setucp/setu/releases/latest/download/install.sh
bash install.sh --panel-host setu.example.com
```

If you are testing on a server without public DNS and want Caddy to issue certificates from its internal CA instead of ACME:

```sh
bash install.sh --tls internal
```

### Installer flags

| Flag | Description |
|---|---|
| `--panel-host <dns>` | Public hostname for the panel. Caddy obtains an ACME TLS certificate for it unless `--tls internal` is also set. |
| `--tls internal` | Have Caddy issue certificates from its local internal CA. When passed without `--panel-host`, Setu uses the machine's primary IP address. |
| `--version <v>` | Install a specific Setu version (defaults to the latest GitHub release). |
| `--force-distro` | Allow running on an unrecognized Linux distribution using the Debian 12 package plan (prints a notice). |
| `--archive-url <url>` | Custom archive download URL for testing (must be paired with `--sums-url`). |
| `--sums-url <url>` | Custom `SHA256SUMS` URL for testing (must be paired with `--archive-url`). |

At least one of `--panel-host` or `--tls internal` is required. Passing both together creates an internal-CA certificate for that hostname.

### What `install.sh` sets up

1. Verifies root privileges, Linux architecture (`x86_64` or `aarch64`), and supported distribution (`/etc/os-release`).
2. Installs required packages (`sudo`, `gnupg`, `ca-certificates`, `curl`, `postgresql-<N>`, `zstd`, `nftables`). For Ubuntu 22.04 and Debian 12, it adds PostgreSQL's PGDG repository using a pinned SHA-256 signing key.
3. Downloads `setu-<version>-<arch>-unknown-linux-musl.tar.gz` and `SHA256SUMS`, verifies checksums, installs `/opt/setu/setu` (`root:root`, `0755`), and symlinks `/usr/local/bin/setu`.
4. Creates system user `setu`, `/var/lib/setu` (`0750`), and `/etc/setu` (`0755`).
5. Creates PostgreSQL role and database `setu` with a generated password (passed on `psql` stdin, never on argv) and runs `REVOKE CONNECT ON DATABASE setu FROM PUBLIC`.
6. Writes `/etc/setu/setu.toml` (`setu:setu`, `0600`) with `listen = "unix:/run/setu/http.sock"`, `database_url`, a 64-hex `secret_key`, `public_url`, `trusted_proxies = ["127.0.0.1/32"]`, and `data_dir = "/var/lib/setu"`.
7. Runs `setu agent install-system --caddy-only` to install Caddy, write `/etc/caddy/setu.json` with the panel route, and start `caddy-api.service`.
8. Adds `setu` to group `caddy`, creates `setu.service`, runs `setu migrate`, records `tls_internal`, starts `setu.service`, and waits for `https://<panel-host>/healthz`.
9. Prints the setup URL and your one-time setup token from `/var/lib/setu/setup-token`.

Re-running `install.sh` is safe: an existing `/etc/setu/setu.toml` is preserved (unless unreadable or its `public_url` conflicts with your flags). Repeat the flags of the first run, `--panel-host` and, if you used it, `--tls internal`: a re-run without `--tls internal` switches Caddy to ACME certificates and records `tls_internal` as `false`.

## 2. Complete the browser wizard (`/setup`)

Open the printed URL (`https://setu.example.com/setup`) in your browser. If you used `--tls internal`, trust Caddy's local root certificate at `/var/lib/caddy/.local/share/caddy/pki/authorities/local/root.crt` (or accept the warning temporarily).

![The four-step /setup wizard displaying the token input, owner creation, and the generated agent install command](images/img-dashboard-setup-wizard.png)

1. **Token:** Paste the one-time setup token printed by the installer (or read `/var/lib/setu/setup-token` on the server as `root`).
2. **Owner:** Enter your owner email and password. Creating the owner works exactly once and removes `/var/lib/setu/setup-token`.
3. **Server:** The wizard registers a pending entry for this box and shows two separate values: a token-free `setu agent install ...` command and a one-time join token (`setu_join_...`, valid for 1 hour).
4. Run the command as `root` on the server, then paste the join token and press Enter. The command reads the token from stdin without showing a prompt, so the token stays out of your shell history:

```sh
setu agent install --control-plane https://setu.example.com --panel-host setu.example.com
```

If you installed with `--tls internal`, the wizard's command also carries `--tls internal --ca /var/lib/caddy/.local/share/caddy/pki/authorities/local/root.crt`, so that this box's Caddy keeps the internal issuer and the agent trusts it. Run the command exactly as the wizard shows it.

For unattended installs, `setu agent install` also accepts the token in the `SETU_JOIN_TOKEN` environment variable; set it from a secret store or a root-only file, not by typing it on the command line. Within a few seconds, the server sends a heartbeat and the **Done** step confirms your server is **online**.

![The Servers list showing the local control-plane box online with load, memory, and disk telemetry](images/img-dashboard-servers-online.png)

### What `setu agent install` accepts

| Flag | Purpose |
|---|---|
| `--control-plane <url>` | Control-plane base URL (required). Plain `http://` is permitted only for loopback/`localhost` unless `--insecure` is set. |
| `--ca <file>` | PEM root certificate to trust when connecting to the panel (e.g. Caddy's `root.crt` under `--tls internal`); copied to `/etc/setu/ca.pem`. |
| `--tls internal` | Configure this server's Caddy instance to use its internal CA instead of ACME. |
| `--panel-host <host>` | Keep Caddy's `setu-panel` route configured for `<host>` (used on the panel machine). |
| `--upstream <u>` | Panel upstream used with `--panel-host` (default `unix//run/setu/http.sock`). |
| `--config <path>` | Alternate agent config location (default `/etc/setu/agent.toml`). |
| `--insecure` | Allow plain `http://` to a non-loopback control plane (for testing; never disables TLS certificate verification). |
| `--force-distro` | Use the Debian 12 package plan on unrecognized distributions. |

## Running CLI commands as `setu`

Because `/etc/setu/setu.toml` is readable only by `setu` and `root`, run control-plane CLI helpers as `setu` (from `0.1.5` onward, `setu` automatically falls back to `/etc/setu/setu.toml` when no `setu.toml` exists in the current directory):

```sh
sudo -u setu setu backup --out /var/lib/setu/setu-$(date +%F).dump
read -rs pw    # type the new operator's password and press Enter; nothing is shown
printf '%s\n' "$pw" | sudo -u setu setu operator create --email ops@example.com --role operator
unset pw
sudo -u setu setu setting set tls_internal false
```

`setu operator create` accepts `--role owner`, `operator`, or `viewer` (default `owner`), reading the password from `SETU_OPERATOR_PASSWORD` or the first line of stdin.

## Manual installation (without `install.sh`)

If you provision PostgreSQL, systemd, and Caddy yourself:

1. Download the release archive (`setu-<ver>-<arch>-unknown-linux-musl.tar.gz`) and `SHA256SUMS`, verify with `sha256sum -c --ignore-missing SHA256SUMS`, extract `setu` to `/opt/setu/setu` (`0755`), and symlink `/usr/local/bin/setu` (or call `/opt/setu/setu` directly in the steps below).
2. Create a PostgreSQL database and provide either `/etc/setu/setu.toml` (`setu.toml` in the working directory applies only to non-root users; `root` reads only `/etc/setu/setu.toml`) or `SETU_*` environment variables:
   - Required: `SETU_DATABASE_URL`, `SETU_SECRET_KEY` (64 hex characters / 32 bytes), `SETU_PUBLIC_URL`
   - Optional: `SETU_LISTEN` (`<ip>:<port>`, default `127.0.0.1:7000`, or `unix:<absolute-path>` created `0660` for group `caddy`), `SETU_TRUSTED_PROXIES` (comma-separated CIDRs, default `127.0.0.1/32`), `SETU_DATA_DIR` (default `/var/lib/setu`)
3. Run `setu migrate`, start `setu serve` behind Caddy, complete the `/setup` wizard to get the server install command and one-time join token, and run `setu agent install` with those flags and token to join the server.

## Uninstalling

1. **Back up the control plane first if you need to preserve site secrets:** deleting a site removes its row and sealed environment values (which site backups do not include). Before deleting sites, run `sudo -u setu setu backup --out /var/lib/setu/setu-$(date +%F).dump` and copy that dump plus `/etc/setu/setu.toml` off the server securely.
2. Delete every site in the panel (**Sites -> <site> -> Danger -> Delete site**): that stops its service and removes its route, database, role, user and files. Site services run on their own, so removing Setu's files under a running site leaves it running. For a site in `failed` status, deletion proceeds even if its `pre_delete` backup fails and still removes the database and files; if any failed site holds data you want to keep, create and verify a backup first (**Backups -> Take backup**) or copy its database and files off the server manually before deleting it.
3. Open **Jobs** and wait until every `delete_site` job reports `done` (resolving any failed deletion job first). Stopping `setu-agent` before deletion jobs finish interrupts site cleanup.
4. **Copy any remaining backups you want to keep before running the commands below:** the uninstall commands delete `/var/lib/setu` on every server (which holds local site backup directories, nightly dumps, and any manual dumps written under `/var/lib/setu/`) and `/etc/setu/setu.toml` (which holds `secret_key` required to decrypt sealed values in a saved control-plane dump; see [Operations](OPERATIONS.md#backing-up-the-control-plane)). Copy the complete site backup directories (`/var/lib/setu/backups/<short>/<backup_id>/`, containing both `db.dump` and `dirs.tar.zst`) from **every** server, along with `/var/lib/setu/backups/setu/`, any manual dumps under `/var/lib/setu/`, and `/etc/setu/setu.toml`, off the servers securely first.
5. As `root` on each server, remove the services and files:

```sh
systemctl disable --now setu setu-agent setu-nftables caddy-api
nft delete table inet setu
rm -f /etc/systemd/system/setu.service /etc/systemd/system/setu-agent.service \
  /etc/systemd/system/setu-site@.service /etc/systemd/system/setu-nftables.service \
  /etc/sudoers.d/setu
rm -rf /etc/systemd/system/caddy-api.service.d/10-setu.conf /etc/caddy/setu.json
systemctl daemon-reload
rm -rf /opt/setu /usr/local/bin/setu /etc/setu /var/lib/setu /srv/setu
```

Remove the `setu` PostgreSQL database and role, plus the `setu` Unix user, if no longer needed.
