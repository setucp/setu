# Your first site

Once your control plane is installed and at least one server shows **online**, launching an application takes three steps: add an app manifest, check your resource plans, and run the **New site** wizard.

## 1. Add an app to the catalogue

Open **Apps** in the sidebar and click **Add app**.

![The Add app dialog offering Paste TOML with inline validation and From URL tabs](images/img-dashboard-apps-add.png)

You have two ways to publish an app version:

- **Paste TOML:** Paste the full TOML manifest (see [App manifests](MANIFEST.md)), click **Validate** to verify every key and rule inline, then click **Publish**.
- **From URL:** Paste an HTTPS URL to a `manifest.toml` file and click **Publish**. Setu fetches and validates it immediately, and checks that URL automatically every 6 hours for newer versions (without auto-updating existing sites). You can trigger **Check now** or click **Stop following** on the app card at any time.

## 2. Check or create a plan

Open **Plans** in the sidebar to see the available resource plans (`memory_mb` and `cpu_percent` as enforced caps — % of one core — plus a reported `disk_mb` budget and allowed apps; disk usage is measured and displayed, not enforced, so a site can exceed `disk_mb`). Setu seeds a **Default** plan (`512 MB` memory, `100%` of one core CPU, `5120 MB` disk, all apps allowed); you can select it directly or click **New plan** to customize limits and restrict allowed apps before creating sites. Plan limits override the defaults declared in a manifest's `[limits.default]`.

## 3. Launch a site

Go to **Sites** and click **New site** (`/sites/new`). Fill out the numbered steps while watching the live summary card on the right:

![The New site wizard selecting app, version, plan, target domain, owner email, and prompt variables beside the live summary](images/img-dashboard-new-site.png)

1. **App & Version:** Pick your app (only apps/versions compatible with at least one online server's architecture can run there) and select the version.
2. **Plan and server:** Pick a resource plan. Leave **Server** on **Automatic (most free memory)** and Setu picks an online, non-cordoned server with room for the plan, or pick one. Automatic placement does not check the app's architecture yet: if your servers mix `x86_64` and `aarch64` and the app has a binary for only one of them, pick a matching server, or provisioning fails at `validate`.
3. **Site name & Domain:** Give the site a name and bare hostname (for example `blog.example.com`; see [Domains and HTTPS](DOMAINS.md) for validation rules and DNS requirements).
4. **Owner email:** Passed to manifests that use `{ from = "owner_email" }` (for example, to seed an app's initial admin account).
5. **Configuration prompts (if any):** If the manifest defines `{ prompt = "..." }` env variables, fill them in when prompted.

Click **Create site**. Setu creates the site row, allocates a loopback port (`20000`–`29999`), creates sealed credentials in one transaction, starts a 12-step provisioning job, and redirects you to **Jobs** so you can watch live step logs.

## 4. Inspect your running site

When provisioning succeeds, open the site page (`/sites/<id>`). Eight tabs organize everything for that site:

![The site Overview tab showing running status, HTTPS URL, Admin link, database name, loopback port, and 1-minute usage stats](images/img-dashboard-site-overview.png)

- **Overview:** Shows status, clickable `https://<domain>` link (plus **Admin** link built from the manifest's `admin_path`), app version, server link, plan, owner email, database name (`site_<short>`), local port, the latest 1-minute resource sample, and a **Certificate** card (state, issuer, expiry, and **Retry now**).
- **Logs:** Streams the site's systemd journal output verbatim with terminal ANSI escape sequences stripped (`0.1.6+`).
- **Env:** Lists every environment variable for the site (`secret`, `once`, and `extra` badges).
  - Secret values and `postgres_url` entries are always masked in the list (`••••••••`). Click **Reveal** and re-enter your operator password to decrypt and view a secret (successful reveals and wrong-password attempts that reach verification are written to the audit log; rate-limited requests return `429` before auditing). This is how you retrieve an app's auto-generated initial admin password (`once = true`).
  - Non-secret `value`/`prompt` variables can be edited inline (triggers a site restart job).
  - Click **Add variable** (`0.1.4+`) to set extra environment variables not declared in the manifest (up to 64 per site, optionally marked secret; reserved system names such as `PATH`, `LD_*`, `SETU_*`, and `SYSTEMD_*` are refused).
- **Access (`0.1.7+`):** Put an HTTP basic-auth login in front of the site, add extra hostnames (each one redirects to the site's domain or serves the site too, with a DNS pre-check per name), and turn **noindex** on or off. See [Domains and HTTPS](DOMAINS.md#extra-hostnames-noindex-and-basic-auth).
- **Backups:** Take a manual backup, restore any completed backup, or configure a scheduled reset point (`0.1.4+`).
- **Updates:** See newer published versions, apply updates (with automatic rollback on failed health check), and review the last update outcome.
- **Limits:** Compare plan limits against current memory, cumulative CPU seconds, and disk usage.
- **Danger:** **Start**, **Stop**, **Restart**, **Retry from failed** (starts a fresh provisioning job from step 1 with the same allocations; it does not resume a failed deletion — if **Delete site** fails, run **Delete site** again), and **Delete site** (requires typing the site name and takes a `pre_delete` backup first; if that backup fails, the delete stops and the site is untouched). A site in the `failed` state is the exception: its delete goes on without the backup, since it may never have had a database or files. If a failed site's data matters, take a backup with **Backups -> Take backup** and check that it completed before you delete it.

![The site Env tab showing masked secret values, the Reveal password modal trigger, and the Add variable form](images/img-dashboard-site-env.png)

## Adding more servers later

To join another machine to the same control plane:

1. Open **Servers -> Add server** and copy the `setu agent install ...` command and separate one-time join token (`setu_join_...`, valid for 1 hour).
2. On the new machine (running a supported Ubuntu or Debian OS with ports `80` and `443` available), install the `setu` binary (from the release archive to `/opt/setu/setu` and `/usr/local/bin/setu`), start the `setu agent install ...` command as `root`, then paste the join token and press Enter (the installer reads the token from stdin without printing a prompt, and the pasted token is visible on the screen; omit `SETU_JOIN_TOKEN=...` from the command line so shell history does not record it). If the panel uses `--tls internal`, the command does not carry the CA: copy the panel box's `root.crt` (see [Domains and HTTPS](DOMAINS.md)) to the new machine and add `--ca /path/to/root.crt`, plus `--tls internal` if this server's sites should get internal certificates too.
3. Open a server's detail page (`/servers/<id>`) to view telemetry, placed sites, **Cordon** (stops new site placement while keeping existing sites running), or **Rotate token** (`owner` only). A server with zero sites can be removed via the API (`DELETE /api/v1/servers/{id}`). Note that deleting a server cascades deletion to all retained backup records for sites formerly on that server (removing them from the global **Backups** listing before their retention period ends), so copy any backup files you need off the host and record their backup IDs before removing the server.
