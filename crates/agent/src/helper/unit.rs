//! `write-unit` (the per-site drop-in) and `unit {op}` (systemctl).
//!
//! The drop-in is rendered from the fixed template
//! `assets/dropin.conf.tmpl`; every value is validated and the args are
//! systemd-quoted (`%`→`%%`, `$`→`$$`, `\` and `"` escaped, quoted when
//! not plain). Control characters are refused, so no value can start a
//! new directive line.
//!
//! The drop-in also adds the site's `uid . port` to the firewall set
//! `inet setu site_own` while the unit runs (`ExecStartPre=+`, deleted by
//! `ExecStopPost=+`): `nftables.conf` drops loopback connections from
//! site uids to site ports except to the site's own port (S-M2).

use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::os::fd::AsFd;
use std::sync::{Arc, Mutex};

use serde_json::json;

use super::fs::{
    ensure_dir, kind_at, open_dir_nofollow, open_root, read_file_nofollow, walk_create,
    walk_nofollow, write_atomic,
};
use super::users::user_name;
use super::{unit_name, validate, Ctx, HelperError, UNITS};

/// The fixed drop-in template (golden asset).
pub const DROPIN_TEMPLATE: &str = include_str!("../../assets/dropin.conf.tmpl");

/// Drop-in file name inside `setu-site@<short>.service.d/`.
pub const DROPIN_NAME: &str = "10-setu.conf";

/// `WorkingDirectory=` choice: proto's mirror of the manifest's
/// `run.workdir` (`exec_dir` | `bin` | `data`), one type end to end.
pub use setu_proto::Workdir;

/// `write-unit` input: helper-local, built by the agent from proto's
/// `SiteSpec` (nothing path-like crosses sudo).
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UnitInput {
    pub short_id: String,
    pub version: String,
    pub exec: String,
    pub args: Vec<String>,
    pub workdir: Workdir,
    pub memory_mb: u32,
    pub cpu_percent: u32,
    /// The site's loopback port (20000–29999): the one site port its
    /// own uid may connect to.
    pub port: u16,
}

/// `own-port` input: the site's port, as in [`UnitInput::port`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OwnPortInput {
    pub port: u16,
}

/// The `{own}` value of the template: one `site_own` element.
fn own_element(uid: u32, port: u16) -> String {
    format!("{{ {uid} . {port} }}")
}

/// The template's two firewall lines for `own`.
fn own_lines(own: &str) -> String {
    let mut out = String::new();
    for l in DROPIN_TEMPLATE.lines().filter(|l| l.contains("site_own")) {
        out.push_str(&l.replace("{own}", own));
        out.push('\n');
    }
    out
}

/// `unit` ops.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UnitOp {
    Start,
    Stop,
    Restart,
    Show,
}

impl UnitOp {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Start => "start",
            Self::Stop => "stop",
            Self::Restart => "restart",
            Self::Show => "show",
        }
    }
}

/// `unit` input.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UnitOpInput {
    pub op: UnitOp,
    /// `show` only: measure `data_bytes` (`du -sb data/` as root).
    /// `false` skips the walk; the agent reuses its cached figure (#5).
    #[serde(default = "measure_data_bytes")]
    pub data_bytes: bool,
}

fn measure_data_bytes() -> bool {
    true
}

/// Properties `unit show` returns (spec §4), plus `data_bytes`.
pub const SHOW_PROPS: [&str; 7] = [
    "ActiveState",
    "SubState",
    "MainPID",
    "ControlGroup",
    "MemoryCurrent",
    "CPUUsageNSec",
    "NRestarts",
];

/// One `ExecStart` argument, systemd-quoted.
pub fn quote_arg(arg: &str) -> String {
    let plain = !arg.is_empty()
        && arg
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-_./:=,+@".contains(&b));
    let mut out = String::with_capacity(arg.len() + 2);
    for c in arg.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '%' => out.push_str("%%"),
            '$' => out.push_str("$$"),
            c => out.push(c),
        }
    }
    if plain {
        out
    } else {
        format!("\"{out}\"")
    }
}

/// Validate every field of a `write-unit` input.
pub fn check_input(input: &UnitInput) -> Result<(), HelperError> {
    validate::site(&input.short_id)?;
    validate::version(&input.version)?;
    validate::exec(&input.exec)?;
    for a in &input.args {
        validate::arg(a)?;
    }
    if input.memory_mb == 0 || input.cpu_percent == 0 {
        return Err(HelperError::Invalid("limits".to_string()));
    }
    validate::site_port(input.port)
}

/// Render the drop-in for a validated input; `uid` is the site user's
/// (`Users::site_ids`, which refuses one outside 30000–39999).
pub fn render_dropin(input: &UnitInput, uid: u32) -> Result<String, HelperError> {
    check_input(input)?;
    let short = &input.short_id;
    let current = format!("/srv/setu/sites/{short}/bin/current");
    let workdir = match input.workdir {
        Workdir::ExecDir => match input.exec.rsplit_once('/') {
            Some((dir, _)) => format!("{current}/{dir}"),
            None => current.clone(),
        },
        Workdir::Bin => current.clone(),
        Workdir::Data => format!("/srv/setu/sites/{short}/data"),
    };
    let args: Vec<String> = input.args.iter().map(|a| quote_arg(a)).collect();
    let values: BTreeMap<&str, String> = BTreeMap::from([
        ("short", short.clone()),
        ("exec", input.exec.clone()),
        ("args", args.join(" ")),
        ("workdir", workdir),
        ("memory_mb", input.memory_mb.to_string()),
        ("cpu_percent", input.cpu_percent.to_string()),
        ("own", own_element(uid, input.port)),
    ]);
    // Single pass: a value is never re-scanned for placeholders.
    let mut out = String::with_capacity(DROPIN_TEMPLATE.len() + 128);
    let mut rest = DROPIN_TEMPLATE;
    while let Some(start) = rest.find('{') {
        out.push_str(&rest[..start]);
        let after = &rest[start + 1..];
        let end = after
            .find('}')
            .ok_or_else(|| HelperError::Invalid("template".to_string()))?;
        let key = &after[..end];
        let value = values
            .get(key)
            .ok_or_else(|| HelperError::Invalid(format!("template key {key}")))?;
        out.push_str(value);
        rest = &after[end + 1..];
    }
    out.push_str(rest);
    // No args leaves a trailing space on `ExecStart=`.
    let mut text: String = out
        .lines()
        .map(str::trim_end)
        .collect::<Vec<_>>()
        .join("\n");
    text.push('\n');
    Ok(text)
}

#[allow(clippy::needless_pass_by_value)] // reviewed: kept as-is (R150)
pub fn write_unit(
    ctx: &Ctx,
    short: &str,
    input: UnitInput,
) -> Result<serde_json::Value, HelperError> {
    if input.short_id != short {
        return Err(HelperError::Invalid(
            "short_id (does not match --site)".to_string(),
        ));
    }
    check_input(&input)?;
    let (uid, _) = ctx
        .users
        .site_ids(short)?
        .ok_or_else(|| HelperError::Refused(format!("{} does not exist", user_name(short))))?;
    // A site's port never changes: the control plane writes `sites.port`
    // only when it inserts the site (crates/db, `UNIQUE (server_id, port)`).
    // If it ever could, a rewrite with a new port on a running unit would
    // leave `{ uid . old port }` in `site_own` (the reloaded ExecStopPost
    // deletes the new one): delete the uid's elements here then.
    let text = render_dropin(&input, uid)?;
    let root = open_root(&ctx.root)?;
    let units = walk_create(root.as_fd(), &UNITS)?;
    let dir_name = format!("{}.d", unit_name(short));
    let (dir, _) = ensure_dir(units.as_fd(), OsStr::new(&dir_name), 0o755)?;
    let mut comps: Vec<&str> = UNITS.to_vec();
    comps.push(&dir_name);
    let dir_path = ctx.path(&comps);
    ctx.own.chown(dir.as_fd(), &dir_path, 0, 0)?;
    ctx.own.chmod(dir.as_fd(), &dir_path, 0o755)?;
    let name = OsStr::new(DROPIN_NAME);
    if read_file_nofollow(dir.as_fd(), name)?.as_deref() == Some(text.as_bytes()) {
        return Ok(json!({ "changed": false }));
    }
    write_atomic(
        ctx.own.as_ref(),
        dir.as_fd(),
        name,
        &dir_path.join(DROPIN_NAME),
        text.as_bytes(),
        0,
        0,
        0o644,
    )?;
    ctx.units.daemon_reload()?;
    Ok(json!({ "changed": true }))
}

/// `own-port`: bring a drop-in written before 0.1.11 (no `site_own`
/// lines) up to the template's firewall lines, and add the element now
/// when the unit runs, so a running site keeps reaching its own port
/// without a restart. The agent calls it once per site when it starts.
/// No drop-in (a site not provisioned yet): nothing to do.
pub fn own_port(
    ctx: &Ctx,
    short: &str,
    input: OwnPortInput,
) -> Result<serde_json::Value, HelperError> {
    validate::site_port(input.port)?;
    let (uid, _) = ctx
        .users
        .site_ids(short)?
        .ok_or_else(|| HelperError::Refused(format!("{} does not exist", user_name(short))))?;
    let root = open_root(&ctx.root)?;
    let dir_name = format!("{}.d", unit_name(short));
    let units = match walk_nofollow(root.as_fd(), &UNITS) {
        Ok(fd) => fd,
        Err(_) if kind_at(root.as_fd(), OsStr::new(UNITS[0]))?.is_none() => {
            return Ok(json!({ "changed": false }));
        }
        Err(e) => return Err(e),
    };
    if kind_at(units.as_fd(), OsStr::new(&dir_name))?.is_none() {
        return Ok(json!({ "changed": false }));
    }
    let dir = open_dir_nofollow(units.as_fd(), OsStr::new(&dir_name))?;
    let name = OsStr::new(DROPIN_NAME);
    let Some(bytes) = read_file_nofollow(dir.as_fd(), name)? else {
        return Ok(json!({ "changed": false }));
    };
    let text = String::from_utf8(bytes)
        .map_err(|_| HelperError::Refused(format!("{DROPIN_NAME} is not UTF-8")))?;
    // The element the unit's own lines add and delete: from the drop-in
    // when it has them (an element ExecStopPost never deletes must not be
    // added), else the input port, written now.
    let port = match dropin_own(&text) {
        Some((u, p)) if u == uid => p,
        Some((u, _)) => {
            return Err(HelperError::Refused(format!(
                "{DROPIN_NAME} names uid {u}, the site user is {uid}"
            )))
        }
        None => input.port,
    };
    let own = own_element(uid, port);
    let has_own = text
        .lines()
        .any(|l| l.starts_with("ExecStartPre=-+/usr/sbin/nft "));
    if has_own && dropin_own(&text).is_none() {
        // An own line ExecStopPost may not delete the input port's
        // element for: adding that element could leave it behind.
        return Err(HelperError::Refused(format!(
            "{DROPIN_NAME} has an nft line that is not the template's"
        )));
    }
    let changed = if has_own {
        false
    } else {
        // After the last `ExecStart=` line, where the template has them.
        let mut out = String::with_capacity(text.len() + 160);
        let mut placed = false;
        let lines: Vec<&str> = text.lines().collect();
        let last_exec = lines.iter().rposition(|l| l.starts_with("ExecStart="));
        for (i, l) in lines.iter().enumerate() {
            out.push_str(l);
            out.push('\n');
            if Some(i) == last_exec {
                out.push_str(&own_lines(&own));
                placed = true;
            }
        }
        if !placed {
            return Err(HelperError::Refused(format!(
                "{DROPIN_NAME} has no ExecStart= line"
            )));
        }
        let mut comps: Vec<&str> = UNITS.to_vec();
        comps.push(&dir_name);
        write_atomic(
            ctx.own.as_ref(),
            dir.as_fd(),
            name,
            &ctx.path(&comps).join(DROPIN_NAME),
            out.as_bytes(),
            0,
            0,
            0o644,
        )?;
        ctx.units.daemon_reload()?;
        true
    };
    let unit = unit_name(short);
    // `is_running` for both reads: a unit already `deactivating` gets no
    // add (and no add-then-delete round trip).
    let mut added = ctx.units.is_running(&unit)?;
    if added {
        ctx.units.nft_add_own(uid, port)?;
        // The unit may have stopped between the check and the add, after
        // its ExecStopPost ran: nothing would delete the element then, and
        // the next site given this uid could reach the port. Only a
        // running state keeps it: a `deactivating` unit may be past its
        // ExecStopPost already. The reverse race (a `Restart=` whose
        // ExecStartPre added the element between the two reads) loses
        // the element until the next pass re-adds it; that heals itself.
        if !ctx.units.is_running(&unit)? {
            ctx.units.nft_del_uid(uid)?;
            added = false;
        }
    }
    Ok(json!({ "changed": changed, "added": added }))
}

/// `(uid, port)` of the drop-in's `ExecStartPre` `site_own` line, if any.
fn dropin_own(text: &str) -> Option<(u32, u16)> {
    const PREFIX: &str = "ExecStartPre=-+/usr/sbin/nft add element inet setu site_own { ";
    text.lines().find_map(|l| {
        let rest = l.strip_prefix(PREFIX)?.strip_suffix(" }")?;
        let (u, p) = rest.split_once(" . ")?;
        Some((u.trim().parse().ok()?, p.trim().parse().ok()?))
    })
}

pub fn unit_op(
    ctx: &Ctx,
    short: &str,
    input: UnitOpInput,
) -> Result<serde_json::Value, HelperError> {
    let unit = unit_name(short);
    match input.op {
        UnitOp::Show => {
            let props = ctx.units.show(&unit)?;
            let mut out = serde_json::Map::new();
            for key in SHOW_PROPS {
                let v = props.get(key).cloned().unwrap_or_default();
                out.insert(key.to_string(), serde_json::Value::String(v));
            }
            if input.data_bytes {
                out.insert("data_bytes".to_string(), json!(data_bytes(ctx, short)));
            }
            Ok(serde_json::Value::Object(out))
        }
        op => {
            ctx.units.op(op, &unit)?;
            Ok(json!({}))
        }
    }
}

/// `du -sb data/` as root (0 when the dir is missing or `du` fails).
fn data_bytes(ctx: &Ctx, short: &str) -> u64 {
    let path = ctx.site_path(short, &["data"]);
    if !path.is_dir() {
        return 0;
    }
    std::process::Command::new("/usr/bin/du")
        .arg("-sb")
        .arg("--")
        .arg(&path)
        .env_clear()
        .output()
        .ok()
        .filter(|o| o.status.success())
        .and_then(|o| {
            String::from_utf8_lossy(&o.stdout)
                .split_whitespace()
                .next()
                .and_then(|n| n.parse().ok())
        })
        .unwrap_or(0)
}

/// systemd (and the `site_own` firewall set) side effects of the helper.
pub trait Systemctl: Send + Sync {
    /// `start|stop|restart` (never `show`).
    fn op(&self, op: UnitOp, unit: &str) -> Result<(), HelperError>;
    /// `show -p <SHOW_PROPS>` as a map.
    fn show(&self, unit: &str) -> Result<BTreeMap<String, String>, HelperError>;
    fn daemon_reload(&self) -> Result<(), HelperError>;
    /// `nft add element inet setu site_own { uid . port }` (idempotent).
    fn nft_add_own(&self, uid: u32, port: u16) -> Result<(), HelperError>;
    /// Delete every `site_own` element of `uid`, whatever its port; a
    /// missing table or set is fine. The count deleted.
    fn nft_del_uid(&self, uid: u32) -> Result<usize, HelperError>;
    /// Anything but `inactive`/`failed` counts as active.
    fn is_active(&self, unit: &str) -> Result<bool, HelperError> {
        let props = self.show(unit)?;
        let state = props.get("ActiveState").map_or("", String::as_str);
        Ok(!matches!(state, "inactive" | "failed" | ""))
    }
    /// Only `active`/`activating`/`reloading` count as running (not
    /// `deactivating`). `activating` includes `auto-restart` (ExecStopPost
    /// has run, the unit waits for `RestartSec`): an element added then
    /// stays if the unit is stopped before it restarts, since that stop
    /// runs no ExecStopPost. It is the site's own uid and port, and
    /// `site-remove` deletes by uid, so nothing is exposed.
    fn is_running(&self, unit: &str) -> Result<bool, HelperError> {
        let props = self.show(unit)?;
        let state = props.get("ActiveState").map_or("", String::as_str);
        Ok(matches!(state, "active" | "activating" | "reloading"))
    }
}

/// Parse `KEY=VALUE` lines.
pub fn parse_show(text: &str) -> BTreeMap<String, String> {
    text.lines()
        .filter_map(|l| l.split_once('='))
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect()
}

/// Production: `/usr/bin/systemctl`.
#[derive(Debug, Clone, Copy, Default)]
pub struct RealSystemctl;

fn systemctl(args: &[&str]) -> Result<String, HelperError> {
    let out = std::process::Command::new("/usr/bin/systemctl")
        .args(args)
        .env_clear()
        .env("PATH", "/usr/sbin:/usr/bin:/sbin:/bin")
        .output()
        .map_err(|e| HelperError::Command("systemctl".into(), e.to_string()))?;
    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr);
        return Err(HelperError::Command(
            format!("systemctl {}", args.first().copied().unwrap_or("")),
            err.lines().next().unwrap_or("non-zero exit").to_string(),
        ));
    }
    Ok(String::from_utf8_lossy(&out.stdout).to_string())
}

/// The `systemctl` invocations of one op. A site's desired state must
/// survive a reboot (spec §9 `survives_container_restart`), so `start`
/// also enables the instance and `stop` also disables it; `restart`
/// enables first (it starts a stopped unit too). Ledger R118.
pub fn op_argv(op: UnitOp, unit: &str) -> Result<Vec<Vec<String>>, HelperError> {
    let v = |a: &[&str]| {
        a.iter()
            .map(std::string::ToString::to_string)
            .collect::<Vec<_>>()
    };
    Ok(match op {
        UnitOp::Start => vec![v(&["enable", "--now", unit])],
        UnitOp::Stop => vec![v(&["disable", "--now", unit])],
        UnitOp::Restart => vec![v(&["enable", unit]), v(&["restart", unit])],
        UnitOp::Show => return Err(HelperError::Invalid("op".to_string())),
    })
}

impl Systemctl for RealSystemctl {
    fn op(&self, op: UnitOp, unit: &str) -> Result<(), HelperError> {
        for argv in op_argv(op, unit)? {
            let args: Vec<&str> = argv.iter().map(String::as_str).collect();
            systemctl(&args)?;
        }
        Ok(())
    }

    fn show(&self, unit: &str) -> Result<BTreeMap<String, String>, HelperError> {
        let props = format!("--property={}", SHOW_PROPS.join(","));
        systemctl(&["show", &props, unit]).map(|t| parse_show(&t))
    }

    fn daemon_reload(&self) -> Result<(), HelperError> {
        systemctl(&["daemon-reload"]).map(|_| ())
    }

    fn nft_add_own(&self, uid: u32, port: u16) -> Result<(), HelperError> {
        let own = own_element(uid, port);
        nft(&["add", "element", "inet", "setu", "site_own", &own]).map(|_| ())
    }

    fn nft_del_uid(&self, uid: u32) -> Result<usize, HelperError> {
        let listed = match nft(&["-j", "-n", "list", "set", "inet", "setu", "site_own"]) {
            Ok(text) => text,
            // No table or set (never installed, or not loaded yet): no
            // element. Only a `list` nft ran and answered so; a failed
            // spawn of nft itself (named plain `nft`) is an error.
            Err(HelperError::Command(cmd, e))
                if cmd.starts_with("nft -j") && e.contains("No such file or directory") =>
            {
                return Ok(0)
            }
            Err(e) => return Err(e),
        };
        let ports = own_ports_of(&listed, uid)?;
        for port in &ports {
            let own = own_element(uid, *port);
            nft(&["delete", "element", "inet", "setu", "site_own", &own])?;
        }
        Ok(ports.len())
    }
}

/// Run `/usr/sbin/nft` with a clean environment; its stdout, or the
/// first stderr line as the error.
fn nft(args: &[&str]) -> Result<String, HelperError> {
    let out = std::process::Command::new("/usr/sbin/nft")
        .args(args)
        .env_clear()
        .env("PATH", "/usr/sbin:/usr/bin:/sbin:/bin")
        .output()
        .map_err(|e| HelperError::Command("nft".into(), e.to_string()))?;
    if out.status.success() {
        Ok(String::from_utf8_lossy(&out.stdout).into_owned())
    } else {
        let err = String::from_utf8_lossy(&out.stderr);
        Err(HelperError::Command(
            format!(
                "nft {}",
                args.iter().take(2).copied().collect::<Vec<_>>().join(" ")
            ),
            err.lines().next().unwrap_or("non-zero exit").to_string(),
        ))
    }
}

/// The ports of `uid`'s elements in `nft -j -n list set inet setu
/// site_own` output (`{"nftables": [.., {"set": {.., "elem": [{"concat":
/// [uid, port]}, ..]}}]}`); no `elem` key is an empty set. Anything else
/// in an element is refused rather than skipped, so a format change shows.
pub fn own_ports_of(listed: &str, uid: u32) -> Result<Vec<u16>, HelperError> {
    let bad = |what: &str| {
        HelperError::Command("nft list set".into(), format!("unexpected JSON: {what}"))
    };
    let v: serde_json::Value = serde_json::from_str(listed).map_err(|_| bad("not JSON"))?;
    let items = v["nftables"]
        .as_array()
        .ok_or_else(|| bad("no nftables array"))?;
    let mut ports = Vec::new();
    for item in items {
        let Some(elems) = item.get("set").and_then(|s| s.get("elem")) else {
            continue;
        };
        for e in elems
            .as_array()
            .ok_or_else(|| bad("elem is not an array"))?
        {
            let pair = e
                .get("concat")
                .and_then(serde_json::Value::as_array)
                .filter(|a| a.len() == 2)
                .ok_or_else(|| bad("element is not a uid . port pair"))?;
            let (Some(u), Some(p)) = (pair[0].as_u64(), pair[1].as_u64()) else {
                return Err(bad("element value is not a number"));
            };
            if u == u64::from(uid) {
                ports.push(u16::try_from(p).map_err(|_| bad("port out of range"))?);
            }
        }
    }
    Ok(ports)
}

#[derive(Debug, Default)]
struct FakeInner {
    active: std::collections::BTreeSet<String>,
    fail_stop: bool,
    stop_on_add: bool,
    deactivate_on_add: bool,
    deactivating: std::collections::BTreeSet<String>,
    calls: Vec<String>,
    reloads: usize,
}

/// Test double: tracks active units, counts reloads.
#[derive(Debug, Clone, Default)]
pub struct FakeSystemctl {
    inner: Arc<Mutex<FakeInner>>,
}

impl FakeSystemctl {
    pub fn new() -> Self {
        Self::default()
    }

    #[allow(clippy::expect_used)] // reviewed: kept as-is (R150)
    fn lock(&self) -> std::sync::MutexGuard<'_, FakeInner> {
        self.inner.lock().expect("fake systemctl lock")
    }

    pub fn set_active(&self, unit: &str, active: bool) {
        let mut inner = self.lock();
        inner.deactivating.remove(unit);
        if active {
            inner.active.insert(unit.to_string());
        } else {
            inner.active.remove(unit);
        }
    }

    /// Put `unit` in `deactivating` now (stopping, not yet `inactive`).
    pub fn set_deactivating(&self, unit: &str) {
        let mut inner = self.lock();
        inner.active.insert(unit.to_string());
        inner.deactivating.insert(unit.to_string());
    }

    pub fn calls(&self) -> Vec<String> {
        self.lock().calls.clone()
    }

    /// Every later `stop` fails (and leaves the unit active).
    pub fn fail_stop(&self, fail: bool) {
        self.lock().fail_stop = fail;
    }

    /// The next `nft_add_own` stops every unit (a crash right after the
    /// helper read `is_running`).
    pub fn stop_on_add(&self, stop: bool) {
        self.lock().stop_on_add = stop;
    }

    /// The next `nft_add_own` puts every active unit in `deactivating`
    /// (a stop whose ExecStopPost ran, not yet `inactive`).
    pub fn deactivate_on_add(&self, on: bool) {
        self.lock().deactivate_on_add = on;
    }

    pub fn reloads(&self) -> usize {
        self.lock().reloads
    }
}

impl Systemctl for FakeSystemctl {
    fn op(&self, op: UnitOp, unit: &str) -> Result<(), HelperError> {
        let mut inner = self.lock();
        inner.calls.push(format!("{} {unit}", op.as_str()));
        match op {
            UnitOp::Start | UnitOp::Restart => {
                inner.deactivating.remove(unit);
                inner.active.insert(unit.to_string());
            }
            UnitOp::Stop if inner.fail_stop => {
                return Err(HelperError::Command(
                    "systemctl stop".into(),
                    "timeout".into(),
                ));
            }
            UnitOp::Stop => {
                inner.active.remove(unit);
            }
            UnitOp::Show => return Err(HelperError::Invalid("op".to_string())),
        }
        Ok(())
    }

    fn show(&self, unit: &str) -> Result<BTreeMap<String, String>, HelperError> {
        let (active, deactivating) = {
            let inner = self.lock();
            (
                inner.active.contains(unit),
                inner.deactivating.contains(unit),
            )
        };
        let mut m = BTreeMap::new();
        let (state, sub, pid) = if deactivating {
            ("deactivating", "stop-post", "0")
        } else if active {
            ("active", "running", "4242")
        } else {
            ("inactive", "dead", "0")
        };
        m.insert("ActiveState".into(), state.into());
        m.insert("SubState".into(), sub.into());
        m.insert("MainPID".into(), pid.into());
        m.insert(
            "ControlGroup".into(),
            format!("/system.slice/system-setu\\x2dsite.slice/{unit}"),
        );
        m.insert("MemoryCurrent".into(), "1048576".into());
        m.insert("CPUUsageNSec".into(), "2000000000".into());
        m.insert("NRestarts".into(), "0".into());
        Ok(m)
    }

    fn daemon_reload(&self) -> Result<(), HelperError> {
        let mut inner = self.lock();
        inner.reloads += 1;
        inner.calls.push("daemon-reload".to_string());
        Ok(())
    }

    fn nft_add_own(&self, uid: u32, port: u16) -> Result<(), HelperError> {
        let mut inner = self.lock();
        inner.calls.push(format!("nft add {uid} . {port}"));
        if std::mem::take(&mut inner.stop_on_add) {
            inner.active.clear();
        }
        if std::mem::take(&mut inner.deactivate_on_add) {
            let active = std::mem::take(&mut inner.active);
            inner.deactivating.extend(active);
        }
        Ok(())
    }

    fn nft_del_uid(&self, uid: u32) -> Result<usize, HelperError> {
        self.lock().calls.push(format!("nft del {uid}"));
        Ok(0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quoting_escapes_specifiers_and_quotes_when_needed() {
        assert_eq!(quote_arg("serve"), "serve");
        assert_eq!(quote_arg("127.0.0.1:20001"), "127.0.0.1:20001");
        assert_eq!(quote_arg("100%"), "\"100%%\"");
        assert_eq!(quote_arg("$HOME"), "\"$$HOME\"");
        assert_eq!(quote_arg("a b"), "\"a b\"");
        assert_eq!(quote_arg("say \"hi\"\\"), "\"say \\\"hi\\\"\\\\\"");
        assert_eq!(quote_arg(""), "\"\"");
        assert_eq!(quote_arg(";"), "\";\"");
    }

    #[test]
    fn start_and_stop_persist_across_reboot() {
        let u = "setu-site@abcd1234.service";
        let line = |op| {
            op_argv(op, u)
                .expect("op")
                .iter()
                .map(|a| a.join(" "))
                .collect::<Vec<_>>()
        };
        assert_eq!(line(UnitOp::Start), vec![format!("enable --now {u}")]);
        assert_eq!(line(UnitOp::Stop), vec![format!("disable --now {u}")]);
        assert_eq!(
            line(UnitOp::Restart),
            vec![format!("enable {u}"), format!("restart {u}")]
        );
        assert!(op_argv(UnitOp::Show, u).is_err());
    }

    #[test]
    fn parse_show_reads_key_values() {
        let m = parse_show("ActiveState=active\nControlGroup=/system.slice/x\n");
        assert_eq!(m["ActiveState"], "active");
        assert_eq!(m["ControlGroup"], "/system.slice/x");
    }
}
