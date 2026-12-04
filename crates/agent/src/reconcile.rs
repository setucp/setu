//! Reconcile Caddy against `state.json` (spec §4): on start and every
//! `reconcile_secs` (default 300, `SETU_AGENT_RECONCILE_SECS`).
//!
//! - every site with a recorded domain gets `setu-site-<short>` →
//!   `127.0.0.1:<port>` (upsert: PATCH when present, POST when not), and
//!   the panel route from `agent.toml` gets `setu-panel`, upserted first
//!   and moved to the front of the routes array when it is not there
//!   (Caddy routes are first-match);
//! - `setu-site-*` routes whose site is not in state (or has no domain)
//!   are removed, except the routes of a site missing from state whose
//!   tree is still under `sites_root` (the state is what was lost,
//!   S-L11); routes Setu did not write are never touched;
//! - unknown site trees and `site_*` databases are **reported** (logged
//!   and returned in the inventory), never deleted.
//!
//! This repairs a Caddy whose autosave was lost.

use std::collections::BTreeSet;

use setu_proto::{InventoryReport, UnitState};

use crate::caddy::{site_route_id, site_upstream, site_www_route_id, CaddyAdmin, PANEL_ROUTE_ID};
use crate::config::AgentConfig;
use crate::helper::Verb;
use crate::helper_client::Helper;
use crate::postgres::PostgresAdmin;
use crate::runtime::{NativeRuntime, RuntimeStatus};
use crate::state::State;

/// Upsert every site route (and `www.` redirect) the state wants; the ids
/// of those routes, so the caller can remove the rest.
async fn sync_site_routes<C: CaddyAdmin + ?Sized>(state: &State, caddy: &C) -> BTreeSet<String> {
    let mut wanted = BTreeSet::new();
    for (short, site) in &state.sites {
        let (Some(domain), Ok(id)) = (&site.domain, site_route_id(short)) else {
            continue;
        };
        if site.port == 0 {
            continue;
        }
        wanted.insert(id.clone());
        if let Err(e) = caddy
            .upsert_route_hosts(
                &id,
                domain,
                &crate::state::serve_hosts(state, short),
                &site_upstream(site.port),
                site.basic_auth
                    .as_ref()
                    .map(|(u, h)| (u.as_str(), h.as_str())),
                site.noindex,
            )
            .await
        {
            tracing::warn!(route = %id, error = %e, "reconcile: cannot upsert route");
        }
        if let (Some(_), Ok(www_id)) = (state.www_host(short), site_www_route_id(short)) {
            wanted.insert(www_id.clone());
            if let Err(e) = caddy.upsert_www_route(&www_id, domain).await {
                tracing::warn!(route = %www_id, error = %e, "reconcile: cannot upsert www route");
            }
        }
        let redirects = state
            .live_aliases(short)
            .into_iter()
            .filter(|a| a.mode == setu_proto::AliasMode::Redirect);
        for (n, a) in redirects.enumerate() {
            let Ok(alias_id) = crate::caddy::site_alias_route_id(short, n) else {
                continue;
            };
            wanted.insert(alias_id.clone());
            if let Err(e) = caddy.upsert_alias_route(&alias_id, domain, &a.host).await {
                tracing::warn!(route = %alias_id, error = %e, "reconcile: cannot upsert alias route");
            }
        }
    }
    wanted
}

/// One pass over `state`. Route failures are logged per route and do
/// not stop the pass; listing routes failing is an error (nothing can be
/// judged stale without the list).
pub async fn run<H, C, P>(
    state: &State,
    config: &AgentConfig,
    helper: &H,
    caddy: &C,
    postgres: &P,
) -> anyhow::Result<InventoryReport>
where
    H: Helper + ?Sized,
    C: CaddyAdmin + ?Sized,
    P: PostgresAdmin + ?Sized,
{
    // The panel first, and kept first: Caddy routes are first-match, so
    // no site route may precede it (R130).
    if let Some(panel) = &config.panel {
        if let Err(e) = caddy
            .upsert_route(PANEL_ROUTE_ID, &panel.host, &panel.upstream)
            .await
        {
            tracing::warn!(error = %e, "reconcile: cannot upsert the panel route");
        }
    }
    let wanted = sync_site_routes(state, caddy).await;
    if let Err(e) = caddy.move_route_first(PANEL_ROUTE_ID).await {
        tracing::warn!(error = %e, "reconcile: cannot move the panel route first");
    }
    let sites_on_disk = sites_on_disk(&config.sites_root);
    for id in caddy.list_route_ids().await? {
        if !id.starts_with("setu-site-") || wanted.contains(&id) {
            continue;
        }
        // A site the state does not know (or whose record a later
        // command made without its routes) but whose tree is still on
        // disk: the state is the record that is missing (a lost or
        // corrupt `state.json`, S-L11), not the site, so its routes stay.
        if let Some(short) = route_site(&id) {
            let unknown = state.sites.get(short).is_none_or(|r| r.route_unknown);
            if unknown && sites_on_disk.iter().any(|s| s == short) {
                // Once per agent start at warn; every pass repeats it.
                static WARNED: std::sync::atomic::AtomicBool =
                    std::sync::atomic::AtomicBool::new(false);
                if WARNED.swap(true, std::sync::atomic::Ordering::Relaxed) {
                    tracing::debug!(route = %id, "reconcile: route of a site whose routes are not in state kept");
                } else {
                    tracing::warn!(route = %id, "reconcile: route of a site whose routes are not in state kept (its tree exists; later ones at debug)");
                }
                continue;
            }
        }
        match caddy.remove_route(&id).await {
            Ok(()) => tracing::info!(route = %id, "reconcile: removed stale route"),
            Err(e) => tracing::warn!(route = %id, error = %e, "reconcile: cannot remove"),
        }
    }

    let mut units = Vec::new();
    for short in state.sites.keys() {
        let status = helper
            .call(
                Verb::Unit,
                short,
                serde_json::json!({ "op": "show" }),
                crate::helper_client::HelperIo::none(),
            )
            .await
            .map_or_else(
                |_| RuntimeStatus {
                    sub: "unknown".to_string(),
                    ..Default::default()
                },
                |o| RuntimeStatus::from_show(&o.json),
            );
        units.push(UnitState {
            short_id: short.clone(),
            active: status.active,
            sub: status.sub,
            pid: status.pid,
            restarts: status.n_restarts,
        });
    }
    let databases = postgres.list_databases().await.unwrap_or_else(|e| {
        tracing::warn!(error = %e, "reconcile: cannot list databases");
        Vec::new()
    });
    for short in sites_on_disk
        .iter()
        .filter(|s| !state.sites.contains_key(*s))
    {
        tracing::warn!(site = %short, "reconcile: unknown site tree (left in place)");
    }
    let known_dbs: BTreeSet<String> = state
        .sites
        .iter()
        .flat_map(|(short, s)| [s.db.clone(), Some(format!("site_{short}"))])
        .flatten()
        .collect();
    for db in databases.iter().filter(|d| !known_dbs.contains(*d)) {
        tracing::warn!(db = %db, "reconcile: unknown database (left in place)");
    }
    Ok(InventoryReport {
        units,
        sites_on_disk,
        routes: caddy.list_route_ids().await?,
        databases,
        listening_ports: crate::netstat::listening_ports(),
    })
}

/// [`run`] over a runtime's own parts, holding the route lock, then
/// [`NativeRuntime::own_ports`]: every pass re-adds each running site's
/// `site_own` element, so a table loaded after the agent started
/// (`install-system` after `setu upgrade`, a reload by hand) gets its
/// elements back within one `reconcile_secs` (S-M2).
pub async fn run_runtime<H, P, C>(rt: &NativeRuntime<H, P, C>) -> anyhow::Result<InventoryReport>
where
    H: Helper,
    P: PostgresAdmin + Send + Sync,
    C: CaddyAdmin,
{
    let report = {
        let _routes = rt.route_lock().lock().await;
        let state = rt.state().snapshot();
        run(&state, rt.config(), rt.helper(), rt.caddy(), rt.postgres()).await
    };
    rt.own_ports().await;
    report
}

/// The site short id of a Setu site route id (`setu-site-<short>`, its
/// `-www` and `-alias-<n>` routes); `None` for any other id.
pub fn route_site(id: &str) -> Option<&str> {
    let rest = id.strip_prefix("setu-site-")?;
    let short = rest.get(..8)?;
    let tail = &rest[8..];
    (setu_common::is_short_id(short) && (tail.is_empty() || tail.starts_with('-'))).then_some(short)
}

/// Short ids with a tree under `sites_root`.
pub fn sites_on_disk(sites_root: &std::path::Path) -> Vec<String> {
    let mut out: Vec<String> = std::fs::read_dir(sites_root)
        .map(|rd| {
            rd.filter_map(Result::ok)
                .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
                .filter_map(|e| e.file_name().into_string().ok())
                .filter(|n| setu_common::is_short_id(n))
                .collect()
        })
        .unwrap_or_default();
    out.sort();
    out
}
