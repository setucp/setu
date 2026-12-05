//! Site logs: `journalctl -u setu-site@<short> -o json` run as the agent
//! user (member of `systemd-journal`), never through the helper.
//!
//! journalctl runs without `--all`, so it writes a field of 4,096 bytes or
//! more as `null`: that bounds one entry, and such a line shows as
//! [`LONG_LINE`] in its place (it is not shown, nor silently left out).
//!
//! A page has a byte budget as well as a line count (S-L8): up to 5,000
//! lines of almost 4 KiB would be ~20 MiB. A line is still cut at
//! [`MAX_LINE_BYTES`] as a guard, and a page ends early at [`MAX_PAGE_BYTES`] of lines (or
//! [`MAX_RAW_BYTES`] of journalctl output): its cursor is then the last
//! entry it holds, so the next page starts right after it. journalctl's
//! output is read as it comes, and journalctl is stopped once a page is full.

use tokio::io::{AsyncBufReadExt, AsyncReadExt};

use crate::runtime::LogStream;

/// Largest cursor accepted from the control plane.
const MAX_CURSOR: usize = 512;

/// Longest line in a page, in bytes; a longer one is cut at a character
/// boundary and ends with `…` (within the limit).
pub const MAX_LINE_BYTES: usize = 4 * 1024;

/// Most bytes of lines in one page.
pub const MAX_PAGE_BYTES: usize = 1024 * 1024;

/// Most bytes of journalctl output read for one page (JSON carries other
/// fields, and a non-UTF-8 message as an array of numbers).
pub const MAX_RAW_BYTES: usize = 8 * MAX_PAGE_BYTES;

/// The line shown for a message journalctl wrote as `null` (4,096 bytes
/// or more, field name included).
pub const LONG_LINE: &str = "… (a line of about 4 KiB or more is not shown)";

/// Most bytes of journalctl's stderr kept for an error message.
const MAX_STDERR: u64 = 4 * 1024;

/// journalctl argv (after the program name).
pub fn journal_args(short: &str, cursor: Option<&str>, lines: u32) -> anyhow::Result<Vec<String>> {
    crate::paths::check_short(short)?;
    unit_args(&crate::helper::unit_name(short), cursor, lines)
}

/// journalctl argv for a host service from the fixed [`SystemUnit`] set.
pub fn system_journal_args(
    unit: setu_proto::SystemUnit,
    cursor: Option<&str>,
    lines: u32,
) -> anyhow::Result<Vec<String>> {
    unit_args(unit.unit_name(), cursor, lines)
}

fn unit_args(unit: &str, cursor: Option<&str>, lines: u32) -> anyhow::Result<Vec<String>> {
    let mut args = vec![
        "-u".to_string(),
        unit.to_string(),
        "-o".to_string(),
        "json".to_string(),
        "--no-pager".to_string(),
        "-n".to_string(),
        lines.clamp(1, 5000).to_string(),
    ];
    if let Some(c) = cursor {
        if c.is_empty() || c.len() > MAX_CURSOR || !setu_common::validate::no_control(c) {
            anyhow::bail!("invalid journal cursor");
        }
        // One argv element: the cursor can never become a flag.
        args.push(format!("--after-cursor={c}"));
    }
    Ok(args)
}

/// `MESSAGE` of each JSON line, plus the last `__CURSOR`, within the
/// page budget (see the module doc).
pub fn parse_journal_json(text: &str) -> LogStream {
    let mut page = Page::default();
    for line in text.lines() {
        if !page.push(line) {
            break;
        }
    }
    page.stream
}

/// A page being filled, one journalctl JSON line at a time.
#[derive(Default)]
struct Page {
    stream: LogStream,
    /// Bytes of `stream.lines`.
    bytes: usize,
    /// Bytes of journalctl output taken.
    raw: usize,
    /// Entries taken (with or without a message).
    entries: usize,
}

impl Page {
    /// Take one output line; `false`, taking nothing, when it would put
    /// the page over budget. The first entry always fits.
    fn push(&mut self, line: &str) -> bool {
        if line.trim().is_empty() {
            return true;
        }
        let full = |used: usize, add: usize, max: usize| used.saturating_add(add) > max;
        let over_raw = full(self.raw, line.len(), MAX_RAW_BYTES);
        let Ok(v) = serde_json::from_str::<serde_json::Value>(line) else {
            // Not an entry: it counts against the raw budget all the same,
            // so output with no entries is not read to its end.
            if over_raw {
                return false;
            }
            self.raw += line.len();
            return true;
        };
        if self.entries > 0 && over_raw {
            return false;
        }
        let message = message(&v).map(|m| cut(strip_ansi(&m)));
        let len = message.as_ref().map_or(0, String::len);
        if self.entries > 0 && full(self.bytes, len, MAX_PAGE_BYTES) {
            return false;
        }
        self.raw += line.len();
        self.bytes += len;
        self.entries += 1;
        if let Some(c) = v.get("__CURSOR").and_then(|c| c.as_str()) {
            self.stream.next = Some(c.to_string());
        }
        self.stream.lines.extend(message);
        true
    }
}

/// An entry's `MESSAGE`; a non-UTF-8 one arrives as a byte array.
fn message(v: &serde_json::Value) -> Option<String> {
    match v.get("MESSAGE")? {
        serde_json::Value::String(s) => Some(s.clone()),
        serde_json::Value::Array(bytes) => {
            let raw: Vec<u8> = bytes
                .iter()
                .filter_map(|b| b.as_u64().and_then(|b| u8::try_from(b).ok()))
                .collect();
            Some(String::from_utf8_lossy(&raw).into_owned())
        }
        serde_json::Value::Null => Some(LONG_LINE.to_string()),
        _ => None,
    }
}

/// `line` cut to [`MAX_LINE_BYTES`] at a character boundary, ending
/// with `…` when cut.
fn cut(mut line: String) -> String {
    if line.len() <= MAX_LINE_BYTES {
        return line;
    }
    let mut end = MAX_LINE_BYTES - '…'.len_utf8();
    while !line.is_char_boundary(end) {
        end -= 1;
    }
    line.truncate(end);
    line.push('…');
    line
}

/// Drops terminal escape sequences (colours, cursor moves, titles) from a
/// log line. Apps colour their logs whether or not a terminal is reading,
/// and the panel shows plain text, so `ESC[32mINFO` would arrive as
/// garbage. Handles CSI (`ESC [ … final`), OSC (`ESC ] … BEL` or
/// `ESC \\`) and two-byte `ESC x` escapes; any other text is kept.
pub fn strip_ansi(line: &str) -> String {
    if !line.contains('\u{1b}') {
        return line.to_owned();
    }
    let mut out = String::with_capacity(line.len());
    let mut chars = line.chars().peekable();
    while let Some(c) = chars.next() {
        if c != '\u{1b}' {
            out.push(c);
            continue;
        }
        match chars.next() {
            // CSI: parameters and intermediates up to a final byte in @..~.
            Some('[') => {
                for c in chars.by_ref() {
                    if ('@'..='~').contains(&c) {
                        break;
                    }
                }
            }
            // OSC: up to BEL or the string terminator ESC \.
            Some(']') => {
                while let Some(c) = chars.next() {
                    if c == '\u{7}' {
                        break;
                    }
                    if c == '\u{1b}' && chars.peek() == Some(&'\\') {
                        chars.next();
                        break;
                    }
                }
            }
            _ => {}
        }
    }
    out
}

/// Read up to `lines` entries after `cursor`.
/// `program` is `journalctl` in production (a fake script in tests).
pub async fn read(
    program: &std::path::Path,
    short: &str,
    cursor: Option<&str>,
    lines: u32,
) -> anyhow::Result<LogStream> {
    run(program, journal_args(short, cursor, lines)?, cursor).await
}

/// Like [`read`], for a host service.
pub async fn read_system(
    program: &std::path::Path,
    unit: setu_proto::SystemUnit,
    cursor: Option<&str>,
    lines: u32,
) -> anyhow::Result<LogStream> {
    run(program, system_journal_args(unit, cursor, lines)?, cursor).await
}

async fn run(
    program: &std::path::Path,
    args: Vec<String>,
    cursor: Option<&str>,
) -> anyhow::Result<LogStream> {
    let mut child = tokio::process::Command::new(program)
        .args(&args)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .map_err(|e| anyhow::anyhow!("cannot run journalctl: {e}"))?;
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| anyhow::anyhow!("journalctl has no stdout"))?;
    let stderr = child.stderr.take();
    // Read alongside stdout, so a chatty stderr cannot block journalctl:
    // the first MAX_STDERR bytes are kept, the rest drained (closing the
    // pipe early would kill journalctl with SIGPIPE mid-page).
    let stderr = tokio::spawn(async move {
        let mut buf = Vec::new();
        if let Some(mut e) = stderr {
            let _ = (&mut e).take(MAX_STDERR).read_to_end(&mut buf).await;
            let _ = tokio::io::copy(&mut e, &mut tokio::io::sink()).await;
        }
        buf
    });
    let mut reader = tokio::io::BufReader::new(stdout);
    let mut page = Page::default();
    let mut buf = Vec::new();
    let mut full = false;
    loop {
        buf.clear();
        let limit = u64::try_from(MAX_RAW_BYTES + 1).unwrap_or(u64::MAX);
        let n = (&mut reader)
            .take(limit)
            .read_until(b'\n', &mut buf)
            .await
            .map_err(|e| anyhow::anyhow!("cannot read journalctl output: {e}"))?;
        if n == 0 {
            break;
        }
        if n > MAX_RAW_BYTES {
            // One entry over the whole budget: without `--all` journalctl
            // nulls every field of 4 KiB or more, so only a broken journal
            // (or an absurd field count) gets here, not a page to cut.
            anyhow::bail!("journal entry over {MAX_RAW_BYTES} bytes");
        }
        if !page.push(&String::from_utf8_lossy(&buf)) {
            full = true;
            break;
        }
    }
    if full {
        // The page is complete; the rest of the output is not needed.
        let _ = child.start_kill();
        let _ = child.wait().await;
    } else {
        let status = child
            .wait()
            .await
            .map_err(|e| anyhow::anyhow!("cannot run journalctl: {e}"))?;
        if !status.success() {
            let err = stderr.await.unwrap_or_default();
            let err = String::from_utf8_lossy(&err);
            anyhow::bail!(
                "journalctl failed: {}",
                err.lines().next().unwrap_or("non-zero exit")
            );
        }
    }
    let mut stream = page.stream;
    // No new entries: keep the caller's position.
    if stream.next.is_none() {
        stream.next = cursor.map(str::to_string);
    }
    Ok(stream)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn system_args_name_only_the_fixed_units() {
        use setu_proto::SystemUnit;
        let a = system_journal_args(SystemUnit::Caddy, Some("s=1;i=2"), 50).expect("args");
        assert_eq!(a[..2], ["-u", "caddy.service"]);
        assert_eq!(a.last().expect("last"), "--after-cursor=s=1;i=2");
        let a = system_journal_args(SystemUnit::Agent, None, 99_999).expect("args");
        assert_eq!(a[1], "setu-agent.service");
        assert!(a.contains(&"5000".to_string()), "lines are clamped");
        system_journal_args(SystemUnit::Caddy, Some("a\nb"), 1).expect_err("newline");
    }

    #[test]
    fn args_carry_unit_and_cursor_as_one_element() {
        let a = journal_args("abcd1234", Some("s=1;i=2"), 100).expect("args");
        assert_eq!(a[..2], ["-u", "setu-site@abcd1234.service"]);
        assert!(a.contains(&"json".to_string()));
        assert_eq!(a.last().expect("last"), "--after-cursor=s=1;i=2");
        journal_args("abcd1234", Some("x\ny"), 1).expect_err("newline");
        journal_args("../x", None, 1).expect_err("short");
    }

    #[test]
    fn parses_messages_and_last_cursor() {
        let text = concat!(
            "{\"__CURSOR\":\"c1\",\"MESSAGE\":\"hello\"}\n",
            "{\"__CURSOR\":\"c2\",\"MESSAGE\":[104,105]}\n",
            "not json\n"
        );
        let s = parse_journal_json(text);
        assert_eq!(s.lines, ["hello", "hi"]);
        assert_eq!(s.next.as_deref(), Some("c2"));
    }

    fn entry(cursor: &str, message: &str) -> String {
        format!(
            "{}\n",
            serde_json::json!({"__CURSOR": cursor, "MESSAGE": message})
        )
    }

    #[test]
    fn long_lines_are_cut_at_a_char_boundary() {
        // 'é' is two bytes: the cut lands inside one and must back off.
        let long = format!("a{}", "é".repeat(MAX_LINE_BYTES));
        let s = parse_journal_json(&entry("c1", &long));
        let line = &s.lines[0];
        assert!(line.len() <= MAX_LINE_BYTES, "{}", line.len());
        assert!(line.len() > MAX_LINE_BYTES - 8);
        assert!(line.ends_with('…'));
        assert!(long.starts_with(line.trim_end_matches('…')));
        let exact = "x".repeat(MAX_LINE_BYTES);
        assert_eq!(parse_journal_json(&entry("c1", &exact)).lines, [exact]);
    }

    #[test]
    fn a_page_ends_at_its_byte_budget_with_the_cursor_of_its_last_entry() {
        let long = "x".repeat(MAX_LINE_BYTES * 2);
        let per_page = MAX_PAGE_BYTES / MAX_LINE_BYTES;
        let text: String = (0..per_page + 10)
            .map(|i| entry(&format!("c{i}"), &long))
            .collect();
        let s = parse_journal_json(&text);
        assert_eq!(s.lines.len(), per_page);
        assert!(s.lines.iter().map(String::len).sum::<usize>() <= MAX_PAGE_BYTES);
        assert_eq!(s.next, Some(format!("c{}", per_page - 1)));
    }

    #[test]
    fn a_page_ends_at_its_raw_budget() {
        // Entries without a message cost no line bytes, only output.
        let pad = "p".repeat(64 * 1024);
        let line =
            |i: usize| serde_json::json!({"__CURSOR": format!("c{i:03}"), "PAD": pad}).to_string();
        let len = line(0).len();
        let text: String = (0..200).map(|i| line(i) + "\n").collect();
        let s = parse_journal_json(&text);
        let fit = MAX_RAW_BYTES / len;
        assert!(fit < 200);
        assert_eq!(s.next, Some(format!("c{:03}", fit - 1)));
    }

    #[test]
    fn output_that_is_not_json_counts_against_the_raw_budget() {
        let junk = "j".repeat(64 * 1024);
        let mut page = Page::default();
        let mut taken = 0;
        while page.push(&junk) {
            taken += 1;
            assert!(taken <= MAX_RAW_BYTES / junk.len(), "read past the budget");
        }
        assert_eq!(taken, MAX_RAW_BYTES / junk.len());
        assert!(page.stream.lines.is_empty() && page.stream.next.is_none());
    }

    /// Without `--all` journalctl writes a long field as `null`: the line
    /// is marked, not dropped (review of 5f05934, Opus finding 1).
    #[test]
    fn a_message_journalctl_left_out_is_marked() {
        let text = "{\"__CURSOR\":\"c1\",\"MESSAGE\":null}\n\
                    {\"__CURSOR\":\"c2\",\"MESSAGE\":\"short\"}\n";
        let s = parse_journal_json(text);
        assert_eq!(s.lines, [LONG_LINE, "short"]);
        assert_eq!(s.next.as_deref(), Some("c2"));
        let a = journal_args("abcd1234", None, 10).expect("args");
        assert!(!a.iter().any(|x| x == "--all"), "{a:?}");
    }

    #[test]
    fn colour_codes_are_stripped_from_messages() {
        // What a tracing subscriber writes when it thinks a terminal is
        // reading: dim timestamp, green level, dim target.
        let coloured = "\u{1b}[2m2026-10-22T06:37:20Z\u{1b}[0m \u{1b}[32m INFO\u{1b}[0m \u{1b}[2mvyasa::host\u{1b}[0m\u{1b}[2m:\u{1b}[0m docs sync finished";
        let text = format!(
            "{}\n{}\n",
            serde_json::json!({"__CURSOR": "c1", "MESSAGE": coloured}),
            // journald hands control characters over as a byte array.
            serde_json::json!({"__CURSOR": "c2", "MESSAGE": "\u{1b}[31mfail\u{1b}[0m".bytes().collect::<Vec<_>>()}),
        );
        let s = parse_journal_json(&text);
        assert_eq!(
            s.lines,
            [
                "2026-10-22T06:37:20Z  INFO vyasa::host: docs sync finished",
                "fail"
            ]
        );
    }

    #[test]
    fn strip_ansi_keeps_plain_text_and_drops_osc_titles() {
        assert_eq!(strip_ansi("plain [text] ok"), "plain [text] ok");
        assert_eq!(strip_ansi("\u{1b}]0;title\u{7}after"), "after");
        assert_eq!(
            strip_ansi("a\u{1b}]8;;http://x\u{1b}\\link\u{1b}]8;;\u{1b}\\b"),
            "alinkb"
        );
        assert_eq!(strip_ansi("bold \u{1b}[1;31mred\u{1b}[0m"), "bold red");
    }
}
