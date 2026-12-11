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
- **Deleted site (manual restore into a new site):** Backups of deleted sites remain listed and deletable under the global backups API (`GET /api/v1/backups`). To restore one into a freshly provisioned site (`NEW` short id) of the same app on the target server:

```sh
# on the server, after provisioning a new site of the same app (short id NEW)
systemctl stop setu-site@NEW
# Never pg_restore a site's dump as postgres: it is site code (S-H1). Log in
# as a throwaway member of the site role instead, made exactly as the agent
# makes it. The password never reaches a command line (sudo logs commands,
# and every local user reads /proc/<pid>/cmdline): psql reads it on stdin,
# pg_restore from a 0600 password file.
umask 077
pw=$(openssl rand -hex 24)
# Every superuser session starts like the agent's: the timeouts are off from
# the connection's start (startup options outrank what a site set on its
# database; transaction_timeout exists from Postgres 17), names resolve in
# the system catalog, and the role a site set is reset.
opts='-c statement_timeout=0 -c lock_timeout=0 -c idle_session_timeout=0 -c idle_in_transaction_session_timeout=0'
[ "$(sudo -u postgres psql -X -At -c 'SHOW server_version_num')" -ge 170000 ] &&
  opts="$opts -c transaction_timeout=0"
sudo -u postgres psql -X -q -v ON_ERROR_STOP=1 -d "dbname=postgres options='$opts'" <<SQL
SET search_path = pg_catalog, pg_temp; SET ROLE NONE;
\set pw '$pw'
CREATE ROLE setu_restore_NEW LOGIN NOSUPERUSER NOCREATEDB NOCREATEROLE NOREPLICATION NOBYPASSRLS
  CONNECTION LIMIT 1 PASSWORD :'pw';
SELECT format('ALTER ROLE %I VALID UNTIL %L', 'setu_restore_NEW', now() + interval '1 day') \gexec
GRANT site_NEW TO setu_restore_NEW;
SQL
pf=$(mktemp)
printf '127.0.0.1:5432:site_NEW:setu_restore_NEW:%s\n' "$pw" > "$pf"
PGPASSFILE=$pf pg_restore -h 127.0.0.1 -U setu_restore_NEW --clean --if-exists \
  --no-owner --no-privileges --role=site_NEW -d site_NEW \
  < /var/lib/setu/backups/OLD/<backup_id>/db.dump
# Run the rest whether or not pg_restore succeeded: the role goes.
rm -f "$pf"; unset pw
sudo -u postgres psql -X -q -c 'ALTER ROLE setu_restore_NEW NOLOGIN PASSWORD NULL'
sudo -u postgres psql -X -q -v ON_ERROR_STOP=1 -d "dbname=site_NEW options='$opts'" \
  -c 'SET search_path = pg_catalog, pg_temp; SET ROLE NONE' \
  -c 'SET default_transaction_read_only = off' \
  -c 'REASSIGN OWNED BY setu_restore_NEW TO site_NEW' \
  -c 'DROP OWNED BY setu_restore_NEW' -c 'DROP ROLE setu_restore_NEW'
# dirs: unpack into /srv/setu/sites/NEW/data/ and give them to the site user
zstd -dc /var/lib/setu/backups/OLD/<backup_id>/dirs.tar.zst | tar -x -C /srv/setu/sites/NEW/data
chown -R setu-site-NEW:setu-site-NEW /srv/setu/sites/NEW/data
systemctl start setu-site@NEW
```

A dump with an object only a superuser can create (an extension that is not trusted, an event trigger, a subscription) does not restore this way; [Operations](OPERATIONS.md#site-backups) has the way out.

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
- **Rotating an agent token (`owner` only):** Click **Rotate token** on **Servers -> <server>**. Setu issues a 1-hour single-use join token and sets the server status to `rejoining`. The existing token continues working until you run `setu agent join` as `root` on that server:

```sh
SETU_JOIN_TOKEN=setu_join_... setu agent join
```

`setu agent join` preserves `/etc/setu/agent.toml` settings (`control_plane`, `--ca`, `--insecure`, panel route, intervals), saves the new token, and runs `systemctl try-restart setu-agent`.

### Rebuilding a lost server

This procedure is not covered by the automated tests. Because Phase 1 has no live site-move feature, recovering a dead managed server requires your off-box copies of `/var/lib/setu/backups/`:

1. Provision a fresh supported Linux host and copy `/opt/setu/setu` (`root:root`, `0755`) onto it.
2. Restore `/var/lib/setu/backups/` (`setu:setu`, `0750`).
3. Create a temporary pending server in **Servers -> Add server**, run `setu agent install --control-plane <url>` on the replacement box, then stop `setu-agent`.
4. Edit `/etc/setu/agent.toml` to replace `server_id` with the **old** server's ID, click **Rotate token** on the old server in the UI, run `setu agent join` with the rotated token, and delete the unused temporary server entry.
5. In the control-plane database, mark each site on that server as `failed` (`UPDATE sites SET status = 'failed', failed_step = 'validate' WHERE id = '<site_id>';`), click **Retry from failed** on each site's **Danger** tab (recreates users, units, DBs, and env with existing ports/secrets), and restore each site's latest backup from its **Backups** tab.

## Managing operators & settings

In **Settings**, owners can add or remove operators (`owner`, `operator`, or `viewer`), reset passwords, inspect the last control-plane backup, and view the last 100 entries in **Recent activity** (`audit_log`). Deleting an operator immediately terminates all of their active sessions; you cannot delete yourself or the last remaining `owner`.
