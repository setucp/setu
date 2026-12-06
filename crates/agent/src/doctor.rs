//! `setu agent doctor` (spec §5): check every item `agent install` set
//! up, print a table, exit 1 on any failure.
//!
//! Rows: the helper binary (`/opt/setu/setu` root-owned 0755 in a
//! root-owned, not group/other-writable directory, so `setu` cannot
//! replace it), `visudo -cf /etc/sudoers.d/setu`, the template unit,
//! `caddy-api` active, its admin socket reachable, TCP 2019 closed,
//! `nft list table inet setu`, Postgres peer auth, the control plane's
//! `/healthz`, plus the state file, the server token and
//! `fs.protected_hardlinks = 1`. Everything
//! goes through [`SystemCommands`], [`CaddyAdmin`] and [`Probe`] so the
//! table is tested with fakes.

use std::path::Path;

use crate::caddy::{CaddyAdmin, CaddySocket};
use crate::config::AgentConfig;
use crate::helper_client::HELPER_PATH;
use crate::install::InstallError;
use crate::install_system::{RealCommands, SystemCommands};

/// The sudoers drop-in `visudo -cf` checks.
pub const SUDOERS_PATH: &str = "/etc/sudoers.d/setu";
/// The template unit `install_system` writes.
pub const SITE_TEMPLATE_PATH: &str = "/etc/systemd/system/setu-site@.service";

/// One `doctor` row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DoctorRow {
    pub name: &'static str,
    pub ok: bool,
    /// A row that is not ok prints `WARN` and does not fail `doctor`.
    pub warn_only: bool,
    pub detail: String,
}

/// The first minor release of each Postgres major that fixes CVE-2025-8714
/// and CVE-2025-8715 (newline injection in object names that `pg_dump`
/// carries into a restore; security review S-H1, fix item 3).
const POSTGRES_FIXED_MINOR: [(u32, u32); 5] = [(17, 6), (16, 10), (15, 14), (14, 19), (13, 22)];

/// The `postgres-version` row from `SHOW server_version_num` (`170006` is
/// 17.6): ok from the fixed minor of its major on, and on any major newer
/// than the table; a warning below it, on an older major, or when the
/// number cannot be read.
pub fn postgres_version_check(server_version_num: Option<&str>) -> (bool, String) {
    let Some(num) = server_version_num.and_then(|s| s.trim().parse::<u32>().ok()) else {
        return (false, "cannot read server_version_num".to_string());
    };
    let (major, minor) = (num / 10_000, num % 10_000);
    let newest = POSTGRES_FIXED_MINOR[0].0;
    let fixed = POSTGRES_FIXED_MINOR
        .iter()
        .find(|(m, _)| *m == major)
        .map(|(_, f)| *f);
    match fixed {
        _ if major > newest => (true, format!("Postgres {major}.{minor}")),
        Some(f) if minor >= f => (true, format!("Postgres {major}.{minor} (>= {major}.{f})")),
        Some(f) => (
            false,
            format!(
                "Postgres {major}.{minor}: upgrade to {major}.{f} or later \
                 (CVE-2025-8714, CVE-2025-8715 affect restores)"
            ),
        ),
        None => (
            false,
            format!(
                "Postgres {major}.{minor}: unsupported major; upgrade \
                 (CVE-2025-8714, CVE-2025-8715 affect restores)"
            ),
        ),
    }
}

/// Owner, group and mode of a path (not following a final symlink).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FileMeta {
    pub uid: u32,
    pub gid: u32,
    /// Permission bits incl. setuid/setgid/sticky (`& 0o7777`).
    pub mode: u32,
    pub is_file: bool,
    pub is_dir: bool,
}

/// Filesystem and network facts the doctor needs.
#[async_trait::async_trait]
pub trait Probe: Send + Sync {
    fn meta(&self, path: &Path) -> Option<FileMeta>;
    /// A sysctl's value (`fs.protected_hardlinks` → `/proc/sys/fs/…`).
    fn sysctl(&self, name: &str) -> Option<String>;
    async fn control_plane_ok(&self, config: &AgentConfig) -> bool;
    /// `/etc/os-release` text, when readable.
    fn os_release(&self) -> Option<String>;
}

/// The real host.
#[derive(Debug, Clone, Copy, Default)]
pub struct RealProbe;

#[async_trait::async_trait]
impl Probe for RealProbe {
    fn meta(&self, path: &Path) -> Option<FileMeta> {
        use std::os::unix::fs::MetadataExt as _;
        let m = std::fs::symlink_metadata(path).ok()?;
        Some(FileMeta {
            uid: m.uid(),
            gid: m.gid(),
            mode: m.mode() & 0o7777,
            is_file: m.file_type().is_file(),
            is_dir: m.file_type().is_dir(),
        })
    }

    fn os_release(&self) -> Option<String> {
        std::fs::read_to_string("/etc/os-release").ok()
    }

    fn sysctl(&self, name: &str) -> Option<String> {
        if !name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'.' || b == b'_')
        {
            return None;
        }
        let path = format!("/proc/sys/{}", name.replace('.', "/"));
        std::fs::read_to_string(path)
            .ok()
            .map(|v| v.trim().to_string())
    }

    async fn control_plane_ok(&self, config: &AgentConfig) -> bool {
        let Ok(client) = config.http_client() else {
            return false;
        };
        client
            .get(format!("{}/healthz", config.base_url()))
            .timeout(std::time::Duration::from_secs(5))
            .send()
            .await
            .is_ok_and(|r| r.status().is_success())
    }
}

/// `/opt/setu/setu`: a regular file, root:root 0755, inside a
/// root-owned directory nobody else can write.
pub fn helper_is_safe(file: Option<FileMeta>, parent: Option<FileMeta>) -> bool {
    let file_ok = file.is_some_and(|m| m.is_file && m.uid == 0 && m.gid == 0 && m.mode == 0o755);
    let parent_ok = parent.is_some_and(|m| m.is_dir && m.uid == 0 && m.mode & 0o022 == 0);
    file_ok && parent_ok
}

/// The `distro` check: this host's `os-release` names a supported
/// distribution (spec 0.1.2 §2).
fn distro_check(probe: &dyn Probe) -> (bool, String) {
    match probe.os_release().map(|t| crate::distro::Distro::parse(&t)) {
        Some(Ok(d)) => match crate::distro::plan_for(&d) {
            crate::distro::Support::Supported(_) => {
                (true, format!("supported {} {}", d.id, d.version_id))
            }
            crate::distro::Support::Unsupported { id, version } => {
                (false, format!("unsupported {id} {version}"))
            }
        },
        _ => (false, "cannot read /etc/os-release".to_string()),
    }
}

/// The `state-set-aside` row: no `state.json.bad-*` beside `state_path`
/// (an unreadable `state.json` found at a start is moved there, S-L11).
fn state_set_aside(state_path: &Path) -> (bool, String) {
    let aside = match crate::state::set_aside_files(state_path) {
        Ok(aside) => aside,
        Err(e) => {
            let dir = state_path.parent().unwrap_or(state_path);
            return (
                false,
                format!("cannot read the directory {}: {e}", dir.display()),
            );
        }
    };
    if aside.is_empty() {
        return (true, "no unreadable state.json was set aside".to_string());
    }
    let list: Vec<String> = aside.iter().map(|p| p.display().to_string()).collect();
    (
        false,
        format!(
            "state.json was unreadable at a start and set aside (its site records are not in the agent until it is repaired and put back): {}",
            list.join(", ")
        ),
    )
}

/// The firewall table and its `site_own` set are loaded.
async fn nftables(sys: &dyn SystemCommands) -> (bool, bool) {
    let table = sys
        .run("nft", &["list", "table", "inet", "setu"])
        .await
        .is_ok();
    let set = sys
        .run("nft", &["list", "set", "inet", "setu", "site_own"])
        .await
        .is_ok();
    (table, set)
}

/// [`postgres_version_check`] of the running server.
async fn postgres_version(sys: &dyn SystemCommands) -> (bool, String) {
    let num = sys
        .run(
            "sudo",
            &[
                "-n",
                "-u",
                "postgres",
                "psql",
                "-X",
                "-At",
                "-c",
                "SHOW server_version_num",
            ],
        )
        .await
        .ok();
    postgres_version_check(num.as_deref())
}

/// Every check, in table order.
pub async fn doctor_rows(
    config: &AgentConfig,
    sys: &dyn SystemCommands,
    caddy: &dyn CaddyAdmin,
    probe: &dyn Probe,
) -> Vec<DoctorRow> {
    let mut rows = Vec::new();
    let mut row = |name: &'static str, ok: bool, detail: &str| {
        rows.push(DoctorRow {
            name,
            ok,
            // An old minor is for the operator to schedule, not a broken install.
            // A set-aside state file is for the operator to read, the
            // agent runs.
            warn_only: matches!(name, "postgres-version" | "state-set-aside"),
            detail: detail.to_string(),
        });
    };
    let helper = Path::new(HELPER_PATH);
    row(
        "helper",
        helper_is_safe(
            probe.meta(helper),
            helper.parent().and_then(|p| probe.meta(p)),
        ),
        "/opt/setu/setu root:root 0755, not writable by setu",
    );
    let (distro_ok, distro_detail) = distro_check(probe);
    row("distro", distro_ok, &distro_detail);
    row(
        "sudoers",
        sys.run("visudo", &["-cf", SUDOERS_PATH]).await.is_ok(),
        "visudo -cf /etc/sudoers.d/setu",
    );
    row(
        "site-template",
        probe
            .meta(Path::new(SITE_TEMPLATE_PATH))
            .is_some_and(|m| m.is_file),
        "setu-site@.service installed",
    );
    // Backups run as root over trees site users control; with
    // protected hardlinks a site user cannot hard-link a file it does not
    // own into its tree (the helper's backup also skips such files, M4).
    row(
        "protected-hardlinks",
        probe.sysctl("fs.protected_hardlinks").as_deref() == Some("1"),
        "sysctl fs.protected_hardlinks = 1",
    );
    row(
        "caddy-api",
        sys.run("systemctl", &["is-active", "--quiet", "caddy-api.service"])
            .await
            .is_ok(),
        "caddy-api.service active",
    );
    row(
        "caddy-socket",
        caddy.routes().await.is_ok(),
        &format!(
            "caddy admin socket reachable ({})",
            config.caddy_socket.display()
        ),
    );
    row(
        "caddy-tcp-2019",
        !caddy.tcp_admin_open().await,
        "TCP 2019 closed",
    );
    let (table, set) = nftables(sys).await;
    row("nftables", table, "nft table inet setu present");
    // A server upgraded without `install-system` has the table but not
    // the set: sites still reach each other's ports (S-M2).
    row(
        "nftables-site-own",
        set,
        "nft set inet setu site_own present (else run `setu agent install-system`)",
    );
    row(
        "postgres",
        sys.run(
            "sudo",
            &["-n", "-u", "postgres", "psql", "-X", "-c", "select 1"],
        )
        .await
        .is_ok(),
        "peer auth: sudo -n -u postgres psql",
    );
    let (version_ok, version_detail) = postgres_version(sys).await;
    row("postgres-version", version_ok, &version_detail);
    row(
        "state-file",
        crate::state::State::load(&config.state_path).is_ok(),
        &config.state_path.display().to_string(),
    );
    let (aside_ok, aside_detail) = state_set_aside(&config.state_path);
    row("state-set-aside", aside_ok, &aside_detail);
    row(
        "server-token",
        !config.server_token.is_empty(),
        if config.server_token.is_empty() {
            "missing: run `setu agent join`"
        } else {
            "present"
        },
    );
    row(
        "control-plane",
        probe.control_plane_ok(config).await,
        &format!("{}/healthz", config.base_url()),
    );
    rows
}

/// Print the table; `Err` (exit 1) when anything fails.
pub async fn doctor(config_path: Option<&Path>) -> Result<(), InstallError> {
    let config =
        AgentConfig::load(config_path).map_err(|e| InstallError::Step("config", e.to_string()))?;
    let rows = doctor_rows(
        &config,
        &RealCommands,
        &CaddySocket::new(&config.caddy_socket),
        &RealProbe,
    )
    .await;
    let mut failures = 0;
    for r in &rows {
        let status = match (r.ok, r.warn_only) {
            (true, _) => "ok",
            (false, true) => "WARN",
            (false, false) => "FAIL",
        };
        println!("{:<16} {:<4} {}", r.name, status, r.detail);
        if !r.ok && !r.warn_only {
            failures += 1;
        }
    }
    if failures > 0 {
        return Err(InstallError::Step(
            "doctor",
            format!("{failures} checks failed"),
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::sync::Mutex;

    use super::*;
    use crate::caddy::FakeCaddy;

    /// Records commands; fails those whose line starts with a prefix.
    #[derive(Default)]
    struct Sys {
        fail: Vec<&'static str>,
        /// stdout of a command line, by prefix; empty otherwise.
        out: Vec<(&'static str, &'static str)>,
        calls: Mutex<Vec<String>>,
    }

    #[async_trait::async_trait]
    impl SystemCommands for Sys {
        async fn run(&self, prog: &str, args: &[&str]) -> anyhow::Result<String> {
            let line = std::iter::once(prog)
                .chain(args.iter().copied())
                .collect::<Vec<_>>()
                .join(" ");
            self.calls.lock().expect("calls").push(line.clone());
            if self.fail.iter().any(|p| line.starts_with(p)) {
                anyhow::bail!("failed: {line}");
            }
            Ok(self
                .out
                .iter()
                .find(|(p, _)| line.starts_with(p))
                .map(|(_, o)| (*o).to_string())
                .unwrap_or_default())
        }
    }

    struct FakeProbe {
        metas: BTreeMap<&'static str, FileMeta>,
        sysctls: BTreeMap<&'static str, &'static str>,
        cp_ok: bool,
        os_release: Option<&'static str>,
    }

    #[async_trait::async_trait]
    impl Probe for FakeProbe {
        fn meta(&self, path: &Path) -> Option<FileMeta> {
            self.metas.get(path.to_str()?).copied()
        }
        fn sysctl(&self, name: &str) -> Option<String> {
            self.sysctls.get(name).map(|v| (*v).to_string())
        }
        async fn control_plane_ok(&self, _config: &AgentConfig) -> bool {
            self.cp_ok
        }
        fn os_release(&self) -> Option<String> {
            self.os_release.map(str::to_string)
        }
    }

    fn meta(uid: u32, mode: u32, is_dir: bool) -> FileMeta {
        FileMeta {
            uid,
            gid: uid,
            mode,
            is_file: !is_dir,
            is_dir,
        }
    }

    fn healthy() -> FakeProbe {
        FakeProbe {
            metas: BTreeMap::from([
                (HELPER_PATH, meta(0, 0o755, false)),
                ("/opt/setu", meta(0, 0o755, true)),
                (SITE_TEMPLATE_PATH, meta(0, 0o644, false)),
            ]),
            sysctls: BTreeMap::from([("fs.protected_hardlinks", "1")]),
            cp_ok: true,
            os_release: Some(include_str!("../tests/fixtures/os-release/ubuntu-24.04")),
        }
    }

    const NAMES: [&str; 16] = [
        "helper",
        "distro",
        "sudoers",
        "site-template",
        "protected-hardlinks",
        "caddy-api",
        "caddy-socket",
        "caddy-tcp-2019",
        "nftables",
        "nftables-site-own",
        "postgres",
        "postgres-version",
        "state-file",
        "state-set-aside",
        "server-token",
        "control-plane",
    ];

    #[tokio::test]
    async fn doctor_reports_each_check() {
        let dir = tempfile::tempdir().expect("tempdir");
        let config = AgentConfig {
            state_path: dir.path().join("state.json"),
            server_token: "t".into(),
            ..AgentConfig::default()
        };
        let sys = Sys {
            out: vec![(VERSION_LINE, "170006\n")],
            ..Sys::default()
        };
        let caddy = FakeCaddy::new();
        let rows = doctor_rows(&config, &sys, &caddy, &healthy()).await;
        let names: Vec<&str> = rows.iter().map(|r| r.name).collect();
        assert_eq!(names, NAMES);
        assert!(rows.iter().all(|r| r.ok), "{rows:?}");
        let calls = sys.calls.lock().expect("calls").clone();
        for want in [
            "visudo -cf /etc/sudoers.d/setu",
            "systemctl is-active --quiet caddy-api.service",
            "nft list table inet setu",
            "nft list set inet setu site_own",
            "sudo -n -u postgres psql -X -c select 1",
            VERSION_LINE,
        ] {
            assert!(calls.contains(&want.to_string()), "{want}: {calls:?}");
        }

        // Every check fails on its own fault.
        let sys = Sys {
            fail: vec!["visudo", "systemctl is-active", "nft", "sudo"],
            ..Sys::default()
        };
        caddy.admin().set_up(false);
        caddy.admin().set_tcp_admin_open(true);
        let mut probe = healthy();
        probe.cp_ok = false;
        probe.os_release = None;
        // Group-writable helper: `setu` could be in that group.
        probe.metas.insert(HELPER_PATH, meta(0, 0o775, false));
        probe.metas.remove(SITE_TEMPLATE_PATH);
        probe.sysctls.insert("fs.protected_hardlinks", "0");
        let config = AgentConfig {
            state_path: dir.path().join("state.json"),
            ..AgentConfig::default()
        };
        std::fs::write(&config.state_path, "not json").expect("write");
        std::fs::write(dir.path().join("state.json.bad-1700000000"), "x").expect("write");
        let rows = doctor_rows(&config, &sys, &caddy, &probe).await;
        let failed: Vec<&str> = rows.iter().filter(|r| !r.ok).map(|r| r.name).collect();
        assert_eq!(failed, NAMES, "{rows:?}");
        let warned: Vec<&str> = rows
            .iter()
            .filter(|r| r.warn_only)
            .map(|r| r.name)
            .collect();
        assert_eq!(warned, ["postgres-version", "state-set-aside"]);
        let aside = rows
            .iter()
            .find(|r| r.name == "state-set-aside")
            .expect("row");
        assert!(
            aside.detail.contains("state.json.bad-1700000000"),
            "{aside:?}"
        );
    }

    const VERSION_LINE: &str = "sudo -n -u postgres psql -X -At -c SHOW server_version_num";

    #[test]
    fn postgres_below_the_cve_fix_minor_warns() {
        for (num, ok) in [
            ("180001", true),
            ("170006", true),
            ("170005", false),
            ("160010", true),
            ("160009", false),
            ("150014", true),
            ("150013", false),
            ("140019", true),
            ("140018", false),
            ("130022", true),
            ("130021", false),
            ("120022", false),
        ] {
            let (got, detail) = postgres_version_check(Some(num));
            assert_eq!(got, ok, "{num}: {detail}");
        }
        let (ok, detail) = postgres_version_check(Some("160009\n"));
        assert!(!ok);
        assert_eq!(
            detail,
            "Postgres 16.9: upgrade to 16.10 or later (CVE-2025-8714, CVE-2025-8715 affect restores)"
        );
        assert_eq!(
            postgres_version_check(Some("170006\n")).1,
            "Postgres 17.6 (>= 17.6)"
        );
        assert!(!postgres_version_check(None).0);
        assert!(!postgres_version_check(Some("17.6")).0);
    }

    #[test]
    fn helper_must_be_root_0755_in_a_root_dir() {
        let dir_ok = Some(meta(0, 0o755, true));
        assert!(helper_is_safe(Some(meta(0, 0o755, false)), dir_ok));
        assert!(!helper_is_safe(Some(meta(999, 0o755, false)), dir_ok));
        assert!(!helper_is_safe(Some(meta(0, 0o4755, false)), dir_ok));
        assert!(!helper_is_safe(Some(meta(0, 0o757, false)), dir_ok));
        assert!(!helper_is_safe(
            Some(meta(0, 0o755, false)),
            Some(meta(0, 0o775, true))
        ));
        assert!(!helper_is_safe(
            Some(meta(0, 0o755, false)),
            Some(meta(999, 0o755, true))
        ));
        assert!(!helper_is_safe(None, dir_ok));
    }
}
