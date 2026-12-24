# Changelog

All notable changes to Setu. Release notes are cut from the section
matching the tag.

## 0.1.11 — 2026-12-25

### Security

- **A login flood no longer shuts operators out of the panel.** Password
  checks are limited to 4 at a time, and all callers shared one queue, so
  a flood from many addresses could fill it. One of the 4 is now kept for
  addresses the account has logged in from in the last 30 days (an IPv4
  address or an IPv6 /64), with its own queue of 16. All other checks
  share the remaining 3 and a queue of 32. See SECURITY.md.
- **Removing a site checks every directory it reopens.** While it deletes
  a deep directory tree, the root helper closes and later reopens some
  levels. It now compares each reopened level with the one it recorded
  and refuses to go on if a directory was swapped in between.
- **vite 8.4.5 (GHSA-p4f5-76q4-ffq7).** vite builds the panel's UI; it
  does not run on your servers. Other UI development dependencies were
  refreshed too.

### Changed

- **A busy password queue answers 429, not "wrong password".** Login,
  showing an env value and changing your own password answered 401 or 403
  when the queue was full, although the password had not been checked.
  They now answer 429: try again. A login or password change refused this
  way does not count as a failed attempt, up to 5 times per address in 15
  minutes. A refused env reveal still counts, and is written to the audit
  log as `env.reveal_denied`.
- **A new operator's email may not contain whitespace** (spaces, tabs or
  line breaks). This applies to first-run setup, the API and
  `setu operator create`. Existing operators are not changed.

### Fixed

- **A failed site removal no longer frees the site's user id.** If the
  root helper could not open the directory of the site's files or of its
  systemd units, it ignored the error and removed the user anyway. The
  files stayed behind, and a later site could have been given the same
  user id. It now stops with an error and keeps the user; only a
  directory that does not exist is skipped.
- **Site logs no longer start with a systemd "no ExecStart=" error.** A
  new site's log could begin with `Service has no ExecStart=, ExecStop=,
  or SuccessAction=. Refusing.`, written when the server looked at the
  site before its unit was complete. On an existing server, run
  `setu agent install-system` as root after the upgrade to get the new
  unit template. Pass the options the server uses now: `--panel-host`
  and `--upstream` on the panel's server, and `--tls internal` where
  Caddy's internal CA is used (a run without it switches the server to
  ACME certificates).
- **The manual restore and rebuild steps in OPERATIONS.md are
  corrected.** Restoring a site by hand now recreates the database instead
  of restoring over the old one, checks the backup files first, swaps the
  site's directories instead of copying over them, and does not start the
  site if a step failed. Rebuilding a server now installs the agent
  before the backups are copied back, and starts `setu-agent` after the
  join. If you keep your own copy of these steps, replace it.

## 0.1.10 — 2026-12-11

### Added

- **An OOM-killed site shows on its page and can alert you.** The agent
  reads systemd's `oom-kill` results of `setu-site@*` (with the memory
  peak) from the journal and reports them with its heartbeat; before,
  a site killed at its memory limit restarted silently. The site's
  Overview shows *Killed: out of memory* with the 24-hour count, the time
  and the peak. With `alert_webhook_url` set (`SETU_ALERT_WEBHOOK_URL`,
  optional `alert_webhook_secret` for an HMAC-SHA256 signature of
  `X-Setu-Timestamp` and the body), each kill is also a JSON `POST`, at
  most one per site an hour (ntfy, Slack-style
  relays and any HTTP endpoint). See OPERATIONS.md, *OOM kills and the
  alert webhook*. Needs the new agent on each server.

- **A site's limits can be changed after it is created.** `GET` and
  `PUT /sites/{id}/limits` read and set the site's plan and per-site
  overrides (memory, CPU); the panel's site page has a form for
  them that shows the room left on the server and warns when the new
  memory is below the site's 24 h peak. A change runs a
  `limits_update` job: the agent rewrites the unit's drop-in, and its
  `daemon-reload` gives a running site the new memory and CPU at once,
  without a restart (a stopped site takes them on its next start).
  Editing a plan re-applies its limits to every site that follows it,
  and the plan form says how many sites that is. Server capacity counts
  each site's effective memory.

### Security

- **serde_json 1.0.157 (RUSTSEC-2026-0649).** The control plane and
  agent were built with serde_json 1.0.151, which the advisory covers
  (deserializing `RawValue`); the lock file now pins 1.0.157.
- **Security checks in CI.** Every pull request now runs an OSV scan of
  `Cargo.lock` and `ui/pnpm-lock.yaml` (fails on High or Critical;
  exceptions with a reason and expiry in `osv-scanner.toml`),
  `pnpm audit --audit-level high` and CodeQL (JavaScript/TypeScript and
  Actions). Every Action is pinned by commit SHA with read-only
  permissions, and the release workflow no longer uses caches.
  Advisory fixes in what ships: seroval 1.8.2 in the admin UI that
  setu-api embeds (through `@tanstack/router-core`; GHSA-9wx9-5pv9-3349,
  GHSA-f86p-h4j2-7qgj) and rustix 1.1.6 in the binaries
  (RUSTSEC-2026-0486). Build and test tooling only, not shipped: undici
  8.14.0 (jsdom for the UI tests; GHSA-2m5v-pch6-74hx,
  GHSA-4w7w-5xrc-9h26, GHSA-qrxm-fqhp-jwvm, GHSA-xjj6-f33q-929c and four
  medium), zod 4.6.7 (the router code generator; GHSA-mrhx-c7xc-m3w5),
  and through pnpm overrides minimatch 11 (GHSA-c859-jr93-m5j4,
  GHSA-g3hv-75wg-m249) and cross-spawn 7.1.2 (GHSA-ghv9-86vm-4v8m,
  GHSA-m6qr-m48x-3xhh, GHSA-w3gc-668g-rf8f).
  SECURITY.md lists what CI checks.

- **Viewers no longer see operator emails or client IPs in the audit
  log (S-L5, low).** `GET /audit` is still open to viewers, but below
  owner a row has no `ip`, and operator, login and setup rows have no
  `target` (an operator's email or id). The owner sees every field, as
  `GET /operators` is owner-only.
- **Root reads only `/etc/setu/setu.toml` (S-L9, low).** A `setu`
  command run as root no longer reads `setu.toml` from the current
  directory. Before, `sudo setu upgrade` or `sudo setu backup` started
  in a directory another user can write (`/tmp`, a site's data
  directory) took that user's `database_url` and `data_dir`. Other
  users still prefer the current directory's file; `SETU_*` environment
  variables still override.
- **An extra env name may no longer start with `_` (S-I3).** The
  control plane now uses the agent's rule (`^[A-Z][A-Z0-9_]*$`, at most
  128 characters). Before, `_FOO` was accepted and stored, then refused
  by the agent when it wrote the env file, and the site went `failed`.
- **`setu upgrade` installs the binary with mode 0755 whatever root's
  umask is (S-I5).** Under `umask 077` the installed binary was 0700:
  `setu-agent.service` could not start it and the helper refused every
  verb.
- **A published app version can no longer be replaced (S-L3, low).**
  `POST /apps` with a version already in the catalogue and a different
  manifest is refused (409) and changes nothing; with the same manifest
  it is a no-op that answers 200 instead of 201 and leaves the app's
  name and homepage as they are (posted by `url`, that URL still
  becomes the app's followed URL). Before, it silently
  replaced the manifest that sites on that version retry, restore and
  reset from. The `app.publish` audit row now carries the manifest's
  SHA-256 (`hello/0.1.0 sha256:…`), marked `(unchanged)` for a no-op.
- **A site's `www.` name is checked like an alias (S-L4, low).**
  Turning the `www.` redirect on is refused when `www.<domain>` is
  another site's domain (409) or a reserved name: the panel's host,
  localhost or a server's hostname (400). Before, the toggle checked
  only other sites' aliases, so a second Caddy route could shadow a
  site called `www.<domain>`. Creating a site runs the same checks on
  its `www.` name, and a `www.<x>` domain is refused while site `<x>`
  redirects it. A site whose domain already starts with `www.` also
  reserves the `www.` name in front of it (`www.www.<x>`), which is
  harmless.
- **The manifest fetch refuses five more address ranges (S-L12, low).**
  Azure's host agent `168.63.129.16`, `192.0.0.0/24`, Teredo
  `2001::/32`, site-local `fec0::/10` and v4-translated
  `::ffff:0:0:0/96` are now refused like the private ranges.
- **The panel sends browser security headers (S-L14, low).** Every
  control-plane response now carries a `Content-Security-Policy`
  (scripts from the panel only, `frame-ancestors 'none'`),
  `X-Frame-Options: DENY` and `X-Content-Type-Options: nosniff`, and
  `Strict-Transport-Security` when `public_url` is `https`. Before, a
  hosted site on the same domain could frame the panel with the
  operator's session. The theme bootstrap moved from an inline script
  to `/theme-init.js`.
- **Agent heartbeats are bounded (S-L13, low).** A server token could
  post heartbeats without a rate limit, each with tens of thousands of
  metric rows at any timestamp; a row dated in the future was never
  pruned and stayed the "latest" sample. Heartbeats are now limited to
  30 a minute per server and command results to 600 (429 past either),
  at most two metric rows per site on the server plus eight are stored
  from one heartbeat (the rest are skipped with a warning; the heartbeat
  itself still counts), and a row dated more than 5 minutes ahead of or
  1 hour behind the control plane's clock is skipped with a warning.
  Both endpoints check the bearer token before they parse the body.
- **A log page has a byte budget (S-L8, low).** A page of site or host
  logs had a line count but no byte cap (5,000 lines of almost 4 KiB
  could be ~20 MiB), journalctl's whole output was read into memory, and
  every page was written into `state.json` before it was posted. A line
  of 4 KiB or more, which journalctl leaves out of its JSON, now shows
  as `… (a line of about 4 KiB or more is not shown)` instead of
  vanishing; a page ends at 1 MiB of lines or 8 MiB of journalctl
  output with the cursor of the last entry it holds (the next page
  starts right after it), and journalctl is stopped once a page is
  full. Results of read-only commands (`status`, `fetch_logs`,
  `fetch_system_logs`, `inventory`, `cert_status`) are held in memory
  until posted, at most 8, and never written to `state.json`: one lost
  to a restart is not re-posted, and asking again is harmless;
  acknowledging one already dropped from memory does not rewrite the
  file either.
- **Job log streams are capped (S-L6, low).** A viewer could keep any
  number of `GET /api/v1/jobs/{id}/log` tails open, each reading the job
  row every 500 ms from the control plane's ten database connections.
  An operator now holds at most four live tails and the control plane
  sixteen; one more is 429 (the panel retries, then shows the stored
  log). A finished job's log is sent once and is not counted. Site log
  streams were capped with S-M3.
- **Release downloads check every redirect and stop at 2 GiB (S-L1,
  low).** The agent checked only the first URL of a release download;
  redirects were followed to plain http or to any host. Each hop now
  passes the same https-only (loopback http excepted, or `--insecure`)
  check, at most 10 hops, and an archive over 2 GiB is refused by its
  length or while it streams, so a broken server cannot fill
  `/var/lib/setu/downloads`. The sha256 check was already in place.
- **Site roles can no longer connect to `template1` (S-L2, low).** The
  install's `REVOKE CONNECT ... FROM PUBLIC` script closed only the
  `postgres` database (and `setu` when it exists); it now closes
  `template1` too. Other databases that grant `CONNECT` to `PUBLIC` are
  not changed. `setu agent install` runs it on
  a new server; `install-system` does not, so on an existing server run
  it once: `sudo -u postgres psql -c 'REVOKE CONNECT ON DATABASE
  template1 FROM PUBLIC'`.
- **Site units run in a tighter sandbox (S-M1, medium).**
  `setu-site@.service` adds `PrivateDevices`, `ProtectKernelModules`,
  `ProtectKernelLogs`, `ProtectClock`, `ProtectHostname`,
  `ProtectProc=invisible` (a site no longer reads other sites'
  `/proc/<pid>/cmdline`), `RestrictNamespaces`, `RestrictRealtime`,
  `LockPersonality`, `RemoveIPC`, empty capability sets, only
  `AF_INET`/`AF_INET6`/`AF_UNIX` sockets, native system calls only
  (`SystemCallArchitectures=native`) and a `@system-service` syscall
  filter without `@privileged` and `@resources` (a refused call fails
  with `EPERM` instead of killing the process). `MemoryDenyWriteExecute`
  (JIT runtimes) and `ProcSubset=pid` (runtimes size themselves from
  `/proc/meminfo`) are left out on purpose. `setu-agent.service` adds
  `ProtectHome`, `PrivateTmp`, `ProtectKernelTunables` and
  `ProtectControlGroups`. `setu agent install-system` writes the new
  units; a site takes the sandbox on its next start.
- **A site can no longer connect to another site's port (S-M2,
  medium).** The firewall only dropped site ports on other interfaces,
  so a site reached its neighbours on 127.0.0.1 past Caddy's basic auth
  and could forge `X-Forwarded-For` to an app that trusts 127.0.0.1
  (Vyasa does). `table inet setu` now has an `output` chain that drops
  loopback TCP from site users (uid 30000–39999) to 20000–29999, except
  each site's own port: the unit adds `uid . port` to the set `site_own`
  when it starts and deletes it when it stops. The table is now loaded
  with `add` and `flush chain` instead of `delete table`, so re-running
  `install-system` keeps the set. Run `setu agent install-system` after
  upgrading (`setu agent doctor` fails `nftables-site-own` until then):
  the agent brings each drop-in up to date and re-adds every running
  site's element on each reconcile pass, so within `reconcile_secs`
  (300 s) of the new table loading every site reaches its own port
  again without a restart. `site-remove` deletes the user's elements
  itself, so a failed stop cannot leave one for the next site given that
  uid. A unit that is stopping when its element is re-added has the
  element deleted again, and a drop-in whose `nft` line is not the
  template's is refused rather than left as it is. The drop is TCP
  only and matches only new connections, so a site's replies to a
  client port in 20000–29999 pass. The health probe
  no longer follows redirects (S-L7): a site could point the agent,
  which may reach every site port, at a neighbour. A 3xx answer now
  counts as healthy without being followed (before, the probe followed
  it and judged the target's answer).
- **Every superuser script resets what a site set on its database**
  (review of S-H1): after the `search_path` pin it runs `SET ROLE NONE`
  (`RESET ROLE` would go back to a role the database's settings name) and
  turns off `statement_timeout`, `lock_timeout` and, on Postgres 17 and
  later, `transaction_timeout`, so an `ALTER DATABASE ... SET role` or a
  1 ms timeout cannot make the restore cleanup fail.
  The install's `REVOKE CONNECT` script and the manual restore steps in
  OPERATIONS.md start the same way.
- **`setu agent doctor` warns when the server's Postgres is below 17.6,
  16.10, 15.14, 14.19 or 13.22** (CVE-2025-8714, CVE-2025-8715: object
  names `pg_dump` carries into a restore). The new `postgres-version` row
  prints `WARN` and does not fail `doctor`.
- **The login limiter holds against IPv6 clients and rotating addresses
  (S-M5, medium).** An IPv6 client is counted by its /64 (each address
  got its own 10 tries before); each account takes at most 50 failed
  logins an hour from all addresses together; at most 4 argon2 runs go
  at once and more than 32 waiting answer 429 (before, concurrent logins
  could hold the blocking pool's 512 threads, ~9.7 GiB).
  An address (an IPv6 /64) the account logged in from in the last 30
  days is exempt from the account limit, so others cannot lock the
  operator out there; the account table is keyed by a SHA-256 digest of
  the email (a 2 MB email no longer takes 2 MB). An email that finds an
  operator is counted in a table that never evicts (one entry per
  operator at most); any other email goes in a table capped at 10,000
  keys that evicts the one with the fewest failures first, so no flood of
  junk emails resets an operator's count. The 30-day address list counts
  each address once.
- **Job steps are no longer starved by a viewer's read-only requests
  (S-M3, medium).** Live site-log streams and certificate checks shared
  the server's command queue and 600-polls-a-minute budget with job
  steps; enough of them made every `stop`, `switch_version` or `restore`
  on that server time out. Job commands are now delivered before
  read-only ones (migration 0010 adds `agent_commands.read_only`); an
  agent poll that delivers a command no longer counts against the limit
  (only polls of an empty queue do); log fetches and certificate checks
  expire after 15 s instead of 2 minutes; and `GET
  /api/v1/sites/{id}/logs` allows 4 open streams per operator and 8 per
  server (429 past either). The Logs tab says when its stream was refused
  and retries after 10 s.
- **Superuser scripts turn every timeout off when they connect.** A site
  that set a 1 ms `transaction_timeout` on its database (Postgres 17+)
  could end a cleanup's session before its first `SET` ran; the
  timeouts now go in the connection's startup options, which outrank a
  database's settings. The agent reads `server_version_num` once to know
  whether `transaction_timeout` exists (Postgres 17+); it never guesses
  the version from an error message, which a non-English server
  translates.
- **`setu upgrade` and `sudo setu backup` no longer follow a symlink in
  the backup directory (S-M4, medium).** Root dumped the control plane
  into `<data_dir>/backups/setu`, which `setu` owns, then `chown`ed the
  dump by path: `setu` could swap the finished dump for a symlink to
  `/opt/setu/setu` and own the program its sudoers rule runs as root, or
  swap the `.partial` so `pg_dump` overwrote any file. The dump is now
  created in an open directory handle with `O_EXCL | O_NOFOLLOW`,
  written by `pg_dump` to stdout (no `-f`), handed to the directory's
  owner with `fchown` and renamed with `renameat`; a dump whose name was
  swapped while it ran fails and is removed. The directory itself is
  reached from `data_dir` one level at a time (`openat` with
  `O_NOFOLLOW`, `mkdirat` and `fchown` for a level it makes), and the
  lock, the prune and the cleanup use that handle, so a symlink at
  `backups` or `backups/setu` is a recorded failure, not a path into
  another directory.
- **Removing a site no longer fails on a deep directory tree, and in
  most cases does not free the uid while the site's files remain (S-L15,
  low).** `site-remove` walked the
  site tree with one open directory per level, so a tree deeper than the
  file-descriptor limit failed with `EMFILE`; it now keeps at most 64
  open and removes the tree before the site user, so a failed removal
  leaves a site that still owns its files and can be retried. One case
  is still open: if the sites directory itself cannot be opened, the user
  is removed without walking the tree (a fix is planned for 0.1.11). A backup
  refuses a tree more than 256 levels deep and names the directory.

### Fixed

- **Sites run with two glibc malloc arenas** (`Environment=MALLOC_ARENA_MAX=2` in
  `setu-site@.service`). With glibc's default of eight arenas per core, a
  multi-threaded site keeps memory it has freed in per-thread arenas: a Vyasa
  docs site syncing 1,300 pages went from about 100 to 231 MiB of anonymous
  memory and stayed there, and one with 2,000 pages was OOM-killed at its
  512 MiB limit. With two arenas the same sync peaked at 94 MiB. A site's own
  env file can still set another value. Existing servers get it by running
  `setu agent install-system` again and restarting the sites.

- **An unreadable `state.json` no longer takes every site offline
  (S-L11).** The agent started with an empty state and its first
  reconcile removed every site route, then the next save wrote the empty
  state over the old file. The file is now moved aside to
  `state.json.bad-<unix seconds>` and kept, reconcile keeps the routes of
  any site whose tree is still under `/srv/setu/sites` (also after an
  update or rollback of that site, until a domain change records its
  routes again), and
  `setu agent doctor` warns (`state-set-aside`) while such a file exists.
  Repair it as in OPERATIONS.md ("An unreadable agent state file").

## 0.1.9 — 2026-12-01

0.1.8 was never tagged or released; this release follows 0.1.7.

### Security

- **A restore no longer runs a site's database dump as the Postgres
  superuser (S-H1, high).** `pg_restore` ran as `postgres` with
  `--role=site_<short>`; a function in the site's own dump (a `CHECK`, a
  domain or a generated column, run during `COPY`) could `RESET ROLE` and
  act as the superuser of the Postgres every site on the server shares,
  on any restore, including the automatic one after a failed update. It
  now runs as `setu` and logs in over TCP as `setu_restore_<short>`, a
  role made for that one restore (random password in a 0600 password
  file) whose only privilege is membership in the site role, and dropped
  after (locked first, so a role that cannot be dropped cannot log in).
  Grants in a dump are no longer restored (`--no-privileges`).
  The sudoers rule no longer allows `pg_restore` as `postgres`; `setu
  upgrade` does not rewrite `/etc/sudoers.d/setu`, so run `setu agent
  install-system` once on each server to drop the old line (it gives
  nothing `psql` as `postgres` does not), with the server's own flags:
  `--tls internal` where it uses Caddy's internal CA (a run without it
  switches the server to ACME certificates), and on the control plane
  `--panel-host`/`--upstream` as at install
  ([OPERATIONS.md](docs/OPERATIONS.md#changing-the-tls-mode-or-the-panel-host)).
  The manual restore in OPERATIONS.md follows the same pattern and keeps
  the password off every command line.
- **A dump with an object only a superuser can create no longer
  restores** (an extension that is not trusted and was installed by
  hand, an event trigger, a subscription): `pg_restore` fails after the
  database was replaced, also in the automatic restore after a failed
  update. OPERATIONS.md ("Restore") has the manual way out.

### Fixed

- **An unreadable log answer from an agent is an error.** `GET
  /servers/{id}/logs` answered an empty page with no cursor, so the Logs
  tab polled again from the newest lines and showed them as new; it now
  answers 502, and a quiet journal keeps the caller's cursor. The site
  log stream ends with an `error` event instead of polling on in silence.

- **The sites list no longer hangs on a large metrics history.** The
  latest-metrics lookup read every sample of every listed site (8-10 s
  with 30 days of per-minute samples); it is now one backward primary-key
  read per site. The list also returns without metrics if they take
  longer than 2 s (Postgres cancels the query, so it cannot hold a pool
  connection), and the panel shows an error with a Retry button
  (and gives up after 15 s) instead of a permanent loading skeleton.

### Added

- **Panel UI for the 0.1.7 APIs.** The site Overview tab has a
  certificate card (state, issuer, expiry, a retry that follows its route
  job); each server has a Caddy/agent log view (cursor polling, pause);
  the new-site form runs the DNS pre-check on the domain; the Access tab
  edits the site's extra hostnames (redirect or serve each, the DNS
  pre-check per name, saved as one list) and turns noindex on or off
  (asking first). Viewers see the certificate, hostnames and noindex
  setting read-only; the service logs are for operators and owners.

## 0.1.7 — 2026-11-23

### Added

- **Caddy and agent logs per server.** `GET /api/v1/servers/{id}/logs?unit=caddy|agent`
  (operator and above) returns a page of that service's journal as
  `{lines, cursor}`; pass the cursor back to read what follows (polling,
  not SSE). New read-only `fetch_system_logs` agent command: the unit is
  one of a fixed set (`caddy.service`, `setu-agent.service`), never a
  string from the wire. The agent must be 0.1.7 too; an older agent
  answers 502.
- **Certificate status per site.** `GET /api/v1/sites/{id}/certificate`
  reads the certificate Caddy serves for the site's domain (a local TLS
  handshake by the agent, new read-only `cert_status` command) and
  reports `pending` (none, or only Caddy's own), `valid`, `expiring`
  (under 14 days), `expired` or `unknown`, with issuer, validity and days
  left. `POST …/certificate/retry` (operator) queues a route update so
  Caddy attempts issuance at once, without a restart. Nothing is stored.
  The agent must be 0.1.7 too; an older agent answers `unknown`.
- **Site aliases.** `PUT /api/v1/sites/{id}/aliases` takes extra hostnames
  for a site (at most 10), each `redirect` (308 to the site's domain,
  keeping the path) or `serve` (the site answers on it too); `GET` lists
  them. A host that is another site's domain or alias is refused with 409.
  An alias that names the site's `www.` host replaces the automatic `www`
  redirect for that name. Stored in a new table with a `route_update` job.
- **Per-site noindex.** `PUT /api/v1/sites/{id}/noindex` with
  `{"enabled": true}` makes the site's route send `X-Robots-Tag: noindex,
  nofollow` on every response and answer `/robots.txt` with a disallow-all
  file (before basic auth and the app, which cannot override it). Meant
  for staging sites; off by default, so an upgrade changes no site. `GET`
  shows the option. A change is stored with a `route_update` job.
- **Domain pre-check.** `GET /api/v1/domain-check?domain=…&server_id=…`
  (operator and above) reads DNS before a site is provisioned and says
  whether Caddy can get a Let's Encrypt certificate: the name resolves,
  its A/AAAA records are the server's public address, Cloudflare's proxy
  is flagged (a warning, not a failure) and a CAA record that leaves out
  `letsencrypt.org` is an error. It stores nothing and queues no job.
- **Per-site HTTP basic auth.** `PUT /api/v1/sites/{id}/basic-auth` with a
  user name and password puts a login in front of one site; `DELETE`
  removes it and `GET` shows the user name. Caddy enforces it on the
  site's route. Only a bcrypt hash is stored, and no response or log
  carries the password or the hash. A change is stored together with a
  `route_update` job (a change refused with 409 stores nothing) and leaves
  the site's status alone. Every response carries `route.status`:
  `applying` while the job runs, `applied` once Caddy has the setting, and
  `failed` when the last change did not reach Caddy (the route may still
  have its previous setting, whatever `basic_auth` says). Setting the
  credentials again retries a failed change; `DELETE` retries a failed
  removal. Finished `set_route` agent commands keep the user name but not
  the hash.
- **Access tab on the site page.** Shows whether the site asks for a
  password and under which user name, and whether that is in force yet
  (a failed change is shown with its error and how to retry); operators
  set, replace or remove the credentials there (checked in the browser by
  the same rules as the API: user name of letters, digits and `._-`,
  password of 8 to 72 bytes without control characters). Viewers see the
  state only.
- **`www.` redirect for apex domains.** A site on `example.com` also serves
  `www.example.com`: Caddy fetches its certificate and answers `301` to
  `https://example.com{uri}`. It is a per-site setting: on for sites
  created from 0.1.7, off for existing sites (nothing changes on upgrade);
  `PUT /api/v1/sites/{id}/www-redirect` with `{"enabled": bool}` turns it on
  or off through a `route_update` job (API only for now; the panel has no
  switch yet), and `SiteOut` shows `www_redirect`. The agent treats a site
  without the setting as off, so upgrading changes no existing site.
  A subdomain or a `www.` name gets no redirect (the apex check is a
  two-label rule plus `co.uk`-style second levels, not the public suffix
  list), and neither does an apex whose `www.` name is itself a site on the
  same server.

### Fixed

- **The database pool recovers after a Postgres crash (#16).** Connections
  are checked on every use, idle ones are recycled, and an acquire gives up
  after 10 s. `/readyz` answers 503 with `database: down` and the cause
  (it used to be a bare 500). If the pool stays dead for two minutes while
  Postgres answers on a new connection, `setu serve` exits and the service
  manager restarts it; while Postgres itself is down it keeps trying. The
  watchdog counts its own probes, so `/readyz` polling cannot shorten it, and
  `/readyz` names a category (`timeout`, `connection refused`,
  `authentication`, `other`), not the raw database error.
- **The nightly self-backup survives a database error and says so (#14).**
  The log names the database error, the loop backs off (up to about ten
  minutes), warns once after five failures, and writes a note into
  `last_outage` (Settings → Panel, apart from `last_error`, so the dump that
  follows recovery does not erase it) when the database is readable again.
  A lock that cannot be taken is a failed attempt in `last_error`.
- **A manual and a scheduled backup no longer collide (#15).** `setu backup`,
  the nightly dump and the upgrade's dump share one lock
  (an `flock` on `<data_dir>/backups/setu` itself, so no lock file can be
  owned by root): the second one fails with "another backup is running"
  (the nightly one waits for its next tick). `setu backup` writes
  `<out>.partial` (0600) and renames it on success; a failed run leaves an
  existing `<out>` alone and prints `pg_dump`'s own message.

## 0.1.6 — 2026-10-23

### Fixed

- **Site logs are plain text.** The agent strips terminal escape sequences
  (colours, cursor moves, window titles) from each journal line, so an app
  that colours its logs under systemd no longer fills the Logs tab with
  `ESC[32m` noise.
- **Apps page on phones.** A followed manifest URL no longer widens the
  app card past the screen, which made the whole page scroll sideways.

### Security

- tokio 1.54.1 and ctutils 0.4.5 (RUSTSEC-2026-0385, RUSTSEC-2026-0386).

## 0.1.5 — 2026-10-21

Spec: `docs/specs/2026-10-21-setu-0.1.5-design.md`.

### Added

- **Apps follow their manifest URL.** An app published from a URL is
  checked again every 6 hours, and any new version is published, so it
  appears in each site's Updates tab without publishing it again by hand.
  Sites are never updated on their own, and a check never replaces a
  version that is already published. The Apps page shows the URL and the
  last check, with **Check now** and **Stop following**. The API is
  `POST /api/v1/apps/{id}/check` and `DELETE /api/v1/apps/{id}/source`,
  and `AppOut` gains `source`.
- **`setu upgrade [--version <ver>]`.** Run as root, it upgrades this
  server to a release (the latest by default). It verifies the checksum,
  backs up the control plane, installs the binary, restarts `setu` and
  `setu-agent`, and waits for `/healthz`. Older releases are refused
  unless `--allow-downgrade`.

### Changed

- `setu` reads `/etc/setu/setu.toml` when the current directory has no
  `setu.toml`, so `setu backup` and `setu upgrade` work from any
  directory.

### Migrations

- `0004_app_sources.sql` (forward-only): the `app_sources` table.

## 0.1.4 — 2026-10-20

Spec: `docs/specs/2026-10-20-setu-0.1.4-design.md`.

### Added

- **Extra env variables.** On a site's Env tab, **Add variable** sets a
  variable the app's manifest does not declare (for example a demo or
  trusted-key switch). It can be secret, in which case it is sealed and
  masked. It can be edited or removed, and it survives updates. If a later
  version declares the same name, the manifest's rule takes over. `PUT
  /api/v1/sites/{id}/env` gains `extra` and `remove`. Reserved names
  (`PATH`, `LD_*`, `SETU_*`, systemd's) are refused.
- **Scheduled resets.** On the Backups tab, **Use as reset point** restores
  that backup every 15 minutes up to weekly. This is useful for public
  demos and sandboxes. A reset takes no safety backup, and the reset point
  is never pruned or deleted while the schedule stands. The API is `GET`,
  `PUT` and `DELETE /api/v1/sites/{id}/reset`.

### Migrations

- `0003_site_resets.sql` (forward-only): the `site_resets` table.

## 0.1.3 — 2026-10-15

### Platforms

- Ubuntu 26.04 (resolute) on x86_64 and aarch64, with the distribution's
  PostgreSQL 18. The installer, `setu agent install` and the CI
  installer matrix cover it.

## 0.1.2 — 2026-10-10

Platform reach only (spec `docs/specs/2026-10-10-setu-0.1.2-design.md`):
nothing about how Setu works changes.

### Platforms

- aarch64 (64-bit ARM): every release ships `setu-<ver>-aarch64-unknown-linux-musl.tar.gz`
  next to the x86_64 archive, built natively; `install.sh` picks the
  archive from the machine type.
- Ubuntu 22.04 and 24.04, Debian 12 and 13, on x86_64 and aarch64. The
  installer and `setu agent install` read `/etc/os-release`; PostgreSQL
  16 comes from the PGDG apt repository where the distribution has no
  16 (Ubuntu 22.04, Debian 12; the key is pinned by SHA-256), 17 on
  Debian 13. Other distributions are refused unless `--force-distro`,
  which uses the Debian 12 plan and says so.
- Provisioning and updates refuse a manifest that has no binary for the
  server's architecture (a `validation` error that names the app and
  the server's target);
  the site create request is refused early with a 400.

### Upgrading

- On a panel box: `install.sh --version 0.1.2` with the original flags;
  the installer restarts `setu` and the local agent only when the
  binary changed.

## 0.1.1 — 2026-10-10

Follow-ups from the first release (spec
`docs/specs/2026-10-10-setu-0.1.1-design.md`, issues #2–#10).

### Manifests

- Raw single-binary releases: a `run.binary` target may say
  `format = "binary"`; the helper verifies the download and installs it
  as `bin/<version>/<exec>` mode 0755 (`exec` is one file name). The
  sample manifests (Miniflux, hello-axum) use it.

### Upgrading

- On a panel box: `install.sh --version 0.1.1` with the original flags;
  the installer restarts `setu` and the local agent only when the binary
  changed. Re-running `setu agent install` is not needed.

### Panel

- Owners can delete an operator in Settings → Operators (#2). The
  owner cannot delete themselves or the last owner; the deleted
  operator's sessions end at once.

- The sites list carries each site's newest metric sample (one
  query); Memory and Disk show `used / limit` with the Limits tab's
  bars (#3).

- The site overview links the app's admin page next to the domain,
  from the manifest's `admin_path` (`admin_url` on `GET /sites/{id}`,
  `null` when the path is not absolute) (#4).

### Agent

- Heartbeats measure each site's data directory (`du`) at most every
  ten minutes; memory and CPU are still read every beat. The helper's
  `unit show` takes `data_bytes: false` to skip the walk (#5).

### Control plane

- Nightly self-backup: `setu serve` runs `pg_dump -Fc` of its own
  database into `<data_dir>/backups/setu/`, keeps seven, and Settings →
  Panel shows the last successful one (`GET /api/v1/panel/backup`) (#9).

- Server token rotation: `POST /api/v1/servers/{id}/rotate-token` (owner)
  issues a single-use join token and marks the server `rejoining`; the
  old token keeps working until `setu agent join` runs with the new one
  (#8). `setu agent join` re-joins without `--control-plane` (it reads
  agent.toml), keeps the other settings and restarts the agent.

- `GET /api/v1/apps/{id}/versions/{version}/prompts` lists a version's
  prompt variables (`name`, `label`, `secret`; never a value). The update
  dialog asks one labelled field per prompt instead of `NAME=value`
  lines (#7).
- A deleted site's jobs keep their rows (`jobs.site_id` becomes NULL,
  migration `0002`), so the delete job ends `done` with its log in Jobs
  and the runner no longer logs `not_found` after a delete (#6).

### Internal

- Workspace lints: `clippy::pedantic`, `unwrap_used`, `expect_used` as
  warnings; CI runs clippy with `--all-features` and fails on any
  warning (#10).

## 0.1.0 — 2026-10-10

First release (MVP): a control panel for single-binary web apps on
Ubuntu 24.04 x86_64 servers you own. Design: spec revision 4
(`docs/specs/2026-10-09-setu-design.md`).

### Fixed before release

- `install_system` now sets `caddy:caddy 0750` on `/var/lib/caddy` with
  `install -d`, so a pre-existing directory (a mounted volume, a
  re-install) no longer leaves Caddy unable to write its internal CA
  and autosave (found deploying the panel into a container).

### The binary

- One binary, `setu`: `serve` (control plane), `agent
  run|install|install-system|join|doctor`, `helper <verb>` (the
  privileged helper, run only through `sudo -n`), `migrate`, `operator
  create`, `backup`, `setting set`, `openapi`.
- Releases are x86_64 musl static only: one archive, `install.sh` and
  `SHA256SUMS` per GitHub release, built without test features. No
  aarch64 build and no container image until phase 2.

### Control plane

- REST API under `/api/v1` with an embedded React UI: setup wizard,
  sites, servers, apps, plans, jobs, settings. The OpenAPI document is
  at `/api/v1/openapi.json` for logged-in operators; there is no
  Swagger UI.
- One-time setup token: written to `/var/lib/setu/setup-token` on the
  first boot without operators (again if the file is lost) and required
  to create the owner, exactly once.
- Operators with roles `owner` > `operator` > `viewer`, argon2id
  passwords, sessions in Postgres (cookie `setu_session`, sliding 7
  days, ended on logout and password change), a login rate limit of 10
  failures per IP per 15 minutes, and an audit row for every mutation.
- Every mutation, login and setup included, needs `Origin` equal to
  the panel URL or `Sec-Fetch-Site: same-origin`. The client IP comes
  from `X-Forwarded-For` only behind the unix socket or a trusted proxy.
- Listens on TCP or on a unix socket (`unix:/run/setu/http.sock`, 0660
  `setu:caddy`) behind Caddy.
- App catalogue from TOML manifests (validated with line numbers; by
  URL with a public-host guard). Plans with memory, CPU and disk
  limits.
- Sites: domain, port, database and secrets allocated in one
  transaction at creation; env generated exactly once and sealed
  (ChaCha20-Poly1305, Vyasa's KeyVault scheme); secrets masked, revealed
  only with the operator's password (audited, including denied
  attempts); env edits restart the site.
- Jobs with named, resumable steps and leases: provision (12 steps),
  update with automatic rollback (database restored when the new
  version ran), backup, restore (database replaced, dirs swapped),
  delete (after a `pre_delete` backup), start, stop, restart, env
  update, backup deletion. Job logs and agent commands never keep
  secrets.
- Scheduler: nightly backups at 03:00 with per-site jitter; scheduled
  copies beyond 7 and `pre_*` copies after 30 days deleted; metrics,
  commands and sessions pruned.
- Servers: join tokens with a nonce, cordon, latest load figures;
  sites show their latest CPU, memory and disk sample. Backups of
  deleted sites stay listed and deletable (`/api/v1/backups`).
- Agents long-poll for commands, woken by Postgres LISTEN/NOTIFY.
- `setu backup --out <file>` dumps the control plane's database
  (password in `pg_dump`'s environment); `setu operator create` reads
  the password from `SETU_OPERATOR_PASSWORD` or stdin; `setu setting
  set tls_internal true|false`.

### Agent

- Sites run as systemd units, one system user per site, hardened
  template unit plus a per-site drop-in with memory and CPU limits;
  start and stop also enable and disable, so state survives reboots.
- All root work goes through `setu helper` (nine typed verbs, JSON on
  stdin, paths derived from the site's short id, no-follow walks,
  hostile archives refused); the sudoers file is two lines.
- Postgres 16: one role and database per site, `REVOKE CONNECT … FROM
  PUBLIC`, passwords only on stdin; restore replaces the database.
- Caddy driven only through its admin unix socket (TCP admin off,
  `caddy-api.service` with `/etc/caddy/setu.json`), ACME or
  `--tls internal`; installed from Caddy's apt repository, or its
  checksum-pinned release package when the repository is unavailable.
- Firewall table `inet setu` keeps site ports 20000–29999 off the
  network.
- Commands run concurrently (per-site FIFO, read-only commands
  unslotted), expired ones are rejected, duplicates deduped, results
  persisted before posting; Caddy routes (sites and panel) reconciled
  from `state.json` every 5 minutes.
- `setu agent install` reads the join token from `SETU_JOIN_TOKEN` or
  stdin (never argv), keeps one join nonce across its retry, accepts
  `--insecure`, `--ca`, `--tls internal`, `--panel-host`, and creates
  `agent.toml` 0600 from the start; `setu agent doctor` checks eleven
  items.

### Installer

- `install.sh` (root, Ubuntu 24.04 x86_64; `--panel-host <dns>` and/or
  `--tls internal`, `--version`) verifies the release archive against
  `SHA256SUMS`, installs `/opt/setu/setu` (linked from
  `/usr/local/bin/setu`), PostgreSQL 16 and Caddy, creates the `setu`
  role and database, writes `/etc/setu/setu.toml` 0600 with the unix
  listener, starts `setu.service`, waits for `/healthz` through Caddy
  and prints the setup URL and token. Re-runs keep the config and
  restart nothing that did not change.
- The wizard's last step shows the command that joins the same box as
  a server (with `--panel-host` and, under `--tls internal`, the
  internal CA).

### Final review hardening

- A site domain equal to the panel host, `localhost` or a server's
  hostname is refused; the panel route is always Caddy's first route
  (install-system and reconcile).
- Log streams end when the client goes away, live at most 30 minutes
  and escape CR/LF; the job log tails until the job finishes and ends
  with `event: end`.
- Password attempts are counted before argon2 (which runs off the async
  workers); own password changes share the login limiter; `POST /setup`
  checks the token before hashing.
- Backups and restores stream between pipes and files; backup skips
  files the site user does not own or that are hard-linked; a failed
  restore swap puts the old data back; a restore whose `dirs.tar.zst`
  is missing fails; `delete_backup` serialises with the site's jobs.
- Only the job's lease holder writes its log, step and status.
- Postgres names are `site_<short>` only; database commands take the
  site's FIFO slot; downloads time out (10 s connect, 15 min total) and
  stale `.part` files are pruned at agent start; manifest URL fetches
  are pinned to the vetted addresses (NAT64 and 6to4 refused).
- `agent doctor` checks `fs.protected_hardlinks = 1`; `install.sh`
  restarts the local agent when an upgrade replaced the binary.

### Tests

- Unit and integration suites (manifest corpus, helper, golden units
  and sudoers, job state machines over a fake agent, every API route and
  role, OpenAPI snapshot), UI tests, an end-to-end test with real
  systemd, Postgres, Caddy, nftables and Vyasa 0.2.0 in a container (14
  assertions), and an installer test of the release build (9
  assertions).
