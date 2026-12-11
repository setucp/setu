//! Verified downloads into `/var/lib/setu/downloads/<sha256>.tar.gz`.
//!
//! The agent (unprivileged) streams the archive to `<sha256>.part`,
//! hashes while writing, and renames only on a match; a mismatch keeps
//! nothing. The helper then re-opens the file `O_NOFOLLOW`, re-hashes it
//! and extracts it as root (`install`).

use std::path::{Path, PathBuf};

/// Errors from a verified download.
#[derive(Debug, thiserror::Error)]
pub enum DownloadError {
    #[error("download {0} failed: {1}")]
    Fetch(String, String),
    #[error("checksum mismatch for {0}: expected {1}, got {2}")]
    Checksum(String, String, String),
    #[error("invalid sha256: must be 64 hex chars")]
    BadSha,
    #[error("refusing {0}: plain http only to loopback (or with --insecure)")]
    PlainHttp(String),
    #[error("invalid url {0}")]
    BadUrl(String),
    #[error("download I/O for {0}: {1}")]
    Io(String, String),
    #[error("download {0} is larger than {1} bytes")]
    TooLarge(String, u64),
}

/// The largest archive a download keeps (S-L1): a hostile or broken
/// server must not fill `/var/lib/setu/downloads`.
pub const MAX_DOWNLOAD_BYTES: u64 = 2 * 1024 * 1024 * 1024;

/// Redirect hops a download follows; every hop passes [`check_url`].
const MAX_REDIRECTS: usize = 10;

/// What a download may use. `insecure` (agent `--insecure`) allows
/// plain http to any host; https is always allowed.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct DownloadPolicy {
    pub insecure: bool,
}

/// Scheme/host check, before any network I/O.
pub fn check_url(url: &str, policy: &DownloadPolicy) -> Result<(), DownloadError> {
    let parsed = url::Url::parse(url).map_err(|_| DownloadError::BadUrl(url.to_string()))?;
    match parsed.scheme() {
        "https" => Ok(()),
        "http" => {
            let loopback = match parsed.host() {
                Some(url::Host::Ipv4(ip)) => ip.is_loopback(),
                Some(url::Host::Ipv6(ip)) => ip.is_loopback(),
                Some(url::Host::Domain(d)) => d.eq_ignore_ascii_case("localhost"),
                None => false,
            };
            if loopback || policy.insecure {
                Ok(())
            } else {
                Err(DownloadError::PlainHttp(url.to_string()))
            }
        }
        _ => Err(DownloadError::BadUrl(url.to_string())),
    }
}

fn normalise_sha(sha256: &str) -> Result<String, DownloadError> {
    let sha = sha256.to_ascii_lowercase();
    if sha.len() == 64 && sha.bytes().all(|b| b.is_ascii_hexdigit()) {
        Ok(sha)
    } else {
        Err(DownloadError::BadSha)
    }
}

fn sha_of_file(path: &Path) -> Option<String> {
    use sha2::{Digest, Sha256};
    let mut f = std::fs::File::open(path).ok()?;
    let mut h = Sha256::new();
    std::io::copy(&mut f, &mut h).ok()?;
    Some(hex::encode(h.finalize()))
}

/// HTTP deadlines of a download (M17): a dead host fails in `connect`,
/// a stalled transfer at `total`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Timeouts {
    pub connect: std::time::Duration,
    pub total: std::time::Duration,
}

impl Default for Timeouts {
    /// 10 s to connect, 15 minutes overall (the `install` command's TTL).
    fn default() -> Self {
        Self {
            connect: std::time::Duration::from_secs(10),
            total: std::time::Duration::from_mins(15),
        }
    }
}

/// Part files older than this are a dead agent's leftovers.
const STALE_PART_AGE: std::time::Duration = std::time::Duration::from_hours(24);

/// Remove `<downloads_dir>/*.part` files older than a day (run at agent
/// start: a killed agent never removed its in-flight part file). Returns
/// how many went; a missing dir is fine.
pub fn prune_stale_parts(downloads_dir: &Path) -> usize {
    let Ok(entries) = std::fs::read_dir(downloads_dir) else {
        return 0;
    };
    let now = std::time::SystemTime::now();
    let mut removed = 0;
    for entry in entries.flatten() {
        let name = entry.file_name();
        if !name.to_string_lossy().ends_with(".part") {
            continue;
        }
        let Ok(meta) = entry.metadata() else {
            continue;
        };
        let old = meta
            .modified()
            .ok()
            .and_then(|m| now.duration_since(m).ok())
            .is_some_and(|age| age > STALE_PART_AGE);
        if meta.is_file() && old && std::fs::remove_file(entry.path()).is_ok() {
            removed += 1;
        }
    }
    removed
}

/// Download `url` into `<downloads_dir>/<sha256>.tar.gz`, verified.
/// Idempotent: an existing file with the right hash is reused.
pub async fn fetch_verified(
    url: &str,
    sha256: &str,
    downloads_dir: &Path,
    policy: &DownloadPolicy,
) -> Result<PathBuf, DownloadError> {
    fetch_verified_with(url, sha256, downloads_dir, policy, Timeouts::default()).await
}

/// [`fetch_verified`] with explicit [`Timeouts`].
pub async fn fetch_verified_with(
    url: &str,
    sha256: &str,
    downloads_dir: &Path,
    policy: &DownloadPolicy,
    timeouts: Timeouts,
) -> Result<PathBuf, DownloadError> {
    let sha = normalise_sha(sha256)?;
    check_url(url, policy)?;
    let io =
        |p: &Path, e: std::io::Error| DownloadError::Io(p.display().to_string(), e.to_string());
    std::fs::create_dir_all(downloads_dir).map_err(|e| io(downloads_dir, e))?;
    let dest = downloads_dir.join(format!("{sha}.tar.gz"));
    if dest.is_file() && sha_of_file(&dest).as_deref() == Some(sha.as_str()) {
        return Ok(dest);
    }
    // One part file per attempt: two sites installing the same release
    // concurrently (one task per command) must not share it.
    let part = downloads_dir.join(format!("{sha}.{}.part", setu_common::random_hex(6)));
    let result = stream_to(url, &sha, &part, timeouts, *policy, MAX_DOWNLOAD_BYTES).await;
    if let Err(e) = result {
        let _ = std::fs::remove_file(&part);
        return Err(e);
    }
    std::fs::rename(&part, &dest).map_err(|e| {
        let _ = std::fs::remove_file(&part);
        io(&dest, e)
    })?;
    Ok(dest)
}

/// A redirect policy that re-runs [`check_url`] on every hop (S-L1):
/// without it reqwest follows https to plain http, or to any host.
fn redirect_policy(policy: DownloadPolicy) -> reqwest::redirect::Policy {
    reqwest::redirect::Policy::custom(move |attempt| {
        // reqwest has already pushed the current URL: `previous()` is 1 on
        // the first redirect, so `>` follows exactly MAX_REDIRECTS hops.
        if attempt.previous().len() > MAX_REDIRECTS {
            let hop = attempt.url().to_string();
            return attempt.error(DownloadError::Fetch(
                hop,
                format!("more than {MAX_REDIRECTS} redirects"),
            ));
        }
        match check_url(attempt.url().as_str(), &policy) {
            Ok(()) => attempt.follow(),
            Err(e) => attempt.error(e),
        }
    })
}

/// The [`DownloadError`] a redirect hop refused, if that is what ended
/// the request (reqwest wraps it).
fn refused_hop(e: &reqwest::Error) -> Option<DownloadError> {
    let mut source = std::error::Error::source(e);
    while let Some(s) = source {
        if let Some(d) = s.downcast_ref::<DownloadError>() {
            return Some(match d {
                DownloadError::PlainHttp(u) => DownloadError::PlainHttp(u.clone()),
                DownloadError::BadUrl(u) => DownloadError::BadUrl(u.clone()),
                DownloadError::Fetch(u, m) => DownloadError::Fetch(u.clone(), m.clone()),
                // Unreachable: the policy only refuses with the three above.
                other => DownloadError::Fetch(String::new(), other.to_string()),
            });
        }
        source = s.source();
    }
    None
}

async fn stream_to(
    url: &str,
    sha: &str,
    part: &Path,
    timeouts: Timeouts,
    policy: DownloadPolicy,
    max_bytes: u64,
) -> Result<(), DownloadError> {
    use futures::StreamExt;
    use sha2::{Digest, Sha256};
    use tokio::io::AsyncWriteExt;
    let fetch = |e: String| DownloadError::Fetch(url.to_string(), e);
    let client = reqwest::Client::builder()
        .connect_timeout(timeouts.connect)
        .timeout(timeouts.total)
        .redirect(redirect_policy(policy))
        .build()
        .map_err(|e| fetch(e.to_string()))?;
    let resp = client
        .get(url)
        .send()
        .await
        .map_err(|e| refused_hop(&e).unwrap_or_else(|| fetch(e.to_string())))?;
    if !resp.status().is_success() {
        return Err(fetch(format!("HTTP {}", resp.status())));
    }
    let too_large = || DownloadError::TooLarge(url.to_string(), max_bytes);
    if resp.content_length().is_some_and(|n| n > max_bytes) {
        return Err(too_large());
    }
    let io = |e: std::io::Error| DownloadError::Io(part.display().to_string(), e.to_string());
    let mut file = tokio::fs::File::create(part).await.map_err(io)?;
    let mut hasher = Sha256::new();
    let mut stream = resp.bytes_stream();
    let mut written: u64 = 0;
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(|e| fetch(e.to_string()))?;
        written = written.saturating_add(chunk.len() as u64);
        if written > max_bytes {
            return Err(too_large());
        }
        hasher.update(&chunk);
        file.write_all(&chunk).await.map_err(io)?;
    }
    file.flush().await.map_err(io)?;
    file.sync_all().await.map_err(io)?;
    let got = hex::encode(hasher.finalize());
    if got != sha {
        return Err(DownloadError::Checksum(
            url.to_string(),
            sha.to_string(),
            got,
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn serve(body: Vec<u8>) -> String {
        let app = axum::Router::new().route(
            "/a.tar.gz",
            axum::routing::get(move || {
                let b = body.clone();
                async move { axum::body::Body::from(b) }
            }),
        );
        let l = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let addr = l.local_addr().expect("addr");
        tokio::spawn(async move { axum::serve(l, app).await.expect("serve") });
        format!("http://{addr}/a.tar.gz")
    }

    fn sha(b: &[u8]) -> String {
        use sha2::{Digest, Sha256};
        hex::encode(Sha256::digest(b))
    }

    /// A server that answers the headers and then stalls must not hold
    /// an install forever: the overall timeout ends it and the part file
    /// goes (M17).
    #[tokio::test]
    async fn stalled_download_times_out_and_keeps_nothing() {
        let app = axum::Router::new().route(
            "/a.tar.gz",
            axum::routing::get(|| async {
                let stream = futures::stream::unfold(0u8, |n| async move {
                    if n == 0 {
                        Some((Ok::<_, std::io::Error>(vec![1u8; 16]), 1))
                    } else {
                        std::future::pending::<()>().await;
                        None
                    }
                });
                axum::body::Body::from_stream(stream)
            }),
        );
        let l = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let addr = l.local_addr().expect("addr");
        tokio::spawn(async move { axum::serve(l, app).await.expect("serve") });
        let dir = tempfile::tempdir().expect("tempdir");
        let timeouts = Timeouts {
            connect: std::time::Duration::from_secs(2),
            total: std::time::Duration::from_millis(500),
        };
        let started = std::time::Instant::now();
        let err = fetch_verified_with(
            &format!("http://{addr}/a.tar.gz"),
            &sha(b"x"),
            dir.path(),
            &DownloadPolicy::default(),
            timeouts,
        )
        .await
        .expect_err("stalled");
        assert!(matches!(err, DownloadError::Fetch(..)), "{err:?}");
        assert!(started.elapsed() < std::time::Duration::from_secs(10));
        assert_eq!(std::fs::read_dir(dir.path()).expect("ls").count(), 0);
        assert_eq!(Timeouts::default().connect.as_secs(), 10);
        assert_eq!(Timeouts::default().total.as_secs(), 15 * 60);
    }

    /// Part files a killed agent left behind are removed at start once
    /// older than a day; fresh ones (a download in flight) and finished
    /// archives stay.
    #[test]
    fn stale_part_files_are_pruned() {
        let dir = tempfile::tempdir().expect("tempdir");
        let old = dir.path().join("aa.123456.part");
        let fresh = dir.path().join("bb.654321.part");
        let done = dir.path().join("cc.tar.gz");
        for p in [&old, &fresh, &done] {
            std::fs::write(p, b"x").expect("write");
        }
        let two_days = std::time::SystemTime::now() - std::time::Duration::from_hours(48);
        std::fs::File::options()
            .write(true)
            .open(&old)
            .expect("open")
            .set_modified(two_days)
            .expect("mtime");
        std::fs::File::options()
            .write(true)
            .open(&done)
            .expect("open")
            .set_modified(two_days)
            .expect("mtime");
        assert_eq!(prune_stale_parts(dir.path()), 1);
        assert!(!old.exists());
        assert!(fresh.exists() && done.exists());
        assert_eq!(prune_stale_parts(&dir.path().join("missing")), 0);
    }

    #[tokio::test]
    async fn fetch_verified_rejects_wrong_sha_and_keeps_nothing() {
        let dir = tempfile::tempdir().expect("tempdir");
        let url = serve(b"archive bytes".to_vec()).await;
        let wrong = sha(b"something else");
        let err = fetch_verified(&url, &wrong, dir.path(), &DownloadPolicy::default())
            .await
            .expect_err("mismatch");
        assert!(matches!(err, DownloadError::Checksum(..)), "{err:?}");
        let left: Vec<_> = std::fs::read_dir(dir.path()).expect("ls").collect();
        assert!(left.is_empty(), "nothing kept: {left:?}");
        fetch_verified(&url, "zz", dir.path(), &DownloadPolicy::default())
            .await
            .expect_err("bad sha");

        let right = sha(b"archive bytes");
        let path = fetch_verified(
            &url,
            &right.to_uppercase(),
            dir.path(),
            &DownloadPolicy::default(),
        )
        .await
        .expect("ok");
        assert_eq!(path, dir.path().join(format!("{right}.tar.gz")));
        assert_eq!(std::fs::read(&path).expect("read"), b"archive bytes");
        let parts: Vec<_> = std::fs::read_dir(dir.path())
            .expect("ls")
            .filter_map(Result::ok)
            .filter(|e| e.file_name().to_string_lossy().ends_with(".part"))
            .collect();
        assert!(parts.is_empty(), "no part file left: {parts:?}");
    }

    #[tokio::test]
    async fn fetch_verified_allows_plain_http_for_loopback_only() {
        let strict = DownloadPolicy::default();
        let insecure = DownloadPolicy { insecure: true };
        check_url("http://127.0.0.1:8080/a", &strict).expect("v4 loopback");
        check_url("http://127.9.9.9/a", &strict).expect("v4 loopback range");
        check_url("http://[::1]:8080/a", &strict).expect("v6 loopback");
        check_url("http://localhost/a", &strict).expect("localhost");
        check_url("https://example.com/a", &strict).expect("https");
        for bad in [
            "http://example.com/a",
            "http://10.0.0.1/a",
            "http://127.0.0.1.evil.com/a",
        ] {
            assert!(
                matches!(check_url(bad, &strict), Err(DownloadError::PlainHttp(_))),
                "{bad}"
            );
            check_url(bad, &insecure).expect("insecure allows");
        }
        for bad in ["ftp://example.com/a", "file:///etc/passwd", "not a url"] {
            assert!(
                matches!(check_url(bad, &insecure), Err(DownloadError::BadUrl(_))),
                "{bad}"
            );
        }
        // The policy gates before any I/O: nothing is created.
        let dir = tempfile::tempdir().expect("tempdir");
        let target = dir.path().join("dl");
        let err = fetch_verified("http://192.0.2.1/a", &"a".repeat(64), &target, &strict)
            .await
            .expect_err("refused");
        assert!(matches!(err, DownloadError::PlainHttp(_)));
        assert!(!target.exists());
    }

    /// A loopback test server: `/to?u=<url>` redirects to `u`, `/loop`
    /// redirects to itself, `/ok` answers `body`, `/big` streams
    /// `big` bytes without a length.
    async fn serve_redirects(body: Vec<u8>, big: usize) -> String {
        use axum::response::Redirect;
        #[derive(serde::Deserialize)]
        struct To {
            u: String,
        }
        let app = axum::Router::new()
            .route(
                "/to",
                axum::routing::get(|q: axum::extract::Query<To>| async move {
                    Redirect::temporary(&q.u)
                }),
            )
            .route(
                "/loop",
                axum::routing::get(|| async { Redirect::temporary("/loop") }),
            )
            .route(
                "/ok",
                axum::routing::get(move || {
                    let b = body.clone();
                    async move { axum::body::Body::from(b) }
                }),
            )
            .route(
                "/big",
                axum::routing::get(move || async move {
                    let chunks = (0..big.div_ceil(1024))
                        .map(|_| Ok::<_, std::io::Error>(axum::body::Bytes::from(vec![7u8; 1024])));
                    axum::body::Body::from_stream(futures::stream::iter(chunks))
                }),
            );
        let l = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let addr = l.local_addr().expect("addr");
        tokio::spawn(async move { axum::serve(l, app).await.expect("serve") });
        format!("http://{addr}")
    }

    fn no_parts(dir: &Path) -> bool {
        std::fs::read_dir(dir).map_or(true, |d| {
            !d.filter_map(Result::ok)
                .any(|e| e.file_name().to_string_lossy().ends_with(".part"))
        })
    }

    /// Every redirect hop passes `check_url` (S-L1): a loopback hop is
    /// followed, a plain-http hop to another host is refused before any
    /// request to it, a `file:` hop is not followed and a redirect loop
    /// ends.
    #[tokio::test]
    async fn every_redirect_hop_is_checked() {
        let body = b"release".to_vec();
        let base = serve_redirects(body.clone(), 0).await;
        let dir = tempfile::tempdir().expect("tempdir");
        let strict = DownloadPolicy::default();

        let ok = format!("{base}/to?u={base}/ok");
        let got = fetch_verified(&ok, &sha(&body), dir.path(), &strict)
            .await
            .expect("loopback hop followed");
        assert_eq!(std::fs::read(got).expect("read"), body);

        let away = format!("{base}/to?u=http://192.0.2.1/a.tar.gz");
        let err = fetch_verified(&away, &"b".repeat(64), dir.path(), &strict)
            .await
            .expect_err("refused hop");
        assert!(
            matches!(&err, DownloadError::PlainHttp(u) if u.starts_with("http://192.0.2.1")),
            "{err}"
        );

        let file = format!("{base}/to?u=file:///etc/passwd");
        let err = fetch_verified(&file, &"b".repeat(64), dir.path(), &strict)
            .await
            .expect_err("refused scheme");
        // reqwest never follows a non-http(s) Location: the redirect
        // itself is the answer, so it fails as a non-success status.
        assert!(
            matches!(&err, DownloadError::Fetch(_, m) if m.starts_with("HTTP 3")),
            "{err}"
        );

        let err = fetch_verified(
            &format!("{base}/loop"),
            &"b".repeat(64),
            dir.path(),
            &strict,
        )
        .await
        .expect_err("loop ends");
        assert!(
            matches!(&err, DownloadError::Fetch(_, m) if m.contains("redirects")),
            "{err}"
        );
        assert!(no_parts(dir.path()));
    }

    /// A body over the cap is refused, by its length header (before the
    /// part file exists) or while it streams (S-L1). The part file of a
    /// failed stream is removed by `fetch_verified_with`, tested above.
    #[tokio::test]
    async fn download_over_the_cap_is_refused() {
        let body = vec![1u8; 4096];
        let base = serve_redirects(body.clone(), 8192).await;
        let dir = tempfile::tempdir().expect("tempdir");
        let part = dir.path().join("x.part");
        let t = Timeouts::default();
        let p = DownloadPolicy::default();

        let err = stream_to(&format!("{base}/ok"), &sha(&body), &part, t, p, 1000)
            .await
            .expect_err("length over cap");
        assert!(matches!(err, DownloadError::TooLarge(_, 1000)), "{err}");
        assert!(!part.exists(), "refused before the file is made");

        let err = stream_to(&format!("{base}/big"), &"c".repeat(64), &part, t, p, 5000)
            .await
            .expect_err("stream over cap");
        assert!(matches!(err, DownloadError::TooLarge(_, 5000)), "{err}");

        stream_to(&format!("{base}/ok"), &sha(&body), &part, t, p, 4096)
            .await
            .expect("at the cap is fine");
    }
}
