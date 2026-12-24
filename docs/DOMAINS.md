# Domains and HTTPS

Every site hosted by Setu is served exclusively through Caddy over HTTPS on port `443` (with automatic HTTP-to-HTTPS redirect on port `80`). Direct external access to site application ports (`20000`–`29999`) is blocked by `nftables`.

## How routing works

- On each managed server, `caddy-api.service` runs Caddy with `/etc/caddy/setu.json`, configured with its admin API on `unix//run/caddy/admin.sock` (`0660`, group `caddy`; TCP port `2019` is disabled).
- When a site is provisioned, `setu-agent` programs a Caddy route with ID `setu-site-<short>` forwarding `Host: <domain>` to `127.0.0.1:<port>`.
- On the control-plane server, route ID `setu-panel` forwards the panel host to `unix//run/setu/http.sock`.
- On agent startup and every `300` seconds (`reconcile_secs`), the agent reconciles all Setu-managed routes (`setu-site-*` and `setu-panel`) against its local `state.json`, automatically restoring routes if Caddy restarts cleanly without wiping non-Setu routes.

## Domain rules for sites

Before creating a site in **Sites -> New site**, point the domain's DNS `A` / `AAAA` record at the server that will host it (for public ACME certificates).

Setu normalizes and validates every site domain:

- **Bare hostname only:** No `https://` scheme, no `:port`, no `/path`, no whitespace, no IP address, and no wildcards (`*.example.com` is rejected).
- **At least two labels:** Single-word hostnames such as `localhost` are rejected; IDNA internationalized domains are normalized to lowercase Punycode ASCII (up to 253 characters).
- **Unique & non-reserved:** A domain already used by another site returns `409 Conflict` (`domain already in use`). Domains matching the panel hostname (`public_url`), any joined server's hostname, `localhost`, `*.localhost`, or `localhost.localdomain` are refused so a hosted site cannot shadow the panel.
- **Changing a site's domain:** Phase 1 has no in-place domain edit. Because the Env API refuses changes to generated secrets (such as `VYASA_SECRET_KEY`), a newly provisioned site always uses fresh generated keys — this move **cannot preserve data encrypted under the old site's generated secrets** (if the app encrypts stored data with a generated key, export or re-encrypt it before moving, or keep the existing site and add the new domain as a `serve` extra hostname on its **Access** tab instead). Otherwise, to move a site to a new domain:
  1. Stop the old site (**Sites -> <old site> -> Danger -> Stop**) and verify that all writers are stopped before taking the final backup, and keep the old site stopped through cutover so no post-backup writes are lost (basic auth alone is not write quiescence: route updates are asynchronous and authenticated clients can still write, and the later `pre_delete` backup is not restored to the new site).
  2. Note any non-generated environment values (`value`, `prompt`, or extra variables) from **Sites -> <old site> -> Env** that you want to copy to the new site, since deleting the old site removes its environment.
  3. Create a new site with the new domain using the old site's app version (or a version known to accept its backup), copy any non-generated environment variables to it, and restore the old site's backup using the manual cross-site restore procedure in [Operations](OPERATIONS.md#site-backups) (UI restore only restores backups belonging to the same site; you need `root` access on the new site's server with the old backup's `db.dump` and `dirs.tar.zst` present on that server). Verify the new site.
  4. Delete the old site and wait until its `delete_site` job reports `done` (if the job fails, fix the cause and delete again): the old domain stays taken until then, and adding it earlier fails with `domain already in use`. Then add the old domain on the new site's **Access** tab as a `redirect` hostname (below) so old links keep working.

## Checking DNS before you create a site

The **New site** form runs a DNS pre-check on the domain you type (`0.1.9+`): it says whether the name resolves, whether its `A`/`AAAA` records point at the chosen server's public address, flags Cloudflare's proxy (a warning, not a failure), and reports a `CAA` record that leaves out `letsencrypt.org` as an error. It stores nothing.

## Certificate status

Each site's **Overview** tab has a **Certificate** card: `pending` (no certificate yet, or only Caddy's own), `valid`, `expiring` (under 14 days), `expired` or `unknown`, with the issuer and expiry date. **Retry now** asks Caddy to try issuance again at once, without a restart.

## Extra hostnames, noindex and basic auth

These live on the site's **Access** tab (`0.1.7+`; the API is in [Operations](OPERATIONS.md#aliases-and-noindex)):

- **Extra hostnames:** each name either **redirects** (308) to the site's domain or **serves** the site as well. Point the name's DNS at the server first; Caddy gets its certificate once the name is in a route. A name that is another site's domain or extra hostname is refused.
- **`www.` redirect:** a site on an apex domain (`example.com`) created on `0.1.7` or later also answers `www.example.com` with a `301` to `https://example.com`. Existing sites keep their setting on upgrade; the switch is API-only for now (`PUT /api/v1/sites/{id}/www-redirect`).
- **noindex:** adds `X-Robots-Tag: noindex, nofollow` to every response and serves a disallow-all `/robots.txt`. Use it on staging sites.
- **Basic auth:** a user name and password that Caddy asks for before the site. Only a bcrypt hash is stored. The tab shows whether the change has reached Caddy yet.

## Public ACME TLS vs. internal CA (`--tls internal`)

Setu supports two TLS modes per server:

1. **ACME (default with `--panel-host`):** Caddy automatically obtains and renews public TLS certificates from Let's Encrypt/ZeroSSL over ports `80` and `443`. Requires reachable DNS and ports `80`/`443`.
2. **Internal CA (`--tls internal`):** Caddy issues certificates signed by its own local PKI at `/var/lib/caddy/.local/share/caddy/pki/authorities/local/root.crt`. Ideal for LAN labs, staging, or private tests without public DNS.
   - To avoid browser warnings, distribute `root.crt` to your client devices.
   - When joining remote agents to a `--tls internal` panel, copy `root.crt` to the agent host and pass `--ca /path/to/root.crt` to `setu agent install` (copied to `/etc/setu/ca.pem` `0644`).

## Changing TLS mode or panel hostname

Do **not** re-run `setu agent install` on an existing server to change TLS settings (that attempts a fresh join and requires a new join token). Instead, re-run `setu agent install-system` as `root`, which updates `/etc/caddy/setu.json` and reloads Caddy through its admin socket while keeping all existing site routes:

### Switch a control-plane box to public ACME

```sh
setu agent install-system --panel-host setu.example.com --upstream unix//run/setu/http.sock
cd /etc/setu && sudo -u setu setu setting set tls_internal false
```

### Switch a control-plane box to Caddy's internal CA

```sh
setu agent install-system --tls internal --panel-host setu.example.com --upstream unix//run/setu/http.sock
cd /etc/setu && sudo -u setu setu setting set tls_internal true
```

Every agent that connects to the panel over HTTPS through Caddy — including the panel server's own agent on a Unix-socket install, as well as agents on remote servers — must trust Caddy's internal CA once the panel switches.

- If `root.crt` (path above) already exists on the panel box, copy it to `/etc/setu/ca.pem` (`0644`), set `ca = "/etc/setu/ca.pem"` in `/etc/setu/agent.toml`, and run `systemctl restart setu-agent` on the panel box (if it uses the HTTPS public URL) and on each remote server **before** running the switch above.
- On an ACME-only install where `root.crt` does not exist yet, run the `setu agent install-system --tls internal ...` switch first so Caddy generates its local PKI and writes `root.crt`. Expect a brief interruption in agent heartbeats and command polling while you copy the newly created `root.crt` to `/etc/setu/ca.pem` (`0644`), set `ca = "/etc/setu/ca.pem"` in `/etc/setu/agent.toml`, and run `systemctl restart setu-agent` on the panel box and each remote server.

On standalone agent servers (not hosting the panel), omit `--panel-host` and `--upstream`:

```sh
setu agent install-system          # switch to ACME
setu agent install-system --tls internal
```

### Changing the panel's hostname

If you rename the panel hostname (`setu.example.com` -> `panel.example.com`):

1. Point the new hostname's DNS `A`/`AAAA` record at the control-plane server and confirm it resolves before switching, so ACME issuance works and clients and agents can reach the panel as soon as the old route is replaced.
2. Check that no site uses the new name as its domain, as an extra hostname, or through an active automatic `www.` redirect (for example, if a site serves `example.com` with `www.` redirect enabled, `www.example.com` is already in use). The panel route comes first on the control-plane box, so it would take precedence over that site or its redirect.
3. On the control-plane box, update `host = "panel.example.com"` under `[panel]` in `/etc/setu/agent.toml` (and `control_plane = "https://panel.example.com"` if the local agent connects through Caddy on a Unix-socket install) **before** switching the route, so the agent restart inside step 4 reconciles to the new hostname rather than putting the old one back.
4. Run `setu agent install-system --panel-host panel.example.com --upstream unix//run/setu/http.sock` (adding `--tls internal` if applicable), which updates Caddy's `setu-panel` route and restarts `setu-agent` if it is running.
5. Update `public_url = "https://panel.example.com"` in `/etc/setu/setu.toml` and run `systemctl restart setu`.
6. On any remote servers joined to this panel, update `control_plane` in `/etc/setu/agent.toml` and restart `setu-agent`.
