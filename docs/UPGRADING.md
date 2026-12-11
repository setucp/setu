# Upgrading

Upgrading **Setu itself** (the `setu` binary and database schema) and upgrading **your hosted apps** are two separate operations.

## 1. Upgrading Setu (`setu upgrade`)

Upgrade the **control-plane server first**, then each managed server running `setu-agent`.

As `root` on each server (`0.1.5+`):

```sh
setu upgrade                    # upgrade to the latest release
setu upgrade --version 0.1.9    # upgrade to a specific version
```

**From 0.1.9 or earlier:** the next release changes the firewall so that a site can no longer reach another site's port on `127.0.0.1` (S-M2). `setu upgrade` does not load it. After upgrading, run `setu agent install-system` on every server — **omitting `--caddy-only`** (which `install.sh` passes and which skips the firewall update) — while keeping the applicable panel and TLS flags (on the control-plane box `--panel-host <host> --upstream unix//run/setu/http.sock`, plus `--tls internal` if you use it). `setu agent doctor` fails `nftables-site-own` until then.

### What `setu upgrade` does

1. Resolves the target version (`--version`, or the latest release from `setucp/setu`). If already on that version, it exits cleanly.
2. Downloads `setu-<version>-<target>.tar.gz` and `SHA256SUMS` from GitHub releases, verifies the SHA-256 digest, extracts `setu`, and checks that the extracted binary reports the requested version.
3. On a control-plane machine (`setu.service` enabled), automatically takes a control-plane database backup into `/var/lib/setu/backups/setu/` first and aborts if the backup fails.
4. Atomically replaces `/opt/setu/setu`.
5. Restarts `setu.service` (running forward-only database migrations on startup) and restarts `setu-agent.service` when enabled.
6. On the control plane, waits up to 90 seconds for `/healthz` to return `200`.

If a restart fails after step 4, the new binary is already in place, so running `setu upgrade` again only says `Already on setu <version>`. Fix the service error (`journalctl -u setu` or `journalctl -u setu-agent`), start `setu.service` with `systemctl start setu`, **also restart `setu-agent.service` if it is enabled** (an early failure restarting `setu.service` exits before restarting the agent, leaving it on the old binary), and then check `https://<panel-host>/healthz`.

Because database migrations are **forward-only**, `setu upgrade` refuses older versions unless you pass `--allow-downgrade` (only safe if the database has never run a newer version's migrations).

### Upgrading via `install.sh` (or from `0.1.0`–`0.1.4`)

Before `0.1.5`, or whenever you want `install.sh` to handle package checks too, re-run `install.sh` as `root` with `--version <new>` and the same `--panel-host` / `--tls internal` flags as your original install. Take a manual control-plane backup first using a unique timestamped filename so a same-day retry after migrations does not overwrite your pre-upgrade dump. Before `0.1.5` the CLI reads `setu.toml` only from the current directory, so run it from `/etc/setu`; `&&` stops if the backup fails:

```sh
(cd /etc/setu && sudo -u setu setu backup --out /var/lib/setu/setu-$(date -u +%Y%m%dT%H%M%SZ).dump) &&
  bash install.sh --panel-host setu.example.com --version 0.1.9
```

`install.sh` keeps `/etc/setu/setu.toml`, verifies the archive checksum, replaces `/opt/setu/setu`, and restarts `setu.service` (and `setu-agent.service` if present). If `setu.service` fails to restart, `install.sh` exits before restarting `setu-agent.service`, and a retry skips the agent restart because `/opt/setu/setu` is already replaced: after fixing `setu.service`, restart `setu-agent.service` manually (`systemctl restart setu-agent`) if it is enabled.

## 2. Updating hosted apps

Apps are never upgraded without your approval. You control both how new app versions enter your catalogue and when individual sites roll forward.

### Publishing new versions to the catalogue

- **Followed URLs (`0.1.5+`):** When an app was published **From URL**, Setu re-checks that URL every 6 hours and publishes any new semver version found (existing published versions are never overwritten automatically; re-publish manually to replace an existing version). On **Apps**, click **Check now** to poll immediately or **Stop following** to disable automatic checks.
- **Manual paste/URL:** Click **Apps -> Add app** and paste or submit the new version's TOML manifest.

### Rolling out an update to a site (with automatic rollback)

![The site Updates tab listing the currently running version, newer catalogue versions with Update buttons, and latest update job result](images/img-dashboard-site-updates.png)

1. Open **Sites -> <site> -> Updates**.
2. Click **Update to <version>** beside a newer published version.
3. If the new manifest introduces new `{ prompt = "..." }` env variables, fill them in when prompted.
4. Click confirm to start the update job. Setu automatically:
   - Takes a `pre_update` backup (both database and backed-up `dirs`).
   - Downloads and verifies the new binary (`sha256`).
   - Stops the site, updates `env` and systemd drop-in, swaps `bin/current` to the new version, and starts the site.
   - Polls `health` on `127.0.0.1:<port>` for up to `startup_grace_s` seconds.

If the new version fails its health check (or crashes before reporting healthy), Setu **automatically rolls back**: restores the `pre_update` database and directories, restores the previous `env` and systemd drop-in, switches `bin/current` back to the prior version, and starts the old release cleanly. The site returns to `running` on the old version, while the job records `failed` with rollback details in **Jobs** (its error starts with `rollback:`).

If the rollback itself fails, the site stays `failed` (`failed_step = rollback`) and the job's error starts with `rollback failed:`. Read the job log and fix the cause:

- When the attempted update did not remove any required variable from the previous manifest, **Retry from failed** on the site's **Danger** tab provisions the site again from step 1 with the same port and secrets; confirm which version it runs, then restore the `pre_update` backup from its **Backups** tab.
- **Limitation if the new manifest removed a non-once secret or variable:** during an update, Setu saves the merged environment to the site before starting the new version and only writes the old environment back if rollback completes. If rollback fails, the removed variable is absent from the stored environment, **Retry from failed** stops at `validate` (`env <name> was not generated at creation`), and the environment API does not allow edits while the site is `failed`. In that case, restore the `pre_update` backup into a freshly provisioned site on the previous version (see [Backups and operations](BACKUPS.md#restoring-a-site)).
