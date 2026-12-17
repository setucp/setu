# Operations

Day-two tasks for a Setu install. Commands run as root unless shown
otherwise. The control plane reads `setu.toml` from its working
directory when one is there, else `/etc/setu/setu.toml`; as root it
reads only `/etc/setu/setu.toml`. Its own commands run as `setu` from
`/etc/setu`.

## What runs where

| Unit | Box | Does |
|---|---|---|
| `setu.service` | control plane | `setu serve`: API, UI, job runner, scheduler; socket `/run/setu/http.sock` |
| `setu-agent.service` | every server | `setu agent run` |
| `caddy-api.service` | every server | Caddy with `/etc/caddy/setu.json`, admin socket `/run/caddy/admin.sock` |
| `setu-nftables.service` | every server | loads `table inet setu`: inbound site ports only on loopback, and no loopback connection from one site to another's port (`nft list set inet setu site_own` lists each running site's `uid . port`) |
| `postgresql.service` | every server | site databases; the control plane's `setu` database on its box |
| `setu-site@<short>.service` | every server | one per site |

Logs: `journalctl -u setu`, `journalctl -u setu-agent`, `journalctl -u
'setu-site@<short>'` (also the site's Logs tab), `journalctl -u
caddy-api`. Health: `setu agent doctor` on a server; `/healthz` and
`/readyz` on the panel.

## The scheduler

`setu serve` runs a scheduler that ticks every minute and:

- enqueues one `backup_site` job (kind `scheduled`) per **running** site
  each night at 03:00 in the control plane's local time zone, offset
  per site by up to ±20 minutes (a hash of the site id) so a server's
  sites do not all dump at once. A site stays due for two hours after
  its time (a control-plane restart around 03:00 does not skip a
  night), and is skipped when its newest scheduled backup is less than
  12 hours older than that day's due time or it already has an active
  job;
- enqueues `delete_backup` jobs for scheduled backups beyond the newest
  7 per site, and for `pre_update`, `pre_restore` and `pre_delete`
  backups older than 30 days. Manual backups are never deleted
  automatically;
- prunes site metrics and OOM kills older than 30 days, finished agent commands older
  than 24 hours (redacting any secrets first) and expired sessions.

If the control plane is down from 03:00 until after the two-hour
window, that night's backups are skipped; the next night catches up.

The control plane's own database has a separate nightly dump, run beside
the scheduler; see *Backing up the control plane*.

## Site backups

Location, on the server that runs the site:
`/var/lib/setu/backups/<short>/<backup_id>/` with `db.dump` (`pg_dump
-Fc` of `site_<short>`) and `dirs.tar.zst` (the manifest's `[backup]
dirs`), owned by `setu`, mode 0750, **not encrypted** and **not copied
off the box** in phase 1. Copy them elsewhere yourself, for example a
nightly `rsync -a /var/lib/setu/backups/ backup-host:setu/<server>/`
as root.

| Kind | Made by | Kept |
|---|---|---|
| `scheduled` | the nightly scheduler | newest 7 per site |
| `manual` | **Backups → Back up now** | until deleted |
| `pre_update` | every update, before the new version is installed | 30 days |
| `pre_restore` | every restore, before it replaces anything | 30 days |
| `pre_delete` | every site delete | 30 days (outlives the site) |

**Restore** (site page → Backups → Restore) takes a `pre_restore`
backup, stops the site, replaces its database (drop, recreate,
`pg_restore`) and swaps its backed-up dirs, starts it and waits for
health. Only backups of the same, still existing site can be restored
from the UI. The backups of a deleted site stay listed under
**Backups** (`GET /api/v1/backups`, `site_id` null) and can be deleted
there; restoring one into a new site is manual (below).

A restore logs in as a member of the site role, not as a superuser (S-H1),
so a dump with an object only a superuser can create (an extension that is
not trusted, installed on the site's database by hand; an event trigger; a
subscription) does not restore: `pg_restore` fails after the database was
replaced and before the dirs are restored, and the restore job fails,
also the automatic one after a failed update. The way out, with a dump
you trust: stop the site; as
`postgres`, drop `site_<short>`, create it again owned by `site_<short>`,
revoke `CONNECT` on it from `PUBLIC`, and create the extension in it; then
run the manual restore script below from the top (`backup`, `dirs`, `umask`,
and `opts` setup included), skipping only the `DROP DATABASE`/`CREATE DATABASE`
block so the extension stays, and filter the archive's TOC to omit only
`COMMENT - EXTENSION` entries before calling `pg_restore` with `-L "$list"`
(removing `"$raw"` and `"$list"` afterwards):

```sh
raw=$(mktemp)
list=$(mktemp)
pg_restore -l "$backup/db.dump" > "$raw"
grep -Ev '^[0-9]+; [0-9]+ [0-9]+ COMMENT - EXTENSION ' "$raw" > "$list"
```

That preserves comments on tables, columns, and other site-owned objects while
skipping comments on the `postgres`-owned extension (re-apply any custom
extension comment as `postgres` afterwards).


```sh
# on the server, after provisioning a new site of the same app (short id NEW).
# Run in a subshell so set -eu stops on failure without closing an interactive shell.
(
set -eu
backup='/var/lib/setu/backups/OLD/<backup_id>'
# Every directory from the app manifest's [backup] dirs (space-separated; set to ''
# if the app backs up no directories). Inspect the archive with:
#   tar --zstd -tf "$backup/dirs.tar.zst" | cut -d/ -f1 | sort -u
dirs='<manifest backup dirs>'

# Verify the backup files exist before stopping the site or replacing the database.
test -r "$backup/db.dump"
[ -z "$dirs" ] || test -r "$backup/dirs.tar.zst"

systemctl stop setu-site@NEW
# Never pg_restore a site's dump as postgres: it is site code (S-H1). Log in
# as a throwaway member of the site role instead, made exactly as the agent
# makes it. The password never reaches a command line (sudo logs commands,
# and every local user reads /proc/<pid>/cmdline): psql reads it on stdin,
# pg_restore from a 0600 password file.
umask 077
# Every superuser session starts like the agent's: the timeouts are off from
# the connection's start (startup options outrank what a site set on its
# database; transaction_timeout exists from Postgres 17), names resolve in
# the system catalog, and the role a site set is reset.
opts='-c statement_timeout=0 -c lock_timeout=0 -c idle_session_timeout=0 -c idle_in_transaction_session_timeout=0'
if [ "$(sudo -u postgres psql -X -At -c 'SHOW server_version_num')" -ge 170000 ]; then
  opts="$opts -c transaction_timeout=0"
fi
# Replace the database before restoring it (matching the managed restore) so
# objects created when NEW was provisioned do not survive alongside the dump.
sudo -u postgres psql -X -q -v ON_ERROR_STOP=1 -d "dbname=postgres options='$opts'" <<'SQL'
SET search_path = pg_catalog, pg_temp; SET ROLE NONE;
DROP DATABASE IF EXISTS site_NEW WITH (FORCE);
CREATE DATABASE site_NEW OWNER site_NEW;
REVOKE CONNECT ON DATABASE site_NEW FROM PUBLIC;
SQL

pw=$(openssl rand -hex 24)
pf=$(mktemp)
rc=0
sudo -u postgres psql -X -q -v ON_ERROR_STOP=1 -d "dbname=postgres options='$opts'" <<SQL || rc=$?
SET search_path = pg_catalog, pg_temp; SET ROLE NONE;
\set pw '$pw'
SELECT format('CREATE ROLE %I', 'setu_restore_NEW')
  WHERE NOT EXISTS (SELECT FROM pg_roles WHERE rolname = 'setu_restore_NEW') \gexec
ALTER ROLE setu_restore_NEW LOGIN NOSUPERUSER NOCREATEDB NOCREATEROLE NOREPLICATION NOBYPASSRLS
  CONNECTION LIMIT 1 PASSWORD :'pw';
SELECT format('ALTER ROLE %I VALID UNTIL %L', 'setu_restore_NEW', now() + interval '1 day') \gexec
GRANT site_NEW TO setu_restore_NEW;
SQL
if [ "$rc" -eq 0 ]; then
  printf '127.0.0.1:5432:site_NEW:setu_restore_NEW:%s\n' "$pw" > "$pf" || rc=$?
fi
if [ "$rc" -eq 0 ]; then
  PGPASSFILE=$pf pg_restore -h 127.0.0.1 -U setu_restore_NEW \
    --no-owner --no-privileges --role=site_NEW -d site_NEW \
    < "$backup/db.dump" || rc=$?
fi

# Always clean up the password file and throwaway role, whether or not pg_restore succeeded.
drop_rc=0
rm -f "$pf" || drop_rc=$?
unset pw
sudo -u postgres psql -X -q -v ON_ERROR_STOP=1 -d "dbname=postgres options='$opts'" <<'SQL' || drop_rc=$?
SET search_path = pg_catalog, pg_temp; SET ROLE NONE;
SELECT format('ALTER ROLE %I NOLOGIN PASSWORD NULL', 'setu_restore_NEW')
  WHERE EXISTS (SELECT FROM pg_roles WHERE rolname = 'setu_restore_NEW') \gexec
SELECT pg_terminate_backend(pid) FROM pg_stat_activity WHERE usename = 'setu_restore_NEW';
SQL
sudo -u postgres psql -X -q -v ON_ERROR_STOP=1 -d "dbname=site_NEW options='$opts'" <<'SQL' || drop_rc=$?
SET search_path = pg_catalog, pg_temp; SET ROLE NONE;
SET default_transaction_read_only = off;
SELECT format('REASSIGN OWNED BY %I TO %I', 'setu_restore_NEW', 'site_NEW')
  WHERE EXISTS (SELECT FROM pg_roles WHERE rolname = 'setu_restore_NEW') \gexec
SELECT format('DROP OWNED BY %I', 'setu_restore_NEW')
  WHERE EXISTS (SELECT FROM pg_roles WHERE rolname = 'setu_restore_NEW') \gexec
DROP ROLE IF EXISTS setu_restore_NEW;
SQL
# Stop if the database restore or role cleanup failed; do not touch dirs or start the site.
if [ "$rc" -ne 0 ] || [ "$drop_rc" -ne 0 ]; then
  exit 1
fi

# Stage and replace each backed-up directory instead of overlaying data/
# (otherwise files created by the fresh site stay behind). Staging beside data/
# keeps it on the same filesystem so mv is a rename; any directory absent from
# the archive was empty at backup time and becomes an empty 0750 directory.
if [ -n "$dirs" ]; then
  stage=$(mktemp -d /srv/setu/sites/NEW/.restore-XXXXXX)
  if ! tar --zstd -xf "$backup/dirs.tar.zst" -C "$stage"; then
    rm -rf "$stage"
    exit 1
  fi
  for d in $dirs; do
    install -d -o setu-site-NEW -g setu-site-NEW -m 0750 "$stage/$d"
    chown -R setu-site-NEW:setu-site-NEW "$stage/$d"
    chmod 0750 "$stage/$d"
  done
  # Swap old copies into $stage first; $stage is removed only after every swap succeeds.
  for d in $dirs; do
    if [ -e "/srv/setu/sites/NEW/data/$d" ]; then
      mv "/srv/setu/sites/NEW/data/$d" "$stage/.old-$d"
    fi
    mv "$stage/$d" "/srv/setu/sites/NEW/data/$d"
  done
  rm -rf "$stage"
fi

systemctl start setu-site@NEW
)
```

The new site has its own generated secrets (for Vyasa,
`VYASA_SECRET_KEY`); data the app encrypted under the old site's key
does not open with the new one, and the deleted site's env is gone with
its row.

## Backing up the control plane

The control plane's state is its Postgres database plus
`/etc/setu/setu.toml`. Both are needed: every site secret in the
database is sealed with `secret_key` from `setu.toml`, and without that
key they cannot be opened.

```sh
sudo -u setu setu backup --out /var/lib/setu/setu-$(date +%F).dump
```

`setu` reads `setu.toml` from the current directory, else
`/etc/setu/setu.toml` when the user running it can read it (root or
`setu`; since 0.1.5, so no `cd /etc/setu` is needed). Run as root
(`sudo setu upgrade`, `sudo setu backup`) it reads only
`/etc/setu/setu.toml`, never a `setu.toml` in the current directory;
`SETU_*` environment variables still override it.

`setu backup --out <file>` runs `pg_dump -Fc` against the configured
`database_url`, passing the password in `pg_dump`'s environment, never
on its command line. Copy the dump **and** a copy of `setu.toml` (it
holds the database password and the secret key: store it like a
private key) off the box.

`setu serve` also dumps the database itself every night at 03:00 (panel
time; if the panel was down then, as soon as it is back) into
`/var/lib/setu/backups/setu/setu-<UTC time>.dump`, keeping the newest
seven. Settings → Panel shows the last successful one; a failed attempt
is shown there too and retried hourly. These copies live on the same box:
still copy them, and `setu.toml`, off it. One backup runs at a time
(`backups/setu/.lock`): `setu backup` during the nightly dump fails with
"another backup is running"; run it again afterwards.

Keep disk headroom on the host: when the disk fills, Postgres can panic
and take the panel down with it. The control plane then answers `/readyz`
with 503 and `database: down` and recovers by itself (or restarts itself
if its pool is stuck) once Postgres accepts connections again.

## Restoring the control plane

On the same box, or a fresh one after `install.sh` with the same
`--panel-host`:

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

On a fresh box the saved `setu.toml` carries the old database
password: either set the role's password to it (`sudo -u postgres psql
-X` with `\set pw '<password>'` then `ALTER ROLE setu PASSWORD :'pw';`
typed on stdin, so it stays off the command line) or put the new
password into the restored file. Agents keep working: their tokens are
in the restored database. Jobs that were running resume from their
stored step once the lease expires.

## Upgrading

On each server, as root:

```sh
setu upgrade                    # the latest release
setu upgrade --version 0.1.5    # a given release
```

`setu upgrade` (0.1.5) downloads the release archive for this machine
and `SHA256SUMS`, refuses a checksum mismatch, and checks the new binary
reports the version asked for. On the control-plane box
(`setu.service` enabled) it then takes a control-plane backup into
`/var/lib/setu/backups/setu/` (the nightly dump's directory and
rotation) and stops if that fails. It installs `/opt/setu/setu`,
restarts `setu.service` (migrations run on boot) and, when enabled,
`setu-agent.service`, and on the control plane waits up to 90 s for
`/healthz`. Upgrade the control plane first, then the other servers.
Older releases are refused (migrations are forward-only) unless
`--allow-downgrade`.

Re-running the installer with the same flags and `--version <new>` still
works and does the same install and restarts, without the backup.

Site apps are updated separately, per site, from the UI. An app
published from a URL follows it: Setu fetches the URL every 6 hours and
publishes any new version, which then appears in each site's Updates
tab. **Check now** on the Apps page checks at once. Sites are never
updated on their own, and a version already published is never
replaced by a check (publish by hand to replace it).

## Locked out of the panel login

Past 50 failed logins for one account in an hour (from two or more
addresses together) the login answers 429 for that account from every
address it has not logged in from in the last 30 days; the operator's
usual address (an IPv6 /64) still logs in. The counter is in memory, so on
the panel host:

```sh
sudo systemctl restart setu          # empties the login limiter
```

If the attack goes on, block its addresses at the proxy or firewall, or log
in from an address the account used recently. `setu operator create
--email <new>` (password from `SETU_OPERATOR_PASSWORD` or stdin) makes
another operator; Setu has no CLI password reset.

## Aliases and noindex

`PUT /api/v1/sites/{id}/aliases` with `{"aliases":[{"host":"old.example.com","mode":"redirect"}]}`
adds hostnames: `redirect` answers 308 to the site's domain, `serve` makes the
site answer on the name as well. Point the alias's DNS at the server first;
Caddy gets its certificate once the name is in a route. `PUT .../noindex` with
`{"enabled":true}` adds `X-Robots-Tag: noindex, nofollow` and a disallow-all
`/robots.txt` (use it on staging). Both queue a route update; both are
rebuilt from the agent's state on reconcile.

## OOM kills and the alert webhook

A site that reaches its memory limit (its override, else its plan's) is killed
by the kernel OOM killer and restarted by systemd 2 s later. The agent reports
each kill with its memory peak; the site's Overview shows **Killed: out of
memory** with the count of the last 24 hours, the time of the newest and its
peak.

To be told, set a webhook in `/etc/setu/setu.toml` and restart `setu serve`:

```toml
alert_webhook_url = "https://ntfy.sh/your-topic"   # or SETU_ALERT_WEBHOOK_URL
alert_webhook_secret = "…"                          # optional; SETU_ALERT_WEBHOOK_SECRET
```

Each kill becomes a JSON `POST` (`X-Setu-Event: site.oom_kill`) with `event`,
`text` (one line, e.g. *Setu: site docs (docs.example.com) on server web1 was
killed: out of memory (peak 512 MiB of 512 MB).*), `site` (`id`, `name`,
`domain`, `url` of its panel page), `server`, `at`, `kills`,
`memory_peak_bytes` and `memory_limit_mb` (the site's memory limit).
`X-Setu-Timestamp` carries the send time in Unix seconds. With a secret, the
timestamp and the body are signed: `X-Setu-Signature: sha256=<hex HMAC-SHA256
of "<X-Setu-Timestamp>.<body>">`; reject a timestamp more than a few minutes
old to refuse replays. A site gets at most one alert an hour (kills in between
are counted in the next), a kill is sent 30 s after it arrives, one older than
24 hours is never sent (so a webhook configured later sends the kills of the
last 24 hours), and a failed `POST` (no redirects followed, 10 s limit) is
retried every 30 s.

## Changing the TLS mode or the panel host

Run `install-system` again with the new settings; it rewrites
`/etc/caddy/setu.json` and applies it through the admin socket, keeping
every site route:

```sh
# switch this server to ACME certificates (drop --tls internal)
setu agent install-system --panel-host setu.example.com --upstream unix//run/setu/http.sock
# or to Caddy's internal CA
setu agent install-system --tls internal --panel-host setu.example.com --upstream unix//run/setu/http.sock
```

Leave out `--panel-host`/`--upstream` on servers that do not host the
panel. On the control-plane box, also record the mode so the wizard's
install command matches (`cd /etc/setu && sudo -u setu setu setting set
tls_internal true|false`). Re-running `setu agent install` is not the
way to do this: it always joins again and needs a fresh join token.
Changing the panel's name also means editing `public_url` in
`setu.toml` (and `systemctl restart setu`), and `panel.host` in
`/etc/setu/agent.toml` (and `systemctl restart setu-agent`) so
reconcile keeps the new route.

## Rotating a server token

Servers → the server → **Rotate token** (owner only) issues a single-use
join token, valid for one hour, and shows it once. The server's status
reads `rejoining` until its agent joins with the new token. The current
server token keeps working until then, so the agent is never cut off by
the rotation itself. On the server, as root:

```sh
setu agent join        # paste the token when asked, or: SETU_JOIN_TOKEN=... setu agent join
```

`setu agent join` reads the control plane from `/etc/setu/agent.toml`,
keeps every other field of it (paths, intervals, the panel route) and
keeps its CA (`ca`) and `insecure` setting unless a flag adds to them;
under `tls internal` the printed command already carries `--ca` for
Caddy's local CA. It restarts the running agent so it uses the new
server token (#8). A lost join response is recovered by running the same
join again with the same token; rotating a second time before the join
replaces the first join token. After the join, the old server token is
invalid.

The procedure replaces the earlier manual SQL update, which could leave
the agent with a token the control plane no longer accepted.

## An unreadable agent state file

`/var/lib/setu/state.json` is the agent's record of each site's port,
domain, aliases and basic auth. When it cannot be read or parsed at a
start (a disk error, a hand edit, a field whose type changed or a value
an older agent does not know, such as a new alias mode) the agent moves
it to `state.json.bad-<unix seconds>`, logs it and starts with an empty
state. Sites keep running and Caddy keeps their routes: reconcile removes
no route of a site whose tree is under `/srv/setu/sites` until a domain
change (`SetRoute` or `RemoveRoute`) records that site's routes again; an
update or rollback in the meantime keeps them too. The agent no longer
repairs those routes, and `setu agent doctor` shows `state-set-aside` as
a warning. Put the file back before changing domains: until then a new
`www.` redirect or alias is checked only against the sites the agent
knows, so it may claim a name a kept route of another site still serves.

To put it back:

1. `systemctl stop setu-agent`.
2. Fix the JSON in the set-aside file (`jq . state.json.bad-<n>` shows
   where it breaks), then `install -o setu -g setu -m 0600
   state.json.bad-<n> /var/lib/setu/state.json`. Merge by hand anything
   the agent recorded since that start (sites created or changed since).
3. `systemctl start setu-agent`, check that `setu agent doctor` passes
   `state-file`, then remove the `.bad-*` file (the `state-set-aside`
   warning stays while it exists).

## Rebuilding a server

Phase 1 has no site move, and backups live on the server itself, so a
server that is lost is recovered only from backups you copied off it.
The procedure below reuses the server's row (its sites keep their ids,
ports and env) and is not covered by the automated tests:

1. Install Ubuntu 24.04 again and copy `/opt/setu/setu` (root:root
   0755) onto it. If the rebuilt server has a new IP or sits behind a
   proxy you control, keep DNS or upstream traffic pointed away from it
   until every site's backup has been restored.
2. Run `setu agent install --control-plane <url> [--tls internal]` with
   a join token from a **new** pending server (Servers → Add server).
   Installing first creates the `setu` system account and
   `/var/lib/setu/backups` (mode 0750).
3. Stop the agent, restore `/var/lib/setu/backups/` from your off-box
   copy, and fix ownership and directory permissions recursively (now
   that the `setu` account exists):

   ```sh
   systemctl stop setu-agent
   # copy your backed-up tree into /var/lib/setu/backups/, then:
   chown -R setu:setu /var/lib/setu/backups
   find /var/lib/setu/backups -type d -exec chmod 0750 {} +
   ```

4. Point the agent at the old server row and start it again: rotate the
   old server's token in the UI (Servers → the old server → **Rotate
   token**), run `setu agent join` with that token (which rewrites
   `server_id` and `server_token` in `/etc/setu/agent.toml`), and then
   run `systemctl start setu-agent` (`setu agent join` only runs
   `systemctl try-restart`, which leaves a stopped agent stopped, so
   recovery jobs cannot reach it until you start it). Remove the
   temporary unused pending server through `DELETE /api/v1/servers/<id>`.
5. Keep each site inaccessible until its backup is restored (**Retry**
   provisions the fresh empty site and installs its Caddy route before
   the separate restore runs). If traffic can already reach this host
   (for example, an in-place reinstall on the same IP), protect each
   site before retrying it: while the site is still `running` or
   `stopped` in the control plane, set temporary **Basic auth** on its
   **Access** tab (unless it already has Basic auth) and wait for the
   route update to finish; `Retry` preserves stored Basic auth on the
   route it installs, so visitors receive `401` instead of reaching the
   empty site. (If a site was already `failed`, Basic auth cannot be
   changed from that status — block inbound site traffic at your
   firewall or upstream proxy until the restore completes.)
6. For each site on the old server: mark it `failed` (`UPDATE sites SET
   status = 'failed', failed_step = 'validate' WHERE id = '<site_id>'`
   in the `setu` database), then **Retry** in the UI. Provisioning
   re-runs from the first step with the same allocations and secrets.
7. Restore each site's newest backup from its **Backups** tab and verify
   the restored site.
8. Once verified, remove any temporary **Basic auth** you added in step
   5 on the **Access** tab, and re-enable DNS, proxy or firewall
   traffic to the rebuilt server.

## Adding servers, cordoning, removing

**Servers → Add server** shows an install command and, separately, a
one-time join token (1 hour). Cordon a server to stop new sites being
placed on it. A server can be deleted only when it has no sites.
