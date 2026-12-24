# Backups and operations

This guide covers day-to-day server administration: systemd units, logs, automated and manual backups, restoring sites or the control plane, rotating server tokens, and managing operators.

Commands below run as `root` unless shown with `sudo -u setu`. Since `0.1.5`, control-plane CLI commands read `/etc/setu/setu.toml` automatically when run as `root` or `setu` without needing `cd /etc/setu`.

## Systemd services and logs

| Unit | Runs on | Responsibility |
|---|---|---|
| `setu.service` | Control plane | `setu serve`: web UI, REST API, job runner, scheduler (`/run/setu/http.sock`) |
| `setu-agent.service` | Every server | `setu agent run`: long-polls commands, sends 15 s heartbeats, reconciles Caddy |
| `caddy-api.service` | Every server | Caddy server with `/etc/caddy/setu.json` and `/run/caddy/admin.sock` |
| `setu-nftables.service` | Every server | Loads `table inet setu` blocking inbound non-loopback TCP `20000`–`29999` |
| `postgresql.service` | Every server | Hosts site databases (plus the `setu` database on the control-plane box) |
| `setu-site@<short>.service` | Managed servers | One hardened systemd service per site (enabled on start, disabled on stop) |

Inspect logs with `journalctl -u setu`, `journalctl -u setu-agent`, `journalctl -u caddy-api`, or `journalctl -u 'setu-site@<short>'` (also visible on each site's **Logs** tab). Check agent health anytime with `setu agent doctor`.

## Automated nightly scheduler

Every minute, `setu serve` checks scheduled work:

- **Nightly site backups (`03:00` panel local time):** Enqueues a `scheduled` backup for every `running` site, staggered by up to ±20 minutes per site to avoid concurrent I/O spikes. If the panel restarts near `03:00`, sites remain due for a 2-hour window.
- **Retention pruning:** Keeps the newest **7** `scheduled` backups per site, keeps **30 days** of `pre_update`, `pre_restore`, and `pre_delete` backups, and never automatically deletes `manual` backups or backups pinned as a site's reset point.
- **Housekeeping:** Prunes site metrics older than 30 days, completed/expired agent commands older than 24 hours (redacting secrets), and expired sessions.

## Site backups, restore, and scheduled resets

Site backups are stored on the server hosting that site at `/var/lib/setu/backups/<short>/<backup_id>/` (owned by `setu`, mode `0750`) and contain:

- `db.dump`: PostgreSQL custom-format dump (`pg_dump -Fc`) of `site_<short>` (when `[backup] postgres = true`).
- `dirs.tar.zst`: Zstandard-compressed archive of the manifest's `[backup] dirs`.

**Phase 1 limitation:** Site backups are **unencrypted** and remain **on the same server**. Copy them off the server regularly with `rsync`, `restic`, or `borg` (for example `rsync -a /var/lib/setu/backups/ backup-host:setu/<server>/`).

![The site Backups tab showing backup kinds, timestamps, Restore and Use as reset point actions](images/img-dashboard-site-backups.png)

| Backup kind | Triggered by | Retained |
|---|---|---|
| `scheduled` | Nightly scheduler (`03:00` local) | Newest 7 per site |
| `manual` | **Backups -> Back up now** | Until manually deleted |
| `pre_update` | Automatically before each app update | 30 days |
| `pre_restore` | Automatically before a manual restore | 30 days |
| `pre_delete` | Automatically before deleting a site | 30 days (survives site deletion) |

### Restoring a site

- **Same existing site:** Open **Sites -> <site> -> Backups -> Restore**. Setu takes a safety `pre_restore` backup, stops the site, drops and restores its Postgres database, swaps its data directories, restarts it, and verifies `/health`.
- **Scheduled resets (`0.1.4+`):** Useful for public demos or sandboxes. Click **Use as reset point** on any completed backup and pick an interval (`every 15 minutes`, `every 30 minutes`, `hourly`, `every 6 hours`, `daily`, or `weekly`). Scheduled resets skip taking a `pre_restore` backup and lock the pinned backup against pruning or accidental deletion until cleared.
- **Deleted site (manual restore into a new site):** Backups of deleted sites stay listed, and deletable, under the global backups API (`GET /api/v1/backups`). Restoring one into a freshly provisioned site of the same app is a manual procedure on the server. Follow [Operations: Site backups](OPERATIONS.md#site-backups) step by step: it never runs the site's dump as the Postgres superuser, and it says what to do when a dump holds an object only a superuser can create.

Note that a newly provisioned site generates fresh secrets (such as app session/encryption keys), so any application data encrypted with the deleted site's key cannot be decrypted with the new key.

## Backing up and restoring the control plane

The control plane's state consists of **two mandatory pieces**:

1. Its PostgreSQL `setu` database.
2. `/etc/setu/setu.toml`, which holds `secret_key` used to decrypt all sealed `v1:` site secrets in the database.

`setu serve` takes an automatic nightly `pg_dump -Fc` at `03:00` into `/var/lib/setu/backups/setu/setu-<UTC>.dump` (retaining 7 dumps; status and errors appear under **Settings -> Panel**). You can also take an on-demand dump anytime:

```sh
sudo -u setu setu backup --out /var/lib/setu/setu-$(date +%F).dump
```

Always copy **both** the `.dump` file and `/etc/setu/setu.toml` off the control-plane host securely (`setu.toml` contains `secret_key` and `database_url`).

![The Settings page with the signed-in owner and the operators who can sign in](images/img-dashboard-settings-panel.png)

### Restoring the control plane

On the same server, or a fresh server after running `install.sh` with the same `--panel-host`:

```sh
systemctl stop setu
install -o setu -g setu -m 0600 /path/to/saved/setu.toml /etc/setu/setu.toml
sudo -u postgres psql -X -c 'DROP DATABASE IF EXISTS setu WITH (FORCE)' \
  -c 'CREATE DATABASE setu OWNER setu' \
  -c 'REVOKE CONNECT ON DATABASE setu FROM PUBLIC' \
  -c 'GRANT CONNECT ON DATABASE setu TO setu'
sudo -u postgres pg_restore --no-owner --role=setu -d setu < /path/to/setu.dump
systemctl start setu
```

On a brand-new machine, `install.sh` generates a new Postgres role password, whereas your restored `setu.toml` still has the old password. Either update the `database_url` password in `/etc/setu/setu.toml` to match the new host's Postgres role, or update the `setu` Postgres role password via stdin (`sudo -u postgres psql -X`, typing `\set pw '<old_password>'` then `ALTER ROLE setu PASSWORD :'pw';`). Joined agents continue reconnecting seamlessly using the restored database tokens.

## Managing servers & rotating tokens

![The server detail page showing online badge, Rotate token and Cordon buttons, hardware telemetry, and hosted sites](images/img-dashboard-server-detail.png)

- **Cordon / Uncordon:** On **Servers -> <server>**, click **Cordon** to keep existing sites running while preventing new sites from being placed on that machine.
- **Rotating an agent token (`owner` only):** Click **Rotate token** on **Servers -> <server>**. Setu issues a 1-hour single-use join token and sets the server status to `rejoining`. The existing token continues working until you run `setu agent join` as `root` on that server and paste the join token (read from stdin without a prompt):

```sh
setu agent join
```

`setu agent join` preserves `/etc/setu/agent.toml` settings (`control_plane`, `--ca`, `--insecure`, panel route, intervals), saves the new token, and runs `systemctl try-restart setu-agent`.

### Rebuilding a lost server

Phase 1 has no live site move, and backups live on the server itself, so a lost managed server is recovered only from your off-box copies of `/var/lib/setu/backups/`. The procedure reuses the old server's entry, so its sites keep their ids, ports and secrets. It is not covered by the automated tests. Follow [Operations: Rebuilding a server](OPERATIONS.md#rebuilding-a-server).

## Managing operators & settings

In **Settings**, owners can add or remove operators (`owner`, `operator`, or `viewer`), reset passwords, inspect the last control-plane backup, and view the last 100 entries in **Recent activity** (`audit_log`). Deleting an operator immediately terminates all of their active sessions; you cannot delete yourself or the last remaining `owner`.
