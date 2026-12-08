//! OOM kills of site units, read from the journal (owner 2026-12-01).
//!
//! When the kernel OOM killer kills a site at its `MemoryMax`, systemd
//! logs `setu-site@<short>.service: Failed with result 'oom-kill'`
//! (`MESSAGE_ID` [`FAILURE_MESSAGE_ID`], field `UNIT_RESULT=oom-kill`) and,
//! for the same run, its resource use (`MESSAGE_ID`
//! [`RESOURCES_MESSAGE_ID`], field `MEMORY_PEAK` in bytes). The unit then
//! restarts after `RestartSec=2`, which resets the unit's `Result`, so a
//! 15 s poll of `systemctl show` would miss most kills; the journal keeps
//! them.
//!
//! One `journalctl` per heartbeat, as the agent user (member of
//! `systemd-journal`), never through the helper. There is no cursor: each
//! read covers a window that starts [`OVERLAP`] before the last delivered
//! heartbeat (at most [`LOOKBACK_MAX`] back, also the window after an
//! agent restart), and the control plane keys a kill on (site, journal
//! time), so a kill reported twice is stored and notified once.

use std::collections::BTreeSet;
use std::path::Path;
use std::time::Duration;

use chrono::{DateTime, Utc};
use setu_proto::OomKill;

/// systemd's `SD_MESSAGE_UNIT_FAILURE_RESULT` ("Failed with result …").
pub const FAILURE_MESSAGE_ID: &str = "d9b373ed55a64feb8242e02dbe79a49c";
/// systemd's `SD_MESSAGE_UNIT_RESOURCES` ("Consumed …, N memory peak").
pub const RESOURCES_MESSAGE_ID: &str = "ae8f7b866b0347b9af31fe1c80b127c0";
/// Each read starts this long before the previous delivered one.
pub const OVERLAP: Duration = Duration::from_secs(120);
/// Never read further back than this (also the first read after start).
pub const LOOKBACK_MAX: Duration = Duration::from_hours(24);
/// A resource entry belongs to a failure entry of the same unit logged
/// within this distance (systemd writes both in one state change).
const PAIR_WINDOW_US: i64 = 5_000_000;
/// At most this many kills per heartbeat (newest kept).
pub const MAX_PER_HEARTBEAT: usize = setu_proto::MAX_OOM_KILLS_PER_HEARTBEAT;
/// journalctl prints at most the newest this many entries of a window
/// (`--lines`): a kill is a failure and a resource entry, and other
/// failures of site units share the filter, so this leaves room for
/// [`MAX_PER_HEARTBEAT`] kills and keeps a crash-looping site's 24 h
/// read small.
pub const MAX_JOURNAL_LINES: usize = 8 * MAX_PER_HEARTBEAT;

/// journalctl argv (after the program name) for entries since `since`.
pub fn journal_args(since: DateTime<Utc>) -> Vec<String> {
    vec![
        "-o".to_string(),
        "json".to_string(),
        "--no-pager".to_string(),
        "--output-fields=UNIT,UNIT_RESULT,MEMORY_PEAK,MESSAGE_ID".to_string(),
        format!("--since=@{}", since.timestamp()),
        format!("--lines={MAX_JOURNAL_LINES}"),
        // Two values of one field are ORed by journalctl.
        format!("MESSAGE_ID={FAILURE_MESSAGE_ID}"),
        format!("MESSAGE_ID={RESOURCES_MESSAGE_ID}"),
    ]
}

/// Where the next read starts: [`OVERLAP`] before the last delivered
/// read, never more than [`LOOKBACK_MAX`] before `now`.
pub fn window_start(last_delivered: Option<DateTime<Utc>>, now: DateTime<Utc>) -> DateTime<Utc> {
    let floor = now - chrono::Duration::from_std(LOOKBACK_MAX).unwrap_or(chrono::Duration::zero());
    let overlap = chrono::Duration::from_std(OVERLAP).unwrap_or(chrono::Duration::zero());
    last_delivered.map_or(floor, |t| (t - overlap).max(floor))
}

struct Entry {
    short: String,
    at_us: i64,
    failure_oom: bool,
    peak: Option<u64>,
    resources: bool,
}

/// The short id of `setu-site@<short>.service`, when it is one.
fn site_short(unit: &str) -> Option<&str> {
    let short = unit.strip_prefix("setu-site@")?.strip_suffix(".service")?;
    crate::paths::check_short(short).ok()?;
    Some(short)
}

fn field<'a>(v: &'a serde_json::Value, key: &str) -> Option<&'a str> {
    v.get(key).and_then(serde_json::Value::as_str)
}

/// The OOM kills in `journalctl -o json` output, for sites in `known`
/// only, oldest first; each with the memory peak of the resource entry of
/// the same unit logged closest to it (within 5 s).
pub fn parse(text: &str, known: &BTreeSet<String>) -> Vec<OomKill> {
    let entries: Vec<Entry> = text
        .lines()
        .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
        .filter_map(|v| {
            let short = site_short(field(&v, "UNIT")?)?;
            if !known.contains(short) {
                return None;
            }
            let at_us = field(&v, "__REALTIME_TIMESTAMP")?.parse::<i64>().ok()?;
            let id = field(&v, "MESSAGE_ID")?;
            Some(Entry {
                short: short.to_string(),
                at_us,
                failure_oom: id == FAILURE_MESSAGE_ID
                    && field(&v, "UNIT_RESULT") == Some("oom-kill"),
                resources: id == RESOURCES_MESSAGE_ID,
                peak: field(&v, "MEMORY_PEAK").and_then(|p| p.parse::<u64>().ok()),
            })
        })
        .collect();
    // Per unit, the resource entries with a peak by time, so each failure
    // finds its closest one by binary search: O((n + m) log m).
    let mut peaks: std::collections::BTreeMap<&str, Vec<(i64, u64)>> =
        std::collections::BTreeMap::new();
    for e in entries.iter().filter(|e| e.resources) {
        if let Some(p) = e.peak {
            peaks
                .entry(e.short.as_str())
                .or_default()
                .push((e.at_us, p));
        }
    }
    for list in peaks.values_mut() {
        list.sort_unstable();
    }
    let nearest = |short: &str, at_us: i64| -> Option<u64> {
        let list = peaks.get(short)?;
        let i = list.partition_point(|(t, _)| *t < at_us);
        [i.checked_sub(1), Some(i)]
            .into_iter()
            .flatten()
            .filter_map(|j| list.get(j))
            .map(|(t, p)| ((t - at_us).abs(), *p))
            .filter(|(d, _)| *d <= PAIR_WINDOW_US)
            .min_by_key(|(d, _)| *d)
            .map(|(_, p)| p)
    };
    // Keyed on (time, short): one kill per pair, oldest first.
    let mut kills: std::collections::BTreeMap<(i64, &str), Option<u64>> =
        std::collections::BTreeMap::new();
    for e in entries.iter().filter(|e| e.failure_oom) {
        let peak = nearest(&e.short, e.at_us);
        let slot = kills.entry((e.at_us, e.short.as_str())).or_default();
        *slot = slot.or(peak);
    }
    let skip = kills.len().saturating_sub(MAX_PER_HEARTBEAT);
    kills
        .into_iter()
        .skip(skip)
        .filter_map(|((at_us, short), memory_peak_bytes)| {
            Some(OomKill {
                short_id: short.to_string(),
                at: DateTime::<Utc>::from_timestamp_micros(at_us)?,
                memory_peak_bytes,
            })
        })
        .collect()
}

/// Read the kills since `since` for the sites in `known`. `program` is
/// `journalctl` in production (a fake script in tests).
pub async fn read(
    program: &Path,
    since: DateTime<Utc>,
    known: &BTreeSet<String>,
) -> anyhow::Result<Vec<OomKill>> {
    if known.is_empty() {
        return Ok(Vec::new());
    }
    let out = tokio::process::Command::new(program)
        .args(journal_args(since))
        .output()
        .await
        .map_err(|e| anyhow::anyhow!("cannot run journalctl: {e}"))?;
    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr);
        anyhow::bail!(
            "journalctl failed: {}",
            err.lines().next().unwrap_or("non-zero exit")
        );
    }
    Ok(parse(&String::from_utf8_lossy(&out.stdout), known))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn known(shorts: &[&str]) -> BTreeSet<String> {
        shorts.iter().map(|s| (*s).to_string()).collect()
    }

    fn failure(unit: &str, at_us: i64, result: &str) -> String {
        serde_json::json!({
            "UNIT": unit, "MESSAGE_ID": FAILURE_MESSAGE_ID, "UNIT_RESULT": result,
            "__REALTIME_TIMESTAMP": at_us.to_string(),
        })
        .to_string()
    }

    fn resources(unit: &str, at_us: i64, peak: u64) -> String {
        serde_json::json!({
            "UNIT": unit, "MESSAGE_ID": RESOURCES_MESSAGE_ID, "MEMORY_PEAK": peak.to_string(),
            "__REALTIME_TIMESTAMP": at_us.to_string(),
        })
        .to_string()
    }

    const T: i64 = 1_796_221_404_282_034;

    #[test]
    fn pairs_a_kill_with_its_memory_peak() {
        let text = [
            failure("setu-site@abcd1234.service", T, "oom-kill"),
            resources("setu-site@abcd1234.service", T + 300, 536_870_912),
        ]
        .join("\n");
        let kills = parse(&text, &known(&["abcd1234"]));
        assert_eq!(
            kills,
            vec![OomKill {
                short_id: "abcd1234".to_string(),
                at: DateTime::<Utc>::from_timestamp_micros(T).unwrap(),
                memory_peak_bytes: Some(536_870_912),
            }]
        );
    }

    #[test]
    fn ignores_other_results_units_and_unknown_sites() {
        let text = [
            failure("setu-site@abcd1234.service", T, "exit-code"),
            failure("postgresql.service", T, "oom-kill"),
            failure("setu-site@zzzz9999.service", T, "oom-kill"),
            failure("setu-site@../etc.service", T, "oom-kill"),
            "not json".to_string(),
            serde_json::json!({"UNIT": "setu-site@abcd1234.service", "MESSAGE_ID": FAILURE_MESSAGE_ID,
                "UNIT_RESULT": "oom-kill", "__REALTIME_TIMESTAMP": "soon"})
            .to_string(),
        ]
        .join("\n");
        assert_eq!(parse(&text, &known(&["abcd1234"])), vec![]);
    }

    #[test]
    fn peak_comes_from_the_same_unit_within_five_seconds() {
        let text = [
            resources("setu-site@abcd1234.service", T - 60_000_000, 1),
            resources("setu-site@efgh5678.service", T + 10, 2),
            failure("setu-site@abcd1234.service", T, "oom-kill"),
            failure("setu-site@efgh5678.service", T + 20_000_000, "oom-kill"),
            resources("setu-site@efgh5678.service", T + 20_000_400, 3),
        ]
        .join("\n");
        let kills = parse(&text, &known(&["abcd1234", "efgh5678"]));
        assert_eq!(kills.len(), 2);
        assert_eq!(kills[0].short_id, "abcd1234");
        assert_eq!(kills[0].memory_peak_bytes, None);
        assert_eq!(kills[1].short_id, "efgh5678");
        assert_eq!(kills[1].memory_peak_bytes, Some(3));
    }

    #[test]
    fn the_same_entry_twice_is_one_kill() {
        let line = failure("setu-site@abcd1234.service", T, "oom-kill");
        let text = [
            line.clone(),
            line,
            resources("setu-site@abcd1234.service", T + 300, 42),
        ]
        .join("\n");
        let kills = parse(&text, &known(&["abcd1234"]));
        assert_eq!(kills.len(), 1);
        assert_eq!(kills[0].memory_peak_bytes, Some(42));
    }

    #[test]
    fn keeps_the_newest_kills_when_there_are_too_many() {
        let max = i64::try_from(MAX_PER_HEARTBEAT).unwrap();
        let text: Vec<String> = (0..(max + 5))
            .map(|i| failure("setu-site@abcd1234.service", T + i * 10_000_000, "oom-kill"))
            .collect();
        let kills = parse(&text.join("\n"), &known(&["abcd1234"]));
        assert_eq!(kills.len(), MAX_PER_HEARTBEAT);
        assert_eq!(
            kills.last().unwrap().at,
            DateTime::<Utc>::from_timestamp_micros(T + (max + 4) * 10_000_000).unwrap()
        );
    }

    #[test]
    fn window_overlaps_the_last_delivery_and_is_bounded() {
        let now = DateTime::<Utc>::from_timestamp(2_000_000_000, 0).unwrap();
        assert_eq!(window_start(None, now), now - chrono::Duration::hours(24));
        let last = now - chrono::Duration::seconds(15);
        assert_eq!(
            window_start(Some(last), now),
            last - chrono::Duration::seconds(120)
        );
        let old = now - chrono::Duration::days(3);
        assert_eq!(
            window_start(Some(old), now),
            now - chrono::Duration::hours(24)
        );
    }

    #[test]
    fn args_match_both_message_ids_since_the_window() {
        let since = DateTime::<Utc>::from_timestamp(1_700_000_000, 0).unwrap();
        let args = journal_args(since);
        assert!(args.contains(&"--since=@1700000000".to_string()));
        assert!(args.contains(&format!("--lines={MAX_JOURNAL_LINES}")));
        assert!(args.contains(&format!("MESSAGE_ID={FAILURE_MESSAGE_ID}")));
        assert!(args.contains(&format!("MESSAGE_ID={RESOURCES_MESSAGE_ID}")));
    }

    #[tokio::test]
    async fn read_runs_the_program_and_reports_failures() {
        let dir = tempfile::tempdir().unwrap();
        let ok = dir.path().join("ok.sh");
        let line = failure("setu-site@abcd1234.service", T, "oom-kill");
        std::fs::write(&ok, format!("#!/bin/sh\ncat <<'EOF'\n{line}\nEOF\n")).unwrap();
        let bad = dir.path().join("bad.sh");
        std::fs::write(
            &bad,
            "#!/bin/sh\necho 'No journal files were found.' >&2\nexit 1\n",
        )
        .unwrap();
        for p in [&ok, &bad] {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::set_permissions(p, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let since = DateTime::<Utc>::from_timestamp(0, 0).unwrap();
        let k = known(&["abcd1234"]);
        assert_eq!(read(&ok, since, &k).await.unwrap().len(), 1);
        assert_eq!(read(&ok, since, &BTreeSet::new()).await.unwrap(), vec![]);
        let err = read(&bad, since, &k).await.unwrap_err().to_string();
        assert!(err.contains("No journal files were found."), "{err}");
        let missing = read(&dir.path().join("none"), since, &k).await.unwrap_err();
        assert!(missing.to_string().contains("cannot run journalctl"));
    }
}
