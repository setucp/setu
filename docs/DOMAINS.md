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
- **Changing a site's domain:** Phase 1 has no in-place domain edit. To move a site to a new domain: back up the site, create a new site with the new domain, and restore the backup into it (see [Backups and operations](BACKUPS.md)). Check the new site, then delete the old one (it takes a `pre_delete` backup first). Only then is the old domain free: add it on the new site's **Access** tab as a `redirect` hostname (below) so old links keep working.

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
sudo -u setu setu setting set tls_internal false
```

### Switch a control-plane box to Caddy's internal CA

```sh
setu agent install-system --tls internal --panel-host setu.example.com --upstream unix//run/setu/http.sock
sudo -u setu setu setting set tls_internal true
```

Agents on other servers that joined while the panel had a public certificate do not trust the internal CA, and they stop reaching the panel once it switches. Before the switch, copy the panel box's `root.crt` (path above) to each of them as `/etc/setu/ca.pem` (`0644`), set `ca = "/etc/setu/ca.pem"` in `/etc/setu/agent.toml` and run `systemctl restart setu-agent`.

On standalone agent servers (not hosting the panel), omit `--panel-host` and `--upstream`:

```sh
setu agent install-system          # switch to ACME
setu agent install-system --tls internal
```

### Changing the panel's hostname

If you rename the panel hostname (`setu.example.com` -> `panel.example.com`):

1. Check that no site uses the new name as its domain or as an extra hostname. The panel route comes first on the control-plane box, so it would hide that site.
2. Run `setu agent install-system --panel-host panel.example.com --upstream unix//run/setu/http.sock` (adding `--tls internal` if applicable).
3. Update `public_url = "https://panel.example.com"` in `/etc/setu/setu.toml` and run `systemctl restart setu`.
4. Update `host = "panel.example.com"` under `[panel]` in `/etc/setu/agent.toml` and run `systemctl restart setu-agent` so periodic Caddy reconciliation keeps the new `setu-panel` route.
5. On any remote servers joined to this panel, update `control_plane` in `/etc/setu/agent.toml` and restart `setu-agent`.
