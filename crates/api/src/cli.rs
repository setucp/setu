//! Helpers behind `setu operator create`, `setu backup` and `setu setting
//! set` (spec §8):
//! passwords never travel on argv.
//!
//! `operator create` reads the password from `SETU_OPERATOR_PASSWORD`, else
//! the first line of stdin. `backup --out <file>` runs `pg_dump -Fc` with
//! the connection taken from the configured database URL and handed to
//! the child as `PGHOST`/`PGPORT`/`PGUSER`/`PGDATABASE`/`PGPASSWORD` (plus
//! `PGSSLMODE` when the URL names one) in its environment.

use std::io::BufRead;
use std::path::Path;

/// Env var that carries the new operator's password.
pub const OPERATOR_PASSWORD_ENV: &str = "SETU_OPERATOR_PASSWORD";

/// The password from `SETU_OPERATOR_PASSWORD`, else the first line of
/// `stdin` (trailing newline removed).
pub fn read_operator_password(
    env: Option<String>,
    stdin: &mut dyn BufRead,
) -> Result<String, String> {
    if let Some(pw) = env.filter(|p| !p.is_empty()) {
        return Ok(pw);
    }
    let mut line = String::new();
    stdin
        .read_line(&mut line)
        .map_err(|e| format!("cannot read the password from stdin: {e}"))?;
    let pw = line.trim_end_matches(['\n', '\r']).to_string();
    if pw.is_empty() {
        return Err(format!(
            "no password: set {OPERATOR_PASSWORD_ENV} or pipe it on stdin"
        ));
    }
    Ok(pw)
}

/// `setu setting set <key> <value>`: the keys an installer or operator
/// may write, each with its value type. `tls_internal` takes `true` or
/// `false`. Everything else (the setup token hash in particular) is
/// refused.
pub fn parse_setting(key: &str, value: &str) -> Result<(&'static str, serde_json::Value), String> {
    match key {
        setu_db::TLS_INTERNAL => match value {
            "true" => Ok((setu_db::TLS_INTERNAL, serde_json::Value::Bool(true))),
            "false" => Ok((setu_db::TLS_INTERNAL, serde_json::Value::Bool(false))),
            _ => Err(format!("{key} takes true or false")),
        },
        _ => Err(format!(
            "unknown setting {key} (known: {})",
            setu_db::TLS_INTERNAL
        )),
    }
}

/// A process to run: program, argv and extra environment.
#[derive(Clone, PartialEq, Eq)]
pub struct Invocation {
    pub program: String,
    pub args: Vec<String>,
    pub env: Vec<(String, String)>,
}

// The environment carries the database password: `Debug` redacts it.
impl std::fmt::Debug for Invocation {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let env: Vec<(&str, &str)> = self
            .env
            .iter()
            .map(|(k, v)| {
                let v = if k == "PGPASSWORD" { "[redacted]" } else { v };
                (k.as_str(), v)
            })
            .collect();
        f.debug_struct("Invocation")
            .field("program", &self.program)
            .field("args", &self.args)
            .field("env", &env)
            .finish()
    }
}

/// Runs an [`Invocation`] (the real one spawns; tests record).
pub trait Runner {
    /// Runs `inv` with its stdout on `stdout` (the dump file, opened by
    /// the caller so the child never resolves a path: S-M4), or on
    /// `/dev/null` when `None`.
    fn run(&self, inv: &Invocation, stdout: Option<std::fs::File>) -> Result<(), String>;
}

/// The child's stdout: the given file, or nothing.
fn stdout_of(stdout: Option<std::fs::File>) -> std::process::Stdio {
    stdout.map_or_else(std::process::Stdio::null, std::process::Stdio::from)
}

/// "`pg_dump` failed: exit status: 1: <its stderr, trimmed>" (#15).
fn failure(program: &str, status: std::process::ExitStatus, stderr: &[u8]) -> String {
    let text = String::from_utf8_lossy(stderr);
    let text = text.trim();
    if text.is_empty() {
        format!("{program} failed: {status}")
    } else {
        let tail: String = text.chars().take(1000).collect();
        format!("{program} failed: {status}: {tail}")
    }
}

/// Spawns the program and waits; a non-zero exit is an error.
pub struct ProcessRunner;

impl Runner for ProcessRunner {
    fn run(&self, inv: &Invocation, stdout: Option<std::fs::File>) -> Result<(), String> {
        let out = std::process::Command::new(&inv.program)
            .args(&inv.args)
            .envs(inv.env.iter().map(|(k, v)| (k, v)))
            .stdout(stdout_of(stdout))
            .stderr(std::process::Stdio::piped())
            .output()
            .map_err(|e| format!("cannot run {}: {e}", inv.program))?;
        if out.status.success() {
            Ok(())
        } else {
            Err(failure(&inv.program, out.status, &out.stderr))
        }
    }
}

/// Spawns the program and waits at most `timeout`; past it the child is
/// killed and the run fails (a hung `pg_dump` must not hold the nightly
/// backup forever).
pub struct TimedProcessRunner {
    pub timeout: std::time::Duration,
}

impl Runner for TimedProcessRunner {
    fn run(&self, inv: &Invocation, stdout: Option<std::fs::File>) -> Result<(), String> {
        let mut child = std::process::Command::new(&inv.program)
            .args(&inv.args)
            .envs(inv.env.iter().map(|(k, v)| (k, v)))
            .stdout(stdout_of(stdout))
            .stderr(std::process::Stdio::piped())
            .spawn()
            .map_err(|e| format!("cannot run {}: {e}", inv.program))?;
        // Drained on a thread so a chatty child cannot fill the pipe.
        let stderr = child.stderr.take().map(|mut pipe| {
            std::thread::spawn(move || {
                let mut buf = Vec::new();
                let _ = std::io::Read::read_to_end(&mut pipe, &mut buf);
                buf
            })
        });
        let collect = move || stderr.and_then(|h| h.join().ok()).unwrap_or_default();
        let started = std::time::Instant::now();
        loop {
            match child.try_wait() {
                Ok(Some(status)) if status.success() => return Ok(()),
                Ok(Some(status)) => return Err(failure(&inv.program, status, &collect())),
                Ok(None) if started.elapsed() >= self.timeout => {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(format!(
                        "{} ran past {} s and was killed",
                        inv.program,
                        self.timeout.as_secs()
                    ));
                }
                Ok(None) => std::thread::sleep(std::time::Duration::from_millis(200)),
                Err(e) => return Err(format!("waiting for {}: {e}", inv.program)),
            }
        }
    }
}

/// Percent-decode a URL component (`+` stays `+`).
fn decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            let hex = std::str::from_utf8(&bytes[i + 1..i + 3]).unwrap_or("");
            if let Ok(b) = u8::from_str_radix(hex, 16) {
                out.push(b);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// `pg_dump -Fc -w` against `database_url`, the connection in the child's
/// environment only. The dump goes to stdout, which the caller points at
/// a file it opened itself (no `-f`: `pg_dump` running as root would
/// reopen the path, and follow a symlink planted there, S-M4). A regular
/// file on stdout is seekable, so the archive keeps its data offsets.
pub fn pg_dump_invocation(database_url: &str) -> Result<Invocation, String> {
    let url = url::Url::parse(database_url)
        .map_err(|_| "the configured database URL does not parse".to_string())?;
    if !matches!(url.scheme(), "postgres" | "postgresql") {
        return Err("the configured database URL is not postgres://".to_string());
    }
    let mut env: Vec<(String, String)> = Vec::new();
    let query: Vec<(String, String)> = url
        .query_pairs()
        .map(|(k, v)| (k.into_owned(), v.into_owned()))
        .collect();
    let param = |name: &str| {
        query
            .iter()
            .find(|(k, _)| k == name)
            .map(|(_, v)| v.clone())
    };
    let host = param("host").or_else(|| {
        url.host_str()
            .filter(|h| !h.is_empty())
            .map(|h| decode(h.trim_start_matches('[').trim_end_matches(']')))
    });
    if let Some(host) = host {
        env.push(("PGHOST".into(), host));
    }
    if let Some(port) = param("port").or_else(|| url.port().map(|p| p.to_string())) {
        env.push(("PGPORT".into(), port));
    }
    let user = param("user").unwrap_or_else(|| decode(url.username()));
    if !user.is_empty() {
        env.push(("PGUSER".into(), user));
    }
    let dbname = param("dbname").unwrap_or_else(|| decode(url.path().trim_start_matches('/')));
    if !dbname.is_empty() {
        env.push(("PGDATABASE".into(), dbname));
    }
    if let Some(pw) = param("password").or_else(|| url.password().map(decode)) {
        env.push(("PGPASSWORD".into(), pw));
    }
    if let Some(mode) = param("sslmode") {
        env.push(("PGSSLMODE".into(), mode));
    }
    Ok(Invocation {
        program: "pg_dump".to_string(),
        args: vec!["-Fc".to_string(), "-w".to_string()],
        env,
    })
}

/// `setu backup --out <file>`. Holds the self-backup lock (a scheduled
/// dump in flight makes this fail with "another backup is running", not
/// a 0-byte file) and writes to `<out>.partial`, renamed on success, so a
/// failed run never removes a file it did not write (#15).
pub fn backup(
    runner: &dyn Runner,
    database_url: &str,
    out: &Path,
    data_dir: &Path,
) -> Result<(), String> {
    use std::os::unix::fs::OpenOptionsExt as _;
    let mut partial_name = out.as_os_str().to_owned();
    partial_name.push(".partial");
    let partial = std::path::PathBuf::from(partial_name);
    let inv = pg_dump_invocation(database_url)?;
    let _lock = crate::self_backup::BackupLock::try_acquire(data_dir).map_err(|e| e.message)?;
    // Written beside `out` and renamed on success, so a failed run leaves
    // an existing `out` alone, and created 0600 like the nightly dump.
    // `create_new` refuses a symlink planted at the name, and `pg_dump`
    // writes to this handle, never to the path (S-M4).
    // The `remove_file` above and the `rename` below are still by path;
    // in a directory another user owns they only move or remove that
    // user's own entries (unlink and rename do not follow a symlink).
    let _ = std::fs::remove_file(&partial);
    let file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&partial)
        .map_err(|e| format!("cannot create {}: {e}", partial.display()))?;
    let result = runner.run(&inv, Some(file)).and_then(|()| {
        std::fs::rename(&partial, out).map_err(|e| format!("cannot move the dump into place: {e}"))
    });
    if result.is_err() {
        let _ = std::fs::remove_file(&partial);
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    #[derive(Default)]
    struct Recorder(Mutex<Vec<Invocation>>);

    impl Runner for Recorder {
        fn run(&self, inv: &Invocation, stdout: Option<std::fs::File>) -> Result<(), String> {
            assert!(stdout.is_some(), "the dump goes to an open file");
            self.0.lock().unwrap().push(inv.clone());
            Ok(())
        }
    }

    #[test]
    fn backup_passes_the_password_in_the_environment_never_argv() {
        let rec = Recorder::default();
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("setu.dump");
        backup(
            &rec,
            "postgres://setu:s%40cret-pw@db.internal:5433/setu?sslmode=require",
            &out,
            dir.path(),
        )
        .unwrap();
        let calls = rec.0.lock().unwrap();
        let inv = &calls[0];
        assert_eq!(inv.program, "pg_dump");
        assert_eq!(inv.args, ["-Fc".to_string(), "-w".into()]);
        assert!(
            inv.args
                .iter()
                .all(|a| !a.contains("cret-pw") && !a.contains("postgres://")),
            "argv leaks the URL or password: {:?}",
            inv.args
        );
        let env = |k: &str| {
            inv.env
                .iter()
                .find(|(key, _)| key == k)
                .map(|(_, v)| v.as_str())
        };
        assert_eq!(env("PGPASSWORD"), Some("s@cret-pw"));
        assert_eq!(env("PGHOST"), Some("db.internal"));
        assert_eq!(env("PGPORT"), Some("5433"));
        assert_eq!(env("PGUSER"), Some("setu"));
        assert_eq!(env("PGDATABASE"), Some("setu"));
        assert_eq!(env("PGSSLMODE"), Some("require"));
        assert!(!format!("{inv:?}").contains("cret-pw"), "Debug leaks");
    }

    struct Failing;

    impl Runner for Failing {
        fn run(&self, _inv: &Invocation, stdout: Option<std::fs::File>) -> Result<(), String> {
            // pg_dump writes part of its output before it fails.
            std::io::Write::write_all(&mut stdout.unwrap(), b"PGDMP").unwrap();
            Err("pg_dump failed: exit status: 1: boom".into())
        }
    }

    #[test]
    fn a_failed_backup_leaves_no_output_file() {
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("x.dump");
        let err = backup(&Failing, "postgres://u:p@h/db", &out, dir.path()).unwrap_err();
        assert!(err.contains("boom"), "{err}");
        assert!(!out.exists());
    }

    struct Silent;

    impl Runner for Silent {
        fn run(&self, _inv: &Invocation, _stdout: Option<std::fs::File>) -> Result<(), String> {
            Err("cannot run pg_dump".into())
        }
    }

    #[test]
    fn a_failed_backup_keeps_an_existing_output_file() {
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("x.dump");
        std::fs::write(&out, b"yesterday").unwrap();
        backup(&Silent, "postgres://u:p@h/db", &out, dir.path()).unwrap_err();
        assert_eq!(std::fs::read(&out).unwrap(), b"yesterday");
        assert!(!dir.path().join("x.dump.partial").exists());
    }

    #[test]
    fn a_backup_while_another_runs_is_refused_without_touching_the_file() {
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("x.dump");
        let _held = crate::self_backup::BackupLock::try_acquire(dir.path()).unwrap();
        let err = backup(
            &Recorder::default(),
            "postgres://u:p@h/db",
            &out,
            dir.path(),
        )
        .unwrap_err();
        assert_eq!(err, "another backup is running");
        assert!(!out.exists());
    }

    #[test]
    fn the_process_runner_reports_the_childs_stderr() {
        let inv = Invocation {
            program: "sh".into(),
            args: vec!["-c".into(), "echo 'no such table' >&2; exit 1".into()],
            env: vec![],
        };
        let e = ProcessRunner.run(&inv, None).unwrap_err();
        assert!(e.contains("no such table"), "{e}");
        let e = TimedProcessRunner {
            timeout: std::time::Duration::from_secs(5),
        }
        .run(&inv, None)
        .unwrap_err();
        assert!(e.contains("no such table"), "{e}");
    }

    #[test]
    fn socket_host_from_the_query() {
        let inv =
            pg_dump_invocation("postgresql:///setu?host=/var/run/postgresql&user=setu").unwrap();
        assert!(inv
            .env
            .contains(&("PGHOST".to_string(), "/var/run/postgresql".to_string())));
        assert!(inv
            .env
            .contains(&("PGUSER".to_string(), "setu".to_string())));
        assert!(!inv.env.iter().any(|(k, _)| k == "PGPASSWORD"));
        assert!(pg_dump_invocation("mysql://x@y/z").is_err());
    }

    #[test]
    fn setting_set_accepts_only_known_keys_with_typed_values() {
        assert_eq!(
            parse_setting("tls_internal", "true").unwrap(),
            (setu_db::TLS_INTERNAL, serde_json::json!(true))
        );
        assert_eq!(
            parse_setting("tls_internal", "false").unwrap(),
            (setu_db::TLS_INTERNAL, serde_json::json!(false))
        );
        assert!(parse_setting("tls_internal", "yes").is_err());
        assert!(parse_setting("setup_token_hash", "\"00\"").is_err());
        assert!(parse_setting("anything", "1").is_err());
    }

    #[test]
    fn operator_password_from_env_else_first_stdin_line() {
        let mut empty: &[u8] = b"";
        assert_eq!(
            read_operator_password(Some("from-env-1".into()), &mut empty).unwrap(),
            "from-env-1"
        );
        let mut stdin: &[u8] = b"from-stdin-1\nignored\n";
        assert_eq!(
            read_operator_password(None, &mut stdin).unwrap(),
            "from-stdin-1"
        );
        let mut nothing: &[u8] = b"";
        assert!(read_operator_password(None, &mut nothing).is_err());
    }
}
