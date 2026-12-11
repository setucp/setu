//! OOM-kill alerts (owner 2026-12-01): when a site's unit is killed by
//! the kernel OOM killer, the agent reports it with its heartbeat
//! ([`setu_db::OomKills::record`]) and this task sends one webhook per
//! site: a JSON `POST` to `alert_webhook_url` carrying its send time in
//! `X-Setu-Timestamp` (Unix seconds) and, when `alert_webhook_secret` is
//! set, signed with HMAC-SHA256 of `<timestamp>.<body>` in
//! `X-Setu-Signature: sha256=<hex>`, so a receiver can reject a replay
//! (the 0.2 design's webhook channel, §5).
//!
//! A kill waits [`SETTLE`] after it is stored (the memory peak can arrive
//! a beat later), kills older than [`MAX_AGE`] are never sent (a webhook
//! configured today does not page for last month), and a site gets at most
//! one alert per [`COOL_DOWN`]: kills inside it go out together in the
//! next one, counted. A failed `POST` is retried on the next tick.

use std::sync::Arc;
use std::time::Duration;

use chrono::{DateTime, Utc};
use setu_common::{AlertWebhook, AppError};
use setu_db::{Db, PendingOomAlert};
use setu_jobs::Clock;

/// How often pending alerts are looked for.
pub const TICK: Duration = Duration::from_secs(30);
/// A stored kill waits this long before it is sent.
pub const SETTLE: Duration = Duration::from_secs(30);
/// Kills stored longer ago than this are never sent.
pub const MAX_AGE: Duration = Duration::from_hours(24);
/// At most one alert per site in this window.
pub const COOL_DOWN: Duration = Duration::from_hours(1);
/// One `POST`'s time limit.
const POST_TIMEOUT: Duration = Duration::from_secs(10);
/// The event name, in the body and in `X-Setu-Event`.
pub const EVENT_OOM_KILL: &str = "site.oom_kill";

/// HMAC-SHA256 (RFC 2104) of `msg` under `key`.
pub fn hmac_sha256(key: &[u8], msg: &[u8]) -> [u8; 32] {
    use sha2::{Digest, Sha256};
    const BLOCK: usize = 64;
    let mut k = [0u8; BLOCK];
    if key.len() > BLOCK {
        k[..32].copy_from_slice(&Sha256::digest(key));
    } else {
        k[..key.len()].copy_from_slice(key);
    }
    let mut inner = Sha256::new();
    inner.update(k.map(|b| b ^ 0x36));
    inner.update(msg);
    let mut outer = Sha256::new();
    outer.update(k.map(|b| b ^ 0x5c));
    outer.update(inner.finalize());
    outer.finalize().into()
}

fn mib(bytes: i64) -> i64 {
    (bytes + (1 << 19)) >> 20
}

/// The one-line message (also the body's `text`).
pub fn alert_text(a: &PendingOomAlert) -> String {
    let peak = match a.memory_peak_bytes {
        Some(p) => format!("peak {} MiB of {} MB", mib(p), a.memory_limit_mb),
        None => format!("limit {} MB", a.memory_limit_mb),
    };
    let times = if a.kills > 1 {
        format!(" {} times", a.kills)
    } else {
        String::new()
    };
    format!(
        "Setu: site {} ({}) on server {} was killed{times}: out of memory ({peak}).",
        a.site_name, a.domain, a.server_name
    )
}

/// The JSON body for `a`; `site.url` is the site's page on the panel.
pub fn alert_body(a: &PendingOomAlert, public_url: &url::Url) -> serde_json::Value {
    let page = public_url
        .join(&format!("sites/{}", a.site_id))
        .map(String::from)
        .unwrap_or_default();
    serde_json::json!({
        "event": EVENT_OOM_KILL,
        "text": alert_text(a),
        "site": { "id": a.site_id, "name": a.site_name, "domain": a.domain, "url": page },
        "server": a.server_name,
        "at": a.at,
        "kills": a.kills,
        "memory_peak_bytes": a.memory_peak_bytes,
        "memory_limit_mb": a.memory_limit_mb,
    })
}

/// The `X-Setu-Signature` value for `body` sent at `timestamp` (Unix
/// seconds): HMAC-SHA256 of `<timestamp>.<body>`.
pub fn signature(secret: &[u8], timestamp: i64, body: &[u8]) -> String {
    let mut msg = format!("{timestamp}.").into_bytes();
    msg.extend_from_slice(body);
    format!("sha256={}", hex::encode(hmac_sha256(secret, &msg)))
}

/// `POST` `body` to the webhook at `now`; `Err` with a reason that never
/// names the URL (it can carry a token).
async fn post(
    client: &reqwest::Client,
    hook: &AlertWebhook,
    body: &serde_json::Value,
    now: DateTime<Utc>,
) -> Result<(), String> {
    let bytes = serde_json::to_vec(body).map_err(|e| format!("body: {e}"))?;
    let timestamp = now.timestamp();
    let mut req = client
        .post(hook.url.clone())
        .header(reqwest::header::CONTENT_TYPE, "application/json")
        .header("X-Setu-Event", EVENT_OOM_KILL)
        .header("X-Setu-Timestamp", timestamp.to_string());
    if let Some(secret) = &hook.secret {
        req = req.header(
            "X-Setu-Signature",
            signature(secret.as_bytes(), timestamp, &bytes),
        );
    }
    let resp = req
        .body(bytes)
        .send()
        .await
        .map_err(|e| format!("request failed: {}", e.without_url()))?;
    if resp.status().is_success() {
        Ok(())
    } else {
        Err(format!("HTTP {}", resp.status().as_u16()))
    }
}

/// The client alerts are sent with: a time limit and no redirects.
pub fn client() -> reqwest::Client {
    reqwest::Client::builder()
        .timeout(POST_TIMEOUT)
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .unwrap_or_default()
}

/// Send every pending alert once. Returns how many were delivered; one
/// that fails is logged and left for the next tick.
pub async fn send_pending(
    db: &Db,
    client: &reqwest::Client,
    hook: &AlertWebhook,
    public_url: &url::Url,
    now: DateTime<Utc>,
) -> Result<usize, AppError> {
    let mut sent = 0;
    for alert in db
        .oom_kills()
        .pending_alerts(now, SETTLE, MAX_AGE, COOL_DOWN)
        .await?
    {
        match post(client, hook, &alert_body(&alert, public_url), now).await {
            Ok(()) => {
                db.oom_kills()
                    .mark_notified(&alert.site_id, alert.stored_through, now)
                    .await?;
                sent += 1;
            }
            Err(reason) => {
                tracing::warn!(site = %alert.site_id, %reason, "OOM alert webhook failed; retrying next tick");
            }
        }
    }
    Ok(sent)
}

/// Run [`send_pending`] every [`TICK`] until the task is dropped.
pub fn spawn(
    db: Db,
    clock: Arc<dyn Clock>,
    hook: AlertWebhook,
    public_url: url::Url,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let client = client();
        let mut every = tokio::time::interval(TICK);
        every.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            every.tick().await;
            if let Err(e) = send_pending(&db, &client, &hook, &public_url, clock.now()).await {
                tracing::warn!(error = %e.message, "OOM alerts: cannot read pending kills");
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hmac_matches_rfc_4231() {
        // Test case 2.
        assert_eq!(
            hex::encode(hmac_sha256(b"Jefe", b"what do ya want for nothing?")),
            "5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3843"
        );
        // Test case 6: a key longer than the block is hashed first.
        assert_eq!(
            hex::encode(hmac_sha256(
                &[0xaa; 131],
                b"Test Using Larger Than Block-Size Key - Hash Key First"
            )),
            "60e431591ee0b67f0d8a26aacbf5b77f8e0bc6213728c5140546040f0ee37f54"
        );
    }

    fn alert(kills: i64, peak: Option<i64>) -> PendingOomAlert {
        PendingOomAlert {
            site_id: "s1".to_string(),
            site_name: "docs".to_string(),
            domain: "docs.example.com".to_string(),
            server_name: "web1".to_string(),
            memory_limit_mb: 512,
            at: DateTime::<Utc>::from_timestamp(1_796_221_404, 0).unwrap_or_default(),
            memory_peak_bytes: peak,
            kills,
            stored_through: DateTime::<Utc>::from_timestamp(1_796_221_434, 0).unwrap_or_default(),
        }
    }

    #[test]
    fn text_names_the_site_the_peak_and_the_count() {
        assert_eq!(
            alert_text(&alert(1, Some(536_870_912))),
            "Setu: site docs (docs.example.com) on server web1 was killed: out of memory (peak 512 MiB of 512 MB)."
        );
        assert_eq!(
            alert_text(&alert(3, None)),
            "Setu: site docs (docs.example.com) on server web1 was killed 3 times: out of memory (limit 512 MB)."
        );
    }

    #[test]
    fn signature_covers_the_timestamp_and_the_body() {
        let sig = signature(b"k", 1_700_000_000, b"{}");
        assert_eq!(
            sig,
            format!(
                "sha256={}",
                hex::encode(hmac_sha256(b"k", b"1700000000.{}"))
            )
        );
        assert_ne!(sig, signature(b"k", 1_700_000_001, b"{}"));
    }

    #[test]
    fn body_links_the_site_page() {
        let url = url::Url::parse("https://panel.example.com/").unwrap_or_else(|_| unreachable!());
        let b = alert_body(&alert(2, Some(1 << 20)), &url);
        assert_eq!(b["event"], EVENT_OOM_KILL);
        assert_eq!(b["site"]["url"], "https://panel.example.com/sites/s1");
        assert_eq!(b["kills"], 2);
        assert_eq!(b["memory_peak_bytes"], 1 << 20);
        assert_eq!(b["at"], "2026-12-02T14:23:24Z");
    }
}
