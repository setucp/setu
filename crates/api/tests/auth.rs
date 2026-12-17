// Test crate: a panic is the failure report (R146).
#![allow(clippy::unwrap_used, clippy::expect_used)]
//! Auth integration tests (plan Task 7, spec §7): the session cookie,
//! logout and password changes ending sessions, the login limiter per
//! client IP, which `X-Forwarded-For` is believed, and the `Origin`
//! guard on mutations.

mod common;

use serde_json::{json, Value};
use setu_api::state::{AccountTarget, MAX_QUEUE_REFUNDS_PER_IP};
use setu_api::testing::{bare_client, new_client, TestOptions, TestServer};
use setu_jobs::testing::FakeAgent;
use setu_testkit::TestDb;

fn session_cookie(headers: &reqwest::header::HeaderMap) -> String {
    headers
        .get_all("set-cookie")
        .iter()
        .map(|v| v.to_str().expect("set-cookie is ascii").to_string())
        .find(|c| c.starts_with("setu_session="))
        .expect("the response sets the session cookie")
}

/// `setu_session=<value>` from a `Set-Cookie` line.
fn cookie_pair(set_cookie: &str) -> String {
    set_cookie
        .split(';')
        .next()
        .expect("cookie pair")
        .to_string()
}

async fn me_with_cookie(srv: &TestServer, pair: &str) -> reqwest::StatusCode {
    bare_client()
        .get(srv.url("/api/v1/auth/me"))
        .header("cookie", pair)
        .send()
        .await
        .expect("me sends")
        .status()
}

#[tokio::test]
async fn login_sets_cookie_and_me_works() {
    let tdb = TestDb::new().await;
    let srv = TestServer::spawn(tdb, FakeAgent::new()).await;
    let op = srv
        .create_operator("owner", "correct-horse-1", "owner")
        .await;

    let resp = srv.login(&srv.client, &op.email, "correct-horse-1").await;
    assert_eq!(resp.status(), reqwest::StatusCode::OK);
    let set = session_cookie(resp.headers());
    for attr in ["HttpOnly", "SameSite=Lax", "Path=/"] {
        assert!(set.contains(attr), "cookie lacks {attr}: {set}");
    }
    // The cookie is the random value; only its hash is stored.
    let pair = cookie_pair(&set);
    let value = pair.trim_start_matches("setu_session=");
    assert!(value.len() >= 43, "32 random bytes: {value}");
    let stored: Vec<String> = sqlx::query_scalar("SELECT id_hash FROM sessions")
        .fetch_all(srv.db.pool())
        .await
        .expect("sessions");
    assert!(
        stored.iter().all(|h| h != value),
        "cookie stored in plaintext"
    );

    let me = srv
        .client
        .get(srv.url("/api/v1/auth/me"))
        .send()
        .await
        .expect("me sends");
    assert_eq!(me.status(), reqwest::StatusCode::OK);
    // Authenticated responses slide the browser's cookie too.
    let refreshed = session_cookie(me.headers());
    assert_eq!(cookie_pair(&refreshed), pair);
    let body: Value = me.json().await.expect("me json");
    assert_eq!(body["email"], json!(op.email));
    assert_eq!(body["role"], json!("owner"));

    // Logout destroys the row: the old cookie no longer works anywhere.
    let out = srv
        .client
        .post(srv.url("/api/v1/auth/logout"))
        .send()
        .await
        .expect("logout sends");
    assert_eq!(out.status(), reqwest::StatusCode::NO_CONTENT);
    assert!(session_cookie(out.headers()).contains("Max-Age=0"));
    assert_eq!(
        me_with_cookie(&srv, &pair).await,
        reqwest::StatusCode::UNAUTHORIZED
    );
    let n: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM sessions")
        .fetch_one(srv.db.pool())
        .await
        .expect("count");
    assert_eq!(n, 0);
}

#[tokio::test]
#[allow(clippy::similar_names)] // reviewed: kept as-is (R150)
async fn cookie_is_secure_only_for_https_public_url() {
    let tdb = TestDb::new().await;
    let srv = TestServer::spawn(tdb, FakeAgent::new()).await;
    let op = srv
        .create_operator("owner", "correct-horse-1", "owner")
        .await;
    let resp = srv.login(&srv.client, &op.email, "correct-horse-1").await;
    assert_eq!(resp.status(), reqwest::StatusCode::OK);
    let http_cookie = session_cookie(resp.headers());
    assert!(
        !http_cookie.to_ascii_lowercase().contains("secure"),
        "http cookie must not be Secure, got: {http_cookie}"
    );

    // `https` public URL (transport stays plain http in tests).
    let tdb = TestDb::new().await;
    let https_url: url::Url = "https://control.example".parse().expect("https url parses");
    let srv = TestServer::spawn_with_public_url(tdb, FakeAgent::new(), https_url).await;
    let op = srv
        .create_operator("owner", "correct-horse-1", "owner")
        .await;
    let resp = srv.login(&srv.client, &op.email, "correct-horse-1").await;
    assert_eq!(resp.status(), reqwest::StatusCode::OK);
    let https_cookie = session_cookie(resp.headers());
    assert!(
        https_cookie.ends_with("; Secure"),
        "https cookie must be Secure, got: {https_cookie}"
    );
}

#[tokio::test]
async fn password_change_logs_out_other_sessions() {
    let tdb = TestDb::new().await;
    let srv = TestServer::spawn(tdb, FakeAgent::new()).await;
    let op = srv
        .create_operator("viewer", "correct-horse-1", "viewer")
        .await;
    let laptop = new_client();
    let phone = new_client();
    for c in [&laptop, &phone] {
        let r = srv.login(c, &op.email, "correct-horse-1").await;
        assert_eq!(r.status(), reqwest::StatusCode::OK);
    }
    let url = srv.url(&format!("/api/v1/operators/{}/password", op.id));

    // Your own password needs the current one.
    let wrong = laptop
        .put(&url)
        .json(&json!({"current_password": "nope-nope-1", "password": "new-horse-22"}))
        .send()
        .await
        .expect("put sends");
    assert_eq!(wrong.status(), reqwest::StatusCode::FORBIDDEN);
    let ok = laptop
        .put(&url)
        .json(&json!({"current_password": "correct-horse-1", "password": "new-horse-22"}))
        .send()
        .await
        .expect("put sends");
    assert_eq!(ok.status(), reqwest::StatusCode::NO_CONTENT);

    // The other session is gone; this browser got a fresh one.
    let phone_me = phone
        .get(srv.url("/api/v1/auth/me"))
        .send()
        .await
        .expect("me sends");
    assert_eq!(phone_me.status(), reqwest::StatusCode::UNAUTHORIZED);
    let laptop_me = laptop
        .get(srv.url("/api/v1/auth/me"))
        .send()
        .await
        .expect("me sends");
    assert_eq!(laptop_me.status(), reqwest::StatusCode::OK);
    let relog = srv.login(&phone, &op.email, "new-horse-22").await;
    assert_eq!(relog.status(), reqwest::StatusCode::OK);

    // A viewer cannot set someone else's password; the owner can, and
    // that ends the target's sessions.
    let other = srv
        .create_operator("operator", "correct-horse-1", "operator")
        .await;
    let other_client = new_client();
    srv.login(&other_client, &other.email, "correct-horse-1")
        .await;
    let other_url = srv.url(&format!("/api/v1/operators/{}/password", other.id));
    let denied = laptop
        .put(&other_url)
        .json(&json!({"password": "taken-over-1"}))
        .send()
        .await
        .expect("put sends");
    assert_eq!(denied.status(), reqwest::StatusCode::FORBIDDEN);
    let owner = srv.login_as_owner().await;
    let reset = owner
        .put(&other_url)
        .json(&json!({"password": "reset-by-owner-1"}))
        .send()
        .await
        .expect("put sends");
    assert_eq!(reset.status(), reqwest::StatusCode::NO_CONTENT);
    let other_me = other_client
        .get(srv.url("/api/v1/auth/me"))
        .send()
        .await
        .expect("me sends");
    assert_eq!(other_me.status(), reqwest::StatusCode::UNAUTHORIZED);
    let audit = srv.db.audit().list_recent(50).await.expect("audit");
    assert_eq!(
        audit
            .iter()
            .filter(|a| a.action == "operator.password")
            .count(),
        2
    );
}

#[tokio::test]
async fn login_rate_limited_after_10_per_ip() {
    let tdb = TestDb::new().await;
    let srv = TestServer::spawn(tdb, FakeAgent::new()).await;
    let op = srv
        .create_operator("owner", "correct-horse-1", "owner")
        .await;
    // The test client is a trusted proxy (127.0.0.1): the limiter keys on
    // the forwarded client.
    let login = |ip: &'static str, password: &'static str| {
        new_client()
            .post(srv.url("/api/v1/auth/login"))
            .header("x-forwarded-for", ip)
            .json(&json!({"email": op.email, "password": password}))
            .send()
    };
    for i in 1..=10 {
        let resp = login("198.51.100.1", "wrong-password")
            .await
            .expect("login");
        assert_eq!(
            resp.status(),
            reqwest::StatusCode::UNAUTHORIZED,
            "failure {i} must be 401"
        );
    }
    let limited = login("198.51.100.1", "correct-horse-1")
        .await
        .expect("login");
    assert_eq!(
        limited.status(),
        reqwest::StatusCode::TOO_MANY_REQUESTS,
        "11th attempt from that IP is 429, even with the right password"
    );
    let body: Value = limited.json().await.expect("429 body is json");
    assert_eq!(body["error"]["code"], json!("rate_limited"));
    let other = login("198.51.100.2", "correct-horse-1")
        .await
        .expect("login");
    assert_eq!(
        other.status(),
        reqwest::StatusCode::OK,
        "another client IP is not limited"
    );
}

/// S-M5: an IPv6 client counts by its /64, so ten tries from ten addresses
/// of one /64 use up its budget; another /64 is not limited.
#[tokio::test]
async fn ipv6_clients_are_limited_per_64() {
    let tdb = TestDb::new().await;
    let srv = TestServer::spawn(tdb, FakeAgent::new()).await;
    let op = srv
        .create_operator("owner", "correct-horse-1", "owner")
        .await;
    let login = |ip: String, password: &'static str| {
        new_client()
            .post(srv.url("/api/v1/auth/login"))
            .header("x-forwarded-for", ip)
            .json(&json!({"email": op.email, "password": password}))
            .send()
    };
    for i in 1..=10 {
        let resp = login(format!("2001:db8:5:6::{i:x}"), "wrong-password")
            .await
            .expect("login");
        assert_eq!(resp.status(), reqwest::StatusCode::UNAUTHORIZED, "try {i}");
    }
    let limited = login("2001:db8:5:6:ffff::b".into(), "correct-horse-1")
        .await
        .expect("login");
    assert_eq!(
        limited.status(),
        reqwest::StatusCode::TOO_MANY_REQUESTS,
        "the 11th address of the /64 is 429"
    );
    let other = login("2001:db8:5:7::1".into(), "correct-horse-1")
        .await
        .expect("login");
    assert_eq!(
        other.status(),
        reqwest::StatusCode::OK,
        "another /64 is not"
    );
}

/// Review 75d1ba4: a failed login for a real account is counted in the
/// never-evicted operators table, one for an unknown email in the capped
/// one (the handler passes `is_operator` from its lookup).
#[tokio::test]
async fn a_real_account_and_an_unknown_email_are_counted_in_their_own_tables() {
    let tdb = TestDb::new().await;
    let srv = TestServer::spawn(tdb, FakeAgent::new()).await;
    let op = srv
        .create_operator("owner", "correct-horse-1", "owner")
        .await;
    for email in [op.email.clone(), "nobody@example.com".to_string()] {
        let resp = new_client()
            .post(srv.url("/api/v1/auth/login"))
            .header("x-forwarded-for", "198.51.100.7")
            .json(&json!({"email": email, "password": "wrong-password"}))
            .send()
            .await
            .expect("login");
        assert_eq!(resp.status(), reqwest::StatusCode::UNAUTHORIZED);
    }
    assert_eq!(srv.state.account_table_sizes().await, (1, 1));
}

/// S-M5: an account takes 50 failures an hour from any address, then 429,
/// whichever address asks; a refused try costs the address nothing, and a
/// different account is not affected.
#[tokio::test]
async fn an_account_is_limited_across_addresses() {
    let tdb = TestDb::new().await;
    let srv = TestServer::spawn(tdb, FakeAgent::new()).await;
    let op = srv
        .create_operator("owner", "correct-horse-1", "owner")
        .await;
    let login = |ip: String, email: String, password: &'static str| {
        new_client()
            .post(srv.url("/api/v1/auth/login"))
            .header("x-forwarded-for", ip)
            .json(&json!({"email": email, "password": password}))
            .send()
    };
    // Five addresses, ten failures each: none of them hits its own limit.
    for a in 1..=5u8 {
        for i in 1..=10 {
            let resp = login(
                format!("198.51.100.{a}"),
                op.email.clone(),
                "wrong-password",
            )
            .await
            .expect("login");
            assert_eq!(resp.status(), reqwest::StatusCode::UNAUTHORIZED, "{a}/{i}");
        }
    }
    assert_eq!(
        srv.state
            .account_attempts(AccountTarget::Operator(&op.id))
            .await,
        50
    );
    let limited = login(
        "198.51.100.9".into(),
        op.email.to_uppercase(),
        "correct-horse-1",
    )
    .await
    .expect("login");
    assert_eq!(
        limited.status(),
        reqwest::StatusCode::TOO_MANY_REQUESTS,
        "the account is limited from a fresh address, in any letter case"
    );
    let ip: std::net::IpAddr = "198.51.100.9".parse().expect("ip");
    assert_eq!(
        srv.state.login_attempts(ip).await,
        0,
        "not charged to the address"
    );
    let unknown = login("198.51.100.9".into(), "nobody@example.com".into(), "x")
        .await
        .expect("login");
    assert_eq!(
        unknown.status(),
        reqwest::StatusCode::UNAUTHORIZED,
        "other accounts are not"
    );
}

/// Review 0adf3f9, 5: others failing at the account from two addresses
/// lock it for new addresses, not for the /64 its operator logged in from.
#[tokio::test]
async fn others_cannot_lock_an_operator_out_of_a_known_address() {
    let tdb = TestDb::new().await;
    let srv = TestServer::spawn(tdb, FakeAgent::new()).await;
    let op = srv
        .create_operator("owner", "correct-horse-1", "owner")
        .await;
    let login = |ip: &str, password: &'static str| {
        new_client()
            .post(srv.url("/api/v1/auth/login"))
            .header("x-forwarded-for", ip.to_string())
            .json(&json!({"email": op.email.clone(), "password": password}))
            .send()
    };
    let home = login("2001:db8:1:2::5", "correct-horse-1")
        .await
        .expect("login");
    assert_eq!(home.status(), reqwest::StatusCode::OK);
    // 40 from one address (four windows' worth, here at once: the second
    // address is a second /64) and 10 from another.
    for (ip, n) in [
        ("198.51.100.1", 10),
        ("198.51.100.2", 10),
        ("198.51.100.3", 10),
        ("198.51.100.4", 10),
        ("203.0.113.7", 10),
    ] {
        for i in 0..n {
            let r = login(ip, "wrong-password").await.expect("login");
            assert_eq!(r.status(), reqwest::StatusCode::UNAUTHORIZED, "{ip}/{i}");
        }
    }
    assert_eq!(
        srv.state
            .account_attempts(AccountTarget::Operator(&op.id))
            .await,
        50
    );
    let fresh = login("192.0.2.44", "correct-horse-1").await.expect("login");
    assert_eq!(fresh.status(), reqwest::StatusCode::TOO_MANY_REQUESTS);
    let again = login("2001:db8:1:2::99", "correct-horse-1")
        .await
        .expect("login");
    assert_eq!(
        again.status(),
        reqwest::StatusCode::OK,
        "the operator's /64 still logs in"
    );
}

async fn audit_ip_of_login(srv: &TestServer, email: &str) -> Option<String> {
    srv.db
        .audit()
        .list_recent(50)
        .await
        .expect("audit")
        .into_iter()
        .find(|a| a.action == "auth.login" && a.target_id.as_deref() == Some(email))
        .and_then(|a| a.ip)
}

#[tokio::test]
async fn forwarded_for_trusted_only_from_trusted_proxy_or_unix_peer() {
    // TCP peer 127.0.0.1 inside trusted_proxies: the header is believed
    // (rightmost untrusted hop; a forged left part is ignored).
    let tdb = TestDb::new().await;
    let srv = TestServer::spawn(tdb, FakeAgent::new()).await;
    let op = srv
        .create_operator("viewer", "correct-horse-1", "viewer")
        .await;
    let resp = new_client()
        .post(srv.url("/api/v1/auth/login"))
        .header("x-forwarded-for", "6.6.6.6, 203.0.113.7")
        .json(&json!({"email": op.email, "password": "correct-horse-1"}))
        .send()
        .await
        .expect("login");
    assert_eq!(resp.status(), reqwest::StatusCode::OK);
    assert_eq!(
        audit_ip_of_login(&srv, &op.email).await.as_deref(),
        Some("203.0.113.7")
    );

    // TCP peer outside trusted_proxies: the header is ignored.
    let tdb = TestDb::new().await;
    let opts = TestOptions {
        trusted_proxies: Some(vec!["10.0.0.0/8".parse().expect("net")]),
        ..TestOptions::default()
    };
    let srv = TestServer::spawn_with(tdb, FakeAgent::new(), opts).await;
    let op = srv
        .create_operator("viewer", "correct-horse-1", "viewer")
        .await;
    let resp = new_client()
        .post(srv.url("/api/v1/auth/login"))
        .header("x-forwarded-for", "203.0.113.7")
        .json(&json!({"email": op.email, "password": "correct-horse-1"}))
        .send()
        .await
        .expect("login");
    assert_eq!(resp.status(), reqwest::StatusCode::OK);
    assert_eq!(
        audit_ip_of_login(&srv, &op.email).await.as_deref(),
        Some("127.0.0.1")
    );

    // Unix peer (Caddy by construction): believed whatever
    // trusted_proxies says.
    let dir = tempfile::tempdir().expect("tempdir");
    let sock = dir.path().join("http.sock");
    let _unix = srv.serve_unix(&sock).await;
    let op = srv
        .create_operator("viewer", "correct-horse-1", "viewer")
        .await;
    let body = json!({"email": op.email, "password": "correct-horse-1"}).to_string();
    let (status, _, _) = common::unix_request(
        &sock,
        "POST",
        "/api/v1/auth/login",
        &[
            ("x-forwarded-for", "198.51.100.23"),
            ("sec-fetch-site", "same-origin"),
            ("content-type", "application/json"),
        ],
        body,
    )
    .await;
    assert_eq!(status, 200);
    assert_eq!(
        audit_ip_of_login(&srv, &op.email).await.as_deref(),
        Some("198.51.100.23")
    );
}

#[tokio::test]
async fn mutation_without_matching_origin_is_403() {
    let tdb = TestDb::new().await;
    let srv = TestServer::spawn(tdb, FakeAgent::new()).await;
    let owner = srv.login_as_owner().await;
    let post = |client: &reqwest::Client, headers: &[(&'static str, String)]| {
        let mut req = client
            .post(srv.url("/api/v1/servers"))
            .json(&json!({"name": format!("o-{}", setu_common::new_id())}));
        for (k, v) in headers {
            req = req.header(*k, v.clone());
        }
        req.send()
    };

    // A cross-site page riding the owner's cookie.
    let cross = post(
        &owner,
        &[
            ("origin", "https://evil.example".to_string()),
            ("sec-fetch-site", "cross-site".to_string()),
        ],
    )
    .await
    .expect("post");
    assert_eq!(cross.status(), reqwest::StatusCode::FORBIDDEN);
    let err: Value = cross.json().await.expect("json");
    assert_eq!(err["error"]["code"], json!("forbidden"));
    // Same-site but another origin is still refused.
    let sibling = post(
        &owner,
        &[
            ("origin", "http://127.0.0.1:1".to_string()),
            ("sec-fetch-site", "same-site".to_string()),
        ],
    )
    .await
    .expect("post");
    assert_eq!(sibling.status(), reqwest::StatusCode::FORBIDDEN);
    // Neither header (a non-browser client): refused too, even for login.
    let bare = bare_client();
    let login = bare
        .post(srv.url("/api/v1/auth/login"))
        .json(&json!({"email": "x@example.com", "password": "whatever-1"}))
        .send()
        .await
        .expect("login");
    assert_eq!(login.status(), reqwest::StatusCode::FORBIDDEN);
    // `Origin` equal to the public URL passes the guard (then 401: no
    // session) — and with the owner's cookie it creates the server.
    let named = bare
        .post(srv.url("/api/v1/servers"))
        .header("origin", srv.origin())
        .json(&json!({"name": "o-anon"}))
        .send()
        .await
        .expect("post");
    assert_eq!(named.status(), reqwest::StatusCode::UNAUTHORIZED);
    let ok = post(&owner, &[("origin", srv.origin())])
        .await
        .expect("post");
    assert_eq!(ok.status(), reqwest::StatusCode::CREATED);
    // Reads are not guarded.
    let read = bare
        .get(srv.url("/api/v1/setup"))
        .send()
        .await
        .expect("get");
    assert_eq!(read.status(), reqwest::StatusCode::OK);
}

/// The limiter counts an attempt before the (slow) argon2 verify, under
/// its lock: 20 wrong passwords sent at once from one IP are all
/// counted, so only the first 10 reach the verify (401) and the rest are
/// 429 — none slip through between check and record (I4).
#[tokio::test]
async fn concurrent_wrong_logins_are_all_counted() {
    let tdb = TestDb::new().await;
    let srv = TestServer::spawn(tdb, FakeAgent::new()).await;
    let op = srv
        .create_operator("owner", "correct-horse-1", "owner")
        .await;
    let attempts = (0..20).map(|_| {
        new_client()
            .post(srv.url("/api/v1/auth/login"))
            .header("x-forwarded-for", "198.51.100.7")
            .json(&json!({"email": op.email, "password": "wrong-password"}))
            .send()
    });
    let statuses: Vec<reqwest::StatusCode> = futures::future::join_all(attempts)
        .await
        .into_iter()
        .map(|r| r.expect("login sends").status())
        .collect();
    let unauthorized = statuses
        .iter()
        .filter(|s| **s == reqwest::StatusCode::UNAUTHORIZED)
        .count();
    let limited = statuses
        .iter()
        .filter(|s| **s == reqwest::StatusCode::TOO_MANY_REQUESTS)
        .count();
    assert_eq!((unauthorized, limited), (10, 10), "{statuses:?}");
    let ip: std::net::IpAddr = "198.51.100.7".parse().expect("ip");
    assert_eq!(
        srv.state.login_attempts(ip).await,
        10,
        "counter at the limit"
    );
}

/// Changing your own password re-checks the current one under the same
/// per-IP limiter as login: 10 wrong guesses, then 429 (M12).
#[tokio::test]
async fn own_password_change_is_rate_limited() {
    let tdb = TestDb::new().await;
    let srv = TestServer::spawn(tdb, FakeAgent::new()).await;
    let op = srv
        .create_operator("viewer", "correct-horse-1", "viewer")
        .await;
    let client = new_client();
    let r = srv.login(&client, &op.email, "correct-horse-1").await;
    assert_eq!(r.status(), reqwest::StatusCode::OK);
    let url = srv.url(&format!("/api/v1/operators/{}/password", op.id));
    for i in 1..=10 {
        let wrong = client
            .put(&url)
            .json(&json!({"current_password": "nope-nope-1", "password": "new-horse-22"}))
            .send()
            .await
            .expect("put sends");
        assert_eq!(wrong.status(), reqwest::StatusCode::FORBIDDEN, "guess {i}");
    }
    let limited = client
        .put(&url)
        .json(&json!({"current_password": "correct-horse-1", "password": "new-horse-22"}))
        .send()
        .await
        .expect("put sends");
    assert_eq!(limited.status(), reqwest::StatusCode::TOO_MANY_REQUESTS);
}

#[tokio::test]
async fn delete_operator_refusals_audit_and_session_teardown() {
    let tdb = TestDb::new().await;
    let srv = TestServer::spawn(tdb, FakeAgent::new()).await;
    let owner_op = srv
        .create_operator("owner", "correct-horse-1", "owner")
        .await;
    let owner = new_client();
    srv.login(&owner, &owner_op.email, "correct-horse-1").await;
    let viewer = srv.login_as("viewer").await;
    let target = srv
        .create_operator("ops", "correct-horse-1", "operator")
        .await;
    let target_client = new_client();
    srv.login(&target_client, &target.email, "correct-horse-1")
        .await;
    let url = |id: &str| srv.url(&format!("/api/v1/operators/{id}"));

    let r = viewer
        .delete(url(&target.id))
        .send()
        .await
        .expect("delete sends");
    assert_eq!(r.status(), reqwest::StatusCode::FORBIDDEN, "owner only");
    let r = owner
        .delete(url(&owner_op.id))
        .send()
        .await
        .expect("delete sends");
    assert_eq!(r.status(), reqwest::StatusCode::CONFLICT, "not yourself");
    let r = owner
        .delete(url("does-not-exist"))
        .send()
        .await
        .expect("delete sends");
    assert_eq!(r.status(), reqwest::StatusCode::NOT_FOUND);

    let r = owner
        .delete(url(&target.id))
        .send()
        .await
        .expect("delete sends");
    assert_eq!(r.status(), reqwest::StatusCode::NO_CONTENT);
    let me = target_client
        .get(srv.url("/api/v1/auth/me"))
        .send()
        .await
        .expect("me sends");
    assert_eq!(
        me.status(),
        reqwest::StatusCode::UNAUTHORIZED,
        "sessions destroyed"
    );
    let audit = srv.db.audit().list_recent(50).await.expect("audit");
    let row = audit
        .iter()
        .find(|a| a.action == "operator.delete")
        .expect("audited");
    assert_eq!(row.target_id.as_deref(), Some(target.email.as_str()));
}

/// S-L14: every response of the real router (API, unknown-path fallback,
/// health) carries the browser security headers; HSTS only for an `https`
/// `public_url`.
#[tokio::test]
async fn every_response_carries_browser_security_headers() {
    let srv = TestServer::spawn(TestDb::new().await, FakeAgent::new()).await;
    for path in ["/healthz", "/api/v1/setup", "/api/v1/nope", "/sites/x"] {
        let resp = srv.client.get(srv.url(path)).send().await.expect(path);
        let h = resp.headers();
        assert_eq!(
            h["content-security-policy"],
            setu_api::security_headers::CONTENT_SECURITY_POLICY,
            "{path}"
        );
        assert_eq!(h["x-frame-options"], "DENY", "{path}");
        assert_eq!(h["x-content-type-options"], "nosniff", "{path}");
        assert!(h.get("strict-transport-security").is_none(), "{path}");
    }

    let https_url: url::Url = "https://control.example".parse().expect("https url parses");
    let srv =
        TestServer::spawn_with_public_url(TestDb::new().await, FakeAgent::new(), https_url).await;
    let resp = srv
        .client
        .get(srv.url("/healthz"))
        .send()
        .await
        .expect("healthz");
    assert_eq!(
        resp.headers()["strict-transport-security"],
        setu_api::security_headers::STRICT_TRANSPORT_SECURITY
    );
}

/// S-L5: below owner the audit log carries no client IP and no target on
/// operator, login and setup rows (operator emails and ids); the owner
/// sees every field, and other rows keep their target for everyone.
#[tokio::test]
async fn audit_rows_are_masked_below_owner() {
    let tdb = TestDb::new().await;
    let srv = TestServer::spawn(tdb, FakeAgent::new()).await;
    let owner = srv.login_as_owner().await;
    let audit = srv.db.audit();
    let rows = [
        ("operator.create", "someone@example.com"),
        ("auth.login", "owner-login@example.com"),
        ("setup.create-owner", "first@example.com"),
        ("site.create", "site-kept-1"),
    ];
    for (action, target) in rows {
        audit
            .record(None, action, None, Some(target), Some("203.0.113.7"))
            .await
            .expect("record");
    }
    let fetch = |client: reqwest::Client| {
        let url = srv.url("/api/v1/audit?limit=500");
        async move {
            let body: Value = client
                .get(url)
                .send()
                .await
                .expect("audit sends")
                .json()
                .await
                .expect("json");
            body["audit"].as_array().expect("audit array").clone()
        }
    };
    let seen = fetch(owner).await;
    for (action, target) in rows {
        let r = seen
            .iter()
            .find(|r| r["action"] == json!(action) && r["target"] == json!(target))
            .unwrap_or_else(|| panic!("owner sees {action}"));
        assert_eq!(r["ip"], json!("203.0.113.7"), "owner sees the ip");
    }
    for role in ["operator", "viewer"] {
        let list = fetch(srv.login_as(role).await).await;
        assert!(
            list.iter().all(|r| r["ip"].is_null()),
            "{role} sees no ip: {list:?}"
        );
        for action in ["operator.create", "auth.login", "setup.create-owner"] {
            assert!(
                list.iter()
                    .filter(|r| r["action"] == json!(action))
                    .all(|r| r["target"].is_null()),
                "{role} sees no {action} target"
            );
        }
        assert!(
            list.iter()
                .any(|r| r["action"] == json!("site.create") && r["target"] == json!("site-kept-1")),
            "{role} sees the site.create target"
        );
    }
}

/// Client with a generous timeout for requests intentionally held in a
/// saturated argon2 queue during tests (debug-mode argon2 can take >1 s on
/// busy 2-CPU runners).
fn patient_client() -> reqwest::Client {
    let mut headers = reqwest::header::HeaderMap::new();
    headers.insert(
        "sec-fetch-site",
        reqwest::header::HeaderValue::from_static("same-origin"),
    );
    reqwest::Client::builder()
        .cookie_store(true)
        .default_headers(headers)
        .timeout(std::time::Duration::from_secs(60))
        .build()
        .expect("patient client builds")
}

/// Hold every general-lane permit and spawn `count` unknown-address logins
/// until all `count` are waiting in the general argon2 queue.
async fn fill_general_argon2_queue(
    srv: &TestServer,
    count: usize,
) -> (
    Vec<tokio::sync::OwnedSemaphorePermit>,
    Vec<tokio::task::JoinHandle<reqwest::StatusCode>>,
) {
    let held = srv.state.argon2.hold_general_permits().await;
    let mut queued = Vec::with_capacity(count);
    for i in 1..=count {
        let url = srv.url("/api/v1/auth/login");
        let ip = format!("198.51.100.{i}");
        queued.push(tokio::spawn(async move {
            patient_client()
                .post(url)
                .header("x-forwarded-for", ip)
                .json(&json!({
                    "email": format!("unknown{i}@example.com"),
                    "password": "wrong-password"
                }))
                .send()
                .await
                .expect("queued login")
                .status()
        }));
    }
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
    while srv.state.argon2.general_waiting() < count {
        assert!(
            tokio::time::Instant::now() < deadline,
            "general argon2 queue did not fill (got {})",
            srv.state.argon2.general_waiting()
        );
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    (held, queued)
}

/// With the general argon2 waiting cap full of unknown-address logins:
/// - another unknown-address login gets 429 and has its IP and account
///   limiter charges refunded so retries are not blocked once the queue clears;
/// - a returning operator from a known address (/64 in `audit_log`) still
///   runs via the reserved permit.
#[tokio::test]
async fn known_address_login_runs_when_argon2_waiting_cap_is_full() {
    const GENERAL_QUEUE: usize = 2;
    let tdb = TestDb::new().await;
    let opts = TestOptions {
        argon2: Some(setu_api::auth::Argon2Pool::with_caps(
            1,
            GENERAL_QUEUE,
            1,
            2,
        )),
        ..TestOptions::default()
    };
    let srv = TestServer::spawn_with(tdb, FakeAgent::new(), opts).await;
    let op = srv
        .create_operator("owner", "correct-horse-1", "owner")
        .await;
    let login = |ip: &str, email: &str, password: &'static str| {
        new_client()
            .post(srv.url("/api/v1/auth/login"))
            .header("x-forwarded-for", ip.to_string())
            .json(&json!({"email": email, "password": password}))
            .send()
    };

    // Establish 2001:db8:1:2::/64 as a known address for this operator.
    let home = login("2001:db8:1:2::5", &op.email, "correct-horse-1")
        .await
        .expect("initial login");
    assert_eq!(home.status(), reqwest::StatusCode::OK);

    let (held, queued) = fill_general_argon2_queue(&srv, GENERAL_QUEUE).await;

    // Up to MAX_QUEUE_REFUNDS_PER_IP overflow attempts from one unknown
    // address get 429 from the argon2 queue without consuming the per-IP or
    // per-account failure budget.
    for attempt in 0..MAX_QUEUE_REFUNDS_PER_IP {
        let r = login("198.51.100.99", &op.email, "correct-horse-1")
            .await
            .expect("overflow login");
        assert_eq!(
            r.status(),
            reqwest::StatusCode::TOO_MANY_REQUESTS,
            "unknown address attempt {attempt} must be 429 when queue is full"
        );
        let body: Value = r.json().await.expect("json");
        assert_eq!(body["error"]["code"], json!("rate_limited"));
    }
    let unknown_email = login("198.51.100.100", "nobody@example.com", "correct-horse-1")
        .await
        .expect("overflow unknown email");
    assert_eq!(
        unknown_email.status(),
        reqwest::StatusCode::TOO_MANY_REQUESTS
    );
    let ip99: std::net::IpAddr = "198.51.100.99".parse().expect("ip");
    let ip100: std::net::IpAddr = "198.51.100.100".parse().expect("ip");
    assert_eq!(srv.state.login_attempts(ip99).await, 0);
    assert_eq!(srv.state.login_attempts(ip100).await, 0);
    assert_eq!(
        srv.state
            .account_attempts(AccountTarget::Operator(&op.id))
            .await,
        0
    );

    // Past MAX_QUEUE_REFUNDS_PER_IP queue-429s, further overload requests
    // from one IP keep their IP charge so it cannot repeat DB lookups for free.
    for _ in 0..(MAX_QUEUE_REFUNDS_PER_IP + 10) {
        let r = login("198.51.100.98", &op.email, "correct-horse-1")
            .await
            .expect("flood login");
        assert_eq!(r.status(), reqwest::StatusCode::TOO_MANY_REQUESTS);
    }
    let ip98: std::net::IpAddr = "198.51.100.98".parse().expect("ip");
    assert_eq!(srv.state.login_attempts(ip98).await, 10);

    // While the general queue is still full, the operator's known /64 still runs.
    let wrong = login("2001:db8:1:2::77", &op.email, "wrong-password")
        .await
        .expect("known wrong password");
    assert_eq!(wrong.status(), reqwest::StatusCode::UNAUTHORIZED);
    let ok = login("2001:db8:1:2::99", &op.email, "correct-horse-1")
        .await
        .expect("known login");
    assert_eq!(ok.status(), reqwest::StatusCode::OK);

    // Release the held general permit and confirm the queued logins drain cleanly.
    drop(held);
    for h in queued {
        assert_eq!(h.await.expect("join"), reqwest::StatusCode::UNAUTHORIZED);
    }
    assert_eq!(srv.state.argon2.general_waiting(), 0);

    // The address within the refund cap succeeds on retry; the address that
    // exhausted its refund budget and filled the IP cap is still rate-limited.
    let retry = login("198.51.100.99", &op.email, "correct-horse-1")
        .await
        .expect("retry after queue clears");
    assert_eq!(retry.status(), reqwest::StatusCode::OK);
    let blocked = login("198.51.100.98", &op.email, "correct-horse-1")
        .await
        .expect("blocked after exhausting refund budget");
    assert_eq!(blocked.status(), reqwest::StatusCode::TOO_MANY_REQUESTS);
}

/// Known-address lookup checks the full 30-day window directly (not capped
/// at the 100 newest distinct addresses), and excludes logins older than 30 days.
#[tokio::test]
async fn known_address_checks_full_30_day_window_past_100_rows() {
    let tdb = TestDb::new().await;
    let pool = tdb.pool.clone();
    let opts = TestOptions {
        argon2: Some(setu_api::auth::Argon2Pool::with_caps(1, 1, 1, 1)),
        ..TestOptions::default()
    };
    let srv = TestServer::spawn_with(tdb, FakeAgent::new(), opts).await;
    let op = srv
        .create_operator("owner", "correct-horse-1", "owner")
        .await;

    // Record a login from 2001:db8:1:2::5 inside the 30-day window (10 days ago),
    // one from 203.0.113.55 outside the window (31 days ago), and 120 newer
    // distinct login addresses inside the window.
    sqlx::query(
        "INSERT INTO audit_log (id, operator_id, action, target_kind, target_id, ip, at)
         VALUES ($1, $2, 'auth.login', 'auth', $3, $4, now() - interval '10 days')",
    )
    .bind(setu_common::new_id())
    .bind(&op.id)
    .bind(&op.email)
    .bind("2001:db8:1:2::5")
    .execute(&pool)
    .await
    .expect("insert older in-window login");

    sqlx::query(
        "INSERT INTO audit_log (id, operator_id, action, target_kind, target_id, ip, at)
         VALUES ($1, $2, 'auth.login', 'auth', $3, $4, now() - interval '31 days')",
    )
    .bind(setu_common::new_id())
    .bind(&op.id)
    .bind(&op.email)
    .bind("203.0.113.55")
    .execute(&pool)
    .await
    .expect("insert expired login");

    for i in 1..=120u16 {
        let ip = format!("198.51.{}.{}", 100 + (i / 200), (i % 200) + 1);
        srv.db
            .audit()
            .record(
                Some(&op.id),
                "auth.login",
                Some("auth"),
                Some(&op.email),
                Some(&ip),
            )
            .await
            .expect("insert newer login");
    }

    // Saturate the general lane so only genuinely known addresses succeed.
    let held = srv.state.argon2.hold_general_permits().await;
    let url = srv.url("/api/v1/auth/login");
    let waiter = tokio::spawn(async move {
        patient_client()
            .post(url)
            .header("x-forwarded-for", "192.0.2.1")
            .json(&json!({"email": "blocker@example.com", "password": "wrong-password"}))
            .send()
            .await
            .expect("waiter login")
            .status()
    });
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
    while srv.state.argon2.general_waiting() < 1 {
        assert!(
            tokio::time::Instant::now() < deadline,
            "waiter did not queue"
        );
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }

    // The 10-day-old /64 (behind 120 newer addresses) is still recognized as known.
    let old_known = new_client()
        .post(srv.url("/api/v1/auth/login"))
        .header("x-forwarded-for", "2001:db8:1:2::99")
        .json(&json!({"email": op.email.clone(), "password": "correct-horse-1"}))
        .send()
        .await
        .expect("in-window known login");
    assert_eq!(
        old_known.status(),
        reqwest::StatusCode::OK,
        "address behind >100 newer rows inside 30 days is still known"
    );

    // The 31-day-old address is outside the 30-day window and goes to the full general lane.
    let expired = new_client()
        .post(srv.url("/api/v1/auth/login"))
        .header("x-forwarded-for", "203.0.113.55")
        .json(&json!({"email": op.email.clone(), "password": "correct-horse-1"}))
        .send()
        .await
        .expect("expired login");
    assert_eq!(
        expired.status(),
        reqwest::StatusCode::TOO_MANY_REQUESTS,
        "address older than 30 days is not treated as known"
    );

    drop(held);
    assert_eq!(
        waiter.await.expect("join"),
        reqwest::StatusCode::UNAUTHORIZED
    );
}

/// Operator creation refuses whitespace in emails; legacy whitespace rows are
/// still isolated because known-address and account-limit checks bind to the
/// resolved `operator.id`, not the trimmed email string.
#[tokio::test]
async fn whitespace_email_creation_refused_and_legacy_rows_isolated() {
    let tdb = TestDb::new().await;
    let opts = TestOptions {
        argon2: Some(setu_api::auth::Argon2Pool::with_caps(1, 1, 1, 1)),
        ..TestOptions::default()
    };
    let srv = TestServer::spawn_with(tdb, FakeAgent::new(), opts).await;
    let owner = srv.login_as_owner().await;

    // Creation refuses leading, trailing, or embedded whitespace.
    for bad in [
        " padded@example.com",
        "padded@example.com ",
        "has space@example.com",
    ] {
        let r = owner
            .post(srv.url("/api/v1/operators"))
            .json(&json!({"email": bad, "password": "correct-horse-1", "role": "viewer"}))
            .send()
            .await
            .expect("create operator");
        assert_eq!(r.status(), reqwest::StatusCode::BAD_REQUEST, "{bad:?}");
    }

    // Simulate two legacy rows whose emails differ only by whitespace.
    let hash = setu_api::auth::hash_password("correct-horse-1").expect("hash");
    let op_clean = srv
        .db
        .operators()
        .create("dup@example.com", &hash, "viewer")
        .await
        .expect("clean op");
    let op_padded = srv
        .db
        .operators()
        .create(" dup@example.com ", &hash, "viewer")
        .await
        .expect("padded op");

    // Only `op_clean` has a known-address login from 2001:db8:1:2::/64.
    srv.db
        .audit()
        .record(
            Some(&op_clean.id),
            "auth.login",
            Some("auth"),
            Some(&op_clean.email),
            Some("2001:db8:1:2::5"),
        )
        .await
        .expect("audit");

    let (held, queued) = fill_general_argon2_queue(&srv, 1).await;

    // Logging in as the padded row from `op_clean`'s /64 must NOT inherit
    // `op_clean`'s reserved-lane status.
    let padded_resp = new_client()
        .post(srv.url("/api/v1/auth/login"))
        .header("x-forwarded-for", "2001:db8:1:2::99")
        .json(&json!({"email": " dup@example.com ", "password": "correct-horse-1"}))
        .send()
        .await
        .expect("padded login");
    assert_eq!(
        padded_resp.status(),
        reqwest::StatusCode::TOO_MANY_REQUESTS,
        "padded operator must not use clean operator's known address"
    );

    // `op_clean` itself still logs in on the reserved lane.
    let clean_resp = new_client()
        .post(srv.url("/api/v1/auth/login"))
        .header("x-forwarded-for", "2001:db8:1:2::99")
        .json(&json!({"email": "dup@example.com", "password": "correct-horse-1"}))
        .send()
        .await
        .expect("clean login");
    assert_eq!(clean_resp.status(), reqwest::StatusCode::OK);

    drop(held);
    for h in queued {
        assert_eq!(h.await.expect("join"), reqwest::StatusCode::UNAUTHORIZED);
    }

    // Account failure buckets are also isolated per resolved operator ID.
    let bad = new_client()
        .post(srv.url("/api/v1/auth/login"))
        .header("x-forwarded-for", "198.51.100.77")
        .json(&json!({"email": " dup@example.com ", "password": "wrong-password"}))
        .send()
        .await
        .expect("padded wrong");
    assert_eq!(bad.status(), reqwest::StatusCode::UNAUTHORIZED);
    assert_eq!(
        srv.state
            .account_attempts(AccountTarget::Operator(&op_padded.id))
            .await,
        1
    );
    assert_eq!(
        srv.state
            .account_attempts(AccountTarget::Operator(&op_clean.id))
            .await,
        0
    );
}

/// An IPv4-mapped IPv6 row (`::ffff:203.0.113.7`) in `audit_log` must match
/// the canonical IPv4 address (`203.0.113.7`) and must NOT match `::1` via
/// the all-zero `::/64` prefix.
#[tokio::test]
async fn ipv6_loopback_does_not_match_ipv4_mapped_history() {
    let tdb = TestDb::new().await;
    let opts = TestOptions {
        argon2: Some(setu_api::auth::Argon2Pool::with_caps(1, 1, 1, 1)),
        ..TestOptions::default()
    };
    let srv = TestServer::spawn_with(tdb, FakeAgent::new(), opts).await;
    let op = srv
        .create_operator("owner", "correct-horse-1", "owner")
        .await;

    srv.db
        .audit()
        .record(
            Some(&op.id),
            "auth.login",
            Some("auth"),
            Some(&op.email),
            Some("::ffff:203.0.113.7"),
        )
        .await
        .expect("audit");

    let (held, queued) = fill_general_argon2_queue(&srv, 1).await;

    // `::1` is in `::/64`, but mapped IPv4 rows belong to IPv4, not `::/64`.
    let v6_loopback = new_client()
        .post(srv.url("/api/v1/auth/login"))
        .header("x-forwarded-for", "::1")
        .json(&json!({"email": op.email.clone(), "password": "correct-horse-1"}))
        .send()
        .await
        .expect("v6 loopback login");
    assert_eq!(
        v6_loopback.status(),
        reqwest::StatusCode::TOO_MANY_REQUESTS,
        "::1 must not match ::ffff:203.0.113.7 history"
    );

    // Canonical IPv4 `203.0.113.7` DOES match the mapped history row.
    let v4_ok = new_client()
        .post(srv.url("/api/v1/auth/login"))
        .header("x-forwarded-for", "203.0.113.7")
        .json(&json!({"email": op.email.clone(), "password": "correct-horse-1"}))
        .send()
        .await
        .expect("v4 login");
    assert_eq!(
        v4_ok.status(),
        reqwest::StatusCode::OK,
        "203.0.113.7 matches ::ffff:203.0.113.7 history"
    );

    drop(held);
    for h in queued {
        assert_eq!(h.await.expect("join"), reqwest::StatusCode::UNAUTHORIZED);
    }
}
