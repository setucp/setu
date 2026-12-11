// Test crate: a panic is the failure report (R146).
#![allow(clippy::unwrap_used, clippy::expect_used)]
//! Golden privileged artefacts (spec §4, plan Task 10b): the committed
//! assets must equal these texts byte for byte. A change here is a
//! security-review event, not a refactor.

const SUDOERS: &str = include_str!("../assets/sudoers");
const SITE_UNIT: &str = include_str!("../assets/setu-site@.service");
const AGENT_UNIT: &str = include_str!("../assets/setu-agent.service");
const DROPIN: &str = include_str!("../assets/dropin.conf.tmpl");
const NFT_UNIT: &str = include_str!("../assets/setu-nftables.service");
const NFT_CONF: &str = include_str!("../assets/nftables.conf");
const CADDY_BASE: &str = include_str!("../assets/caddy-base.json");
const CADDY_DROPIN: &str = include_str!("../assets/caddy-api.dropin.conf");

#[test]
fn sudoers_is_exactly_the_helper_and_postgres_lines() {
    // No `Defaults:setu` line (ledger R70): `!requiretty` and `env_reset`
    // are sudo's defaults already, and sudo-rs rejects `requiretty`. No
    // `pg_restore` as postgres (S-H1): a restore runs as setu.
    assert_eq!(
        SUDOERS,
        "setu ALL=(root) NOPASSWD: /opt/setu/setu helper *\n\
         setu ALL=(postgres) NOPASSWD: /usr/bin/psql, /usr/bin/pg_dump\n"
    );
}

#[test]
fn site_template_unit_is_golden() {
    assert_eq!(
        SITE_UNIT,
        "[Unit]
Description=Setu site %i
After=network-online.target postgresql.service
Wants=network-online.target

[Service]
Type=simple
User=setu-site-%i
Group=setu-site-%i
# Two glibc malloc arenas: with the default (8 per core) a site keeps freed memory in per-thread arenas and grows
# toward its MemoryMax. The site's env file can override it (EnvironmentFile wins over Environment).
Environment=MALLOC_ARENA_MAX=2
EnvironmentFile=/srv/setu/sites/%i/env
# Placeholder so systemd can load the template (for example when the heartbeat
# runs `systemctl show` before `write-unit` writes 10-setu.conf) without logging
# a \"no ExecStart=\" error into the site's journal. Each site's drop-in resets
# `ExecStart=` before setting the app binary; `/usr/bin/false` ensures an
# unconfigured instance fails rather than pretending to succeed.
ExecStart=/usr/bin/false
Restart=on-failure
RestartSec=2
ProtectSystem=strict
ProtectHome=yes
PrivateTmp=yes
NoNewPrivileges=yes
ProtectKernelTunables=yes
ProtectControlGroups=yes
RestrictSUIDSGID=yes
PrivateDevices=yes
ProtectKernelModules=yes
ProtectKernelLogs=yes
ProtectClock=yes
ProtectHostname=yes
ProtectProc=invisible
RestrictNamespaces=yes
RestrictRealtime=yes
LockPersonality=yes
CapabilityBoundingSet=
AmbientCapabilities=
RestrictAddressFamilies=AF_INET AF_INET6 AF_UNIX
SystemCallFilter=@system-service
SystemCallFilter=~@privileged @resources
SystemCallErrorNumber=EPERM
SystemCallArchitectures=native
RemoveIPC=yes
ReadWritePaths=/srv/setu/sites/%i/data /srv/setu/sites/%i/run
UMask=0027

[Install]
WantedBy=multi-user.target
"
    );
}

#[test]
fn dropin_template_is_golden() {
    assert_eq!(
        DROPIN,
        "[Service]
ExecStart=
ExecStart=/srv/setu/sites/{short}/bin/current/{exec} {args}
ExecStartPre=-+/usr/sbin/nft add element inet setu site_own {own}
ExecStopPost=-+/usr/sbin/nft delete element inet setu site_own {own}
WorkingDirectory={workdir}
MemoryMax={memory_mb}M
CPUQuota={cpu_percent}%
"
    );
}

#[test]
fn site_template_has_placeholder_execstart_reset_by_dropin() {
    let template_exec: Vec<&str> = SITE_UNIT
        .lines()
        .filter(|l| l.starts_with("ExecStart="))
        .collect();
    assert_eq!(
        template_exec,
        vec!["ExecStart=/usr/bin/false"],
        "template must carry a placeholder ExecStart= so systemd does not log a missing-ExecStart error before 10-setu.conf exists"
    );

    let dropin_exec: Vec<&str> = DROPIN
        .lines()
        .filter(|l| l.starts_with("ExecStart="))
        .collect();
    assert_eq!(
        dropin_exec.first().copied(),
        Some("ExecStart="),
        "drop-in must reset ExecStart= before setting the site's executable"
    );
    assert_eq!(dropin_exec.len(), 2);
    assert!(DROPIN.lines().any(|l| l.starts_with("ExecStartPre=")));
    assert!(DROPIN.lines().any(|l| l.starts_with("ExecStopPost=")));

    // When systemd-analyze is installed (Linux CI / hosts), verify the bare
    // template, an instance without a drop-in, and an instance with 10-setu.conf.
    let Ok(check) = std::process::Command::new("systemd-analyze")
        .arg("--version")
        .output()
    else {
        return;
    };
    if !check.status.success() {
        return;
    }

    let tmp = tempfile::tempdir().expect("tempdir");
    let tmpl_path = tmp.path().join("setu-site@.service");
    std::fs::write(&tmpl_path, SITE_UNIT).expect("write template");

    let run_verify = |unit: &std::path::Path| {
        let out = std::process::Command::new("systemd-analyze")
            .arg("verify")
            .arg(unit)
            .output()
            .expect("run systemd-analyze verify");
        let combined = format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(
            !combined.contains("has no ExecStart="),
            "systemd-analyze verify reported missing ExecStart for {}: {combined}",
            unit.display()
        );
    };

    run_verify(&tmpl_path);
    let inst = tmp.path().join("setu-site@abcd1234.service");
    run_verify(&inst);

    let dropin_dir = tmp.path().join("setu-site@abcd1234.service.d");
    std::fs::create_dir_all(&dropin_dir).expect("mkdir dropin");
    let dropin = setu_agent::helper::unit::render_dropin(
        &setu_agent::helper::UnitInput {
            short_id: "abcd1234".into(),
            version: "0.1.0".into(),
            exec: "app".into(),
            args: vec!["serve".into()],
            workdir: setu_agent::helper::Workdir::Bin,
            memory_mb: 256,
            cpu_percent: 50,
            port: 20001,
        },
        30001,
    )
    .expect("render drop-in");
    // Point ExecStart at an existing executable so systemd-analyze checks the unit wiring.
    let runnable_dropin = dropin.replace(
        "ExecStart=/srv/setu/sites/abcd1234/bin/current/app serve",
        "ExecStart=/usr/bin/true",
    );
    std::fs::write(dropin_dir.join("10-setu.conf"), runnable_dropin).expect("write drop-in");
    run_verify(&inst);
}

#[test]
fn agent_unit_is_golden() {
    // No `ProtectSystem=`/`ReadWritePaths=` (ledger R69): sudo children
    // share this unit's mount namespace and the helper writes under /etc;
    // file modes already stop the `setu` user. No `NoNewPrivileges`: it
    // would make sudo refuse. Only the directives that leave sudo and the
    // helper working (S-M1): sudo children share this mount namespace.
    assert_eq!(
        AGENT_UNIT,
        "[Unit]
Description=Setu server agent
After=network-online.target postgresql.service
Wants=network-online.target

[Service]
Type=simple
User=setu
Group=setu
ExecStart=/opt/setu/setu agent run
Restart=always
RestartSec=2
ProtectHome=yes
PrivateTmp=yes
ProtectKernelTunables=yes
ProtectControlGroups=yes

[Install]
WantedBy=multi-user.target
"
    );
    assert!(!AGENT_UNIT.contains("NoNewPrivileges"));
    assert!(!AGENT_UNIT.contains("ProtectSystem"));
    assert!(!AGENT_UNIT.contains("ReadWritePaths"));
}

#[test]
fn rendered_dropin_matches_golden_file() {
    let input = setu_agent::helper::UnitInput {
        short_id: "abcd1234".into(),
        version: "0.1.0".into(),
        exec: "dist/app".into(),
        args: ["serve", "--bind", "127.0.0.1:20001", "100%", "$HOME", "a b"]
            .map(String::from)
            .to_vec(),
        workdir: setu_agent::helper::Workdir::ExecDir,
        memory_mb: 512,
        cpu_percent: 50,
        port: 20001,
    };
    assert_eq!(
        setu_agent::helper::unit::render_dropin(&input, 30007).expect("render"),
        include_str!("golden/dropin-abcd1234.conf")
    );
}

#[test]
fn install_embeds_the_golden_assets() {
    assert_eq!(setu_agent::install::SUDOERS_ASSET, SUDOERS);
    assert_eq!(setu_agent::install::SITE_TEMPLATE_ASSET, SITE_UNIT);
    assert_eq!(setu_agent::install::AGENT_UNIT_ASSET, AGENT_UNIT);
    assert_eq!(setu_agent::install_system::NFT_UNIT_ASSET, NFT_UNIT);
    assert_eq!(setu_agent::install_system::NFT_CONF_ASSET, NFT_CONF);
    assert_eq!(setu_agent::install_system::CADDY_BASE_ASSET, CADDY_BASE);
    assert_eq!(setu_agent::install_system::CADDY_DROPIN_ASSET, CADDY_DROPIN);
}

#[test]
fn nftables_unit_is_golden() {
    // After the distro `nftables.service` (whose /etc/nftables.conf may
    // `flush ruleset`), before the network comes up.
    assert_eq!(
        NFT_UNIT,
        "[Unit]
Description=Setu firewall table (inet setu)
After=nftables.service
Before=network-pre.target
Wants=network-pre.target

[Service]
Type=oneshot
RemainAfterExit=yes
ExecStart=/usr/sbin/nft -f /etc/setu/nftables.conf

[Install]
WantedBy=multi-user.target
"
    );
}

#[test]
fn nftables_conf_is_golden_and_never_flushes_the_ruleset() {
    assert_eq!(
        NFT_CONF,
        "# Setu: only `table inet setu` is touched (never `flush ruleset`), so
# Docker's and the operator's rules stay intact. Every line is an `add`
# or a `flush chain`, so the load is idempotent on a first boot and on
# every re-run, and a reload keeps the elements of `site_own`: each
# running site's `uid . port`, added by its unit's ExecStartPre and
# deleted by its ExecStopPost. The output drop matches only a new
# connection (SYN without ACK): a site's replies to a client whose
# ephemeral port is in 20000-29999 must pass.
add table inet setu
add chain inet setu input { type filter hook input priority 0; policy accept; }
flush chain inet setu input
add rule inet setu input iifname != \"lo\" tcp dport 20000-29999 drop
add set inet setu site_own { typeof meta skuid . tcp dport; }
add chain inet setu output { type filter hook output priority 0; policy accept; }
flush chain inet setu output
add rule inet setu output meta skuid . tcp dport @site_own accept
add rule inet setu output oifname \"lo\" meta skuid 30000-39999 tcp dport 20000-29999 tcp flags & (syn | ack) == syn drop
"
    );
    let rules: Vec<&str> = NFT_CONF
        .lines()
        .filter(|l| !l.trim_start().starts_with('#'))
        .collect();
    // Only the two own chains are flushed; a `delete table` would also
    // empty `site_own` on every reload (running sites lose their port).
    for l in &rules {
        assert!(
            l.starts_with("add ") || l.starts_with("flush chain inet setu "),
            "{l}"
        );
    }
    // The drop is limited to loopback, the site uid / port ranges and
    // new connections (a reply to a client port in the range passes),
    // and comes after the per-site allow.
    let allow = rules.iter().position(|l| l.contains("@site_own accept"));
    let drop = rules.iter().position(|l| {
        l.contains("oifname \"lo\" meta skuid 30000-39999 tcp dport 20000-29999 tcp flags & (syn | ack) == syn drop")
    });
    assert!(
        matches!((allow, drop), (Some(a), Some(d)) if a < d),
        "{rules:?}"
    );
}

#[test]
fn caddy_base_json_is_golden() {
    assert_eq!(
        CADDY_BASE,
        r#"{
  "admin": {
    "listen": "unix//run/caddy/admin.sock|0660",
    "config": {
      "persist": true
    }
  },
  "apps": {
    "http": {
      "servers": {
        "setu": {
          "listen": [":443"],
          "routes": []
        }
      }
    }
  }
}
"#
    );
}

#[test]
fn caddy_base_config_adds_internal_tls_and_panel_route_only_when_asked() {
    use setu_agent::caddy::PanelRoute;
    use setu_agent::install_system::caddy_base_config;
    let base: serde_json::Value = serde_json::from_str(CADDY_BASE).expect("json");
    assert_eq!(caddy_base_config(false, None).expect("base"), base);

    let mut internal = base.clone();
    internal["apps"]["tls"] = serde_json::json!({
        "automation": { "policies": [ { "issuers": [ { "module": "internal" } ] } ] }
    });
    assert_eq!(caddy_base_config(true, None).expect("internal"), internal);

    let panel = PanelRoute {
        host: "panel.example.test".into(),
        upstream: "unix//run/setu/http.sock".into(),
    };
    let with_panel = caddy_base_config(false, Some(&panel)).expect("panel");
    assert_eq!(
        with_panel["apps"]["http"]["servers"]["setu"]["routes"],
        serde_json::json!([{
            "@id": "setu-panel",
            "match": [{ "host": ["panel.example.test"] }],
            "handle": [{
                "handler": "reverse_proxy",
                "upstreams": [{ "dial": "unix//run/setu/http.sock" }]
            }],
            "terminal": true
        }])
    );
    assert!(with_panel["apps"].get("tls").is_none());
}

#[test]
fn caddy_api_dropin_is_golden() {
    assert_eq!(
        CADDY_DROPIN,
        "[Service]
ExecStart=
ExecStart=/usr/bin/caddy run --environ --config /etc/caddy/setu.json --resume
RuntimeDirectory=caddy
RuntimeDirectoryMode=0750
Group=caddy
"
    );
}
