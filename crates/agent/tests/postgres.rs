// Test crate: a panic is the failure report (R146).
#![allow(clippy::unwrap_used, clippy::expect_used)]
//! `PsqlSudo` over a recording `FakeRunner` (plan Task 10c): exact argv,
//! password only on stdin, redacted errors, REVOKE, and the replacing
//! restore order.

use setu_agent::postgres::{superuser_conninfo, FakeRunner, PostgresAdmin, PsqlSudo, RunOutput};

const PSQL_BASE: [&str; 9] = [
    "sudo",
    "-n",
    "-u",
    "postgres",
    "psql",
    "-v",
    "ON_ERROR_STOP=1",
    "-X",
    "-q",
];

/// The superuser argv for a script in `db`: every timeout off in the
/// startup options (review 75d1ba4, 3).
fn psql_in(db: &str) -> Vec<String> {
    let mut v: Vec<String> = PSQL_BASE.iter().map(ToString::to_string).collect();
    v.extend(["-d".to_string(), superuser_conninfo(db, true)]);
    v
}

/// [`psql_in`] for the `postgres` database.
fn psql() -> Vec<String> {
    psql_in("postgres")
}
const PW: &str = "Zx9secretPw42";

/// A `PsqlSudo` that knows its server is 18, so no version query is among
/// the counted calls (the version read has its own tests).
fn known(runner: FakeRunner) -> PsqlSudo<FakeRunner> {
    PsqlSudo::new(runner).with_server_version(180_000)
}

fn argv(call: &(Vec<String>, Vec<u8>)) -> Vec<String> {
    call.0.clone()
}

fn stdin(call: &(Vec<String>, Vec<u8>)) -> String {
    String::from_utf8(call.1.clone()).expect("utf8 stdin")
}

/// Every superuser script starts with this (review b6a23a6, 1; review
/// 363518fa6: the role and timeouts a site set on its database are reset).
const PIN: &str = setu_agent::postgres::SUPERUSER_PREAMBLE;

#[test]
fn the_preamble_pins_the_path_and_resets_role_and_timeouts() {
    assert_eq!(
        PIN,
        "SET search_path = pg_catalog, pg_temp;\n\
         SET ROLE NONE;\n\
         SET statement_timeout = 0;\n\
         SET lock_timeout = 0;\n"
    );
}

/// A success with no output.
fn ok() -> RunOutput {
    RunOutput {
        success: true,
        ..RunOutput::default()
    }
}

/// The lock step's reply when the restore role exists.
fn present() -> RunOutput {
    RunOutput {
        success: true,
        stdout: b"setu-restore-role-present\n".to_vec(),
        stderr: Vec::new(),
    }
}

#[tokio::test]
async fn create_or_alter_sends_password_on_stdin_only() {
    let runner = FakeRunner::new();
    let pg = known(runner.clone());
    pg.create_or_alter("site_abcd1234", "site_abcd1234", PW)
        .await
        .expect("create_or_alter");
    let calls = runner.calls();
    assert_eq!(calls.len(), 1);
    assert_eq!(argv(&calls[0]), psql(), "argv is exact");
    assert!(
        calls.iter().all(|c| c.0.iter().all(|a| !a.contains(PW))),
        "password on argv"
    );
    let input = stdin(&calls[0]);
    assert!(
        input.starts_with(&format!("{PIN}\\set pw '{PW}'\n")),
        "stdin begins with \\set pw: {}",
        input.lines().next().unwrap_or_default().len()
    );
    assert_eq!(input.matches(PW).count(), 1, "password appears once");
    for needle in [
        "CREATE ROLE %I LOGIN",
        "ALTER ROLE \"site_abcd1234\" WITH LOGIN PASSWORD :'pw';",
        "CREATE DATABASE %I OWNER %I",
    ] {
        assert!(input.contains(needle), "stdin lacks {needle}");
    }
    // Quotes are escaped defensively; control characters are refused.
    pg.create_or_alter("site_abcd1234", "site_abcd1234", "a'b\\c")
        .await
        .expect("quoted");
    assert!(stdin(&runner.calls()[1]).starts_with(&format!("{PIN}\\set pw 'a''b\\\\c'\n")));
    pg.create_or_alter("site_abcd1234", "site_abcd1234", "a\nb")
        .await
        .expect_err("newline refused");
    pg.create_or_alter("site_x; DROP", "r", "pw")
        .await
        .expect_err("bad identifier refused");
    assert_eq!(runner.calls().len(), 2, "refused before running anything");
}

/// The version query `PsqlSudo` sends before its first superuser script.
fn version_query() -> Vec<String> {
    [
        "sudo",
        "-n",
        "-u",
        "postgres",
        "psql",
        "-v",
        "ON_ERROR_STOP=1",
        "-X",
        "-q",
        "-At",
        "-c",
        "SHOW server_version_num",
        "-d",
        "dbname='postgres' options='-c statement_timeout=0 -c lock_timeout=0 -c idle_session_timeout=0 \
         -c idle_in_transaction_session_timeout=0'",
    ]
    .map(String::from)
    .to_vec()
}

fn version(num: &str) -> RunOutput {
    RunOutput {
        success: true,
        stdout: format!("{num}\n").into_bytes(),
        stderr: Vec::new(),
    }
}

/// Review 0642593, 1: the version is read once, never inferred from an
/// error (the server translates those). Below 170000 no superuser script
/// sends `transaction_timeout`; the query is not repeated for a clone.
#[tokio::test]
async fn a_server_before_17_never_gets_transaction_timeout() {
    let runner = FakeRunner::new();
    runner.push(version("160010"));
    let pg = PsqlSudo::new(runner.clone());
    pg.drop("site_abcd1234", "site_abcd1234")
        .await
        .expect("dropped");
    pg.clone().list_databases().await.expect("listed");
    let calls = runner.calls();
    assert_eq!(calls.len(), 3, "one version query, then one call each");
    assert_eq!(argv(&calls[0]), version_query());
    for call in &calls[1..] {
        assert!(
            !call.0.iter().any(|a| a.contains("transaction_timeout")),
            "{:?}",
            call.0
        );
    }
    assert_eq!(
        calls[1].0.last().map(String::as_str),
        Some("dbname='postgres' options='-c statement_timeout=0 -c lock_timeout=0 -c idle_session_timeout=0 \
         -c idle_in_transaction_session_timeout=0'")
    );
}

#[tokio::test]
async fn a_server_from_17_gets_transaction_timeout_off_at_startup() {
    let runner = FakeRunner::new();
    runner.push(version("180001"));
    let pg = PsqlSudo::new(runner.clone());
    pg.drop("site_abcd1234", "site_abcd1234")
        .await
        .expect("dropped");
    pg.list_databases().await.expect("listed");
    let calls = runner.calls();
    assert_eq!(calls.len(), 3, "the version is asked once");
    assert_eq!(argv(&calls[0]), version_query());
    assert_eq!(argv(&calls[1]), psql());
    assert_eq!(
        calls[2].0.last(),
        Some(&superuser_conninfo("postgres", true))
    );
}

/// A failed or unreadable version read fails the call: nothing is guessed
/// and no script runs; the next call asks again.
#[tokio::test]
async fn an_unreadable_server_version_fails_the_call() {
    let runner = FakeRunner::new();
    runner.push(RunOutput {
        success: false,
        stdout: Vec::new(),
        stderr: b"psql: error: FATAL:  Verbindung abgelehnt\n".to_vec(),
    });
    runner.push(version("sechzehn"));
    let pg = PsqlSudo::new(runner.clone());
    let err = pg
        .drop("site_abcd1234", "site_abcd1234")
        .await
        .expect_err("no version");
    assert!(err.to_string().contains("Verbindung abgelehnt"), "{err}");
    let err = pg.list_databases().await.expect_err("not a number");
    assert!(err.to_string().contains("\"sechzehn\""), "{err}");
    let calls = runner.calls();
    assert_eq!(calls.len(), 2, "no script ran");
    assert!(calls.iter().all(|c| argv(c) == version_query()));
}

#[test]
fn the_conninfo_turns_every_timeout_off_and_quotes_the_name() {
    assert_eq!(
        superuser_conninfo("site_abcd1234", true),
        "dbname='site_abcd1234' options='-c statement_timeout=0 -c lock_timeout=0 -c idle_session_timeout=0 \
         -c idle_in_transaction_session_timeout=0 -c transaction_timeout=0'"
    );
    assert_eq!(
        superuser_conninfo("a'b\\c", false),
        "dbname='a\\'b\\\\c' options='-c statement_timeout=0 -c lock_timeout=0 -c idle_session_timeout=0 \
         -c idle_in_transaction_session_timeout=0'"
    );
}

#[tokio::test]
async fn psql_errors_are_redacted() {
    let runner = FakeRunner::new();
    runner.push(RunOutput {
        success: false,
        stdout: Vec::new(),
        stderr: format!("psql:<stdin>:3: ERROR:  syntax error at or near \"{PW}\"\nmore {PW}\n")
            .into_bytes(),
    });
    let pg = known(runner.clone());
    let err = pg
        .create_or_alter("site_abcd1234", "site_abcd1234", PW)
        .await
        .expect_err("psql failed");
    let msg = format!("{err:#}");
    assert!(!msg.contains(PW), "password leaked in error");
    assert!(msg.contains("***"), "redaction marker missing: {msg}");
    assert!(!msg.contains('\n'), "one line only");
}

#[tokio::test]
async fn restore_replace_drops_with_force_then_restores() {
    let runner = FakeRunner::new();
    let pg = known(runner.clone());
    let dir = tempfile::tempdir().expect("tempdir");
    let input = dir.path().join("in.dump");
    std::fs::write(&input, b"PGDMP-bytes").expect("write dump");
    for _ in 0..3 {
        runner.push(ok());
    }
    runner.push(present());
    pg.restore_replace("site_abcd1234", "site_abcd1234", &input)
        .await
        .expect("restore_replace");
    let calls = runner.calls();
    assert_eq!(
        calls.len(),
        5,
        "drop, create, pg_restore, lock the restore role, drop it"
    );
    assert_eq!(argv(&calls[0]), psql());
    assert!(
        stdin(&calls[0]).contains("DROP DATABASE IF EXISTS \"site_abcd1234\" WITH (FORCE);"),
        "first the database is dropped with force"
    );
    assert_eq!(argv(&calls[1]), psql());
    let create = stdin(&calls[1]);
    assert!(create.contains("CREATE DATABASE %I OWNER %I"));
    assert!(create.contains("REVOKE CONNECT ON DATABASE \"site_abcd1234\" FROM PUBLIC;"));
    assert!(
        !create.contains("ALTER ROLE \"site_abcd1234\""),
        "restore keeps the site role's password"
    );
    // S-H1: a login role for this restore, a member of the site role and
    // nothing more, with a fresh password passed as a psql variable.
    // Made if absent: a leftover role that cannot be dropped does not stop
    // the restore; it is reset to exactly these attributes.
    assert!(create.contains("SELECT format('CREATE ROLE %I', 'setu_restore_abcd1234')"));
    assert!(!create.contains("DROP ROLE"));
    assert!(create.contains(
        "ALTER ROLE \"setu_restore_abcd1234\" LOGIN NOSUPERUSER NOCREATEDB NOCREATEROLE NOREPLICATION NOBYPASSRLS CONNECTION LIMIT 1 PASSWORD :'pw';"
    ));
    assert!(create.contains("GRANT \"site_abcd1234\" TO \"setu_restore_abcd1234\";"));
    assert!(create.starts_with(PIN), "the search_path pin comes first");
    let pw_line = create[PIN.len()..]
        .lines()
        .next()
        .expect("the line after the preamble");
    let password = pw_line
        .strip_prefix("\\set pw '")
        .and_then(|l| l.strip_suffix('\''))
        .expect("\\set pw first");
    assert_eq!(password.len(), 48, "24 random bytes, hex");

    // pg_restore runs as the agent (no sudo, so never in a superuser
    // session), logged in over TCP as the restore role.
    let restore = argv(&calls[2]);
    let passfile = dir.path().join(".restore.pgpass");
    let conninfo = format!(
        "host=127.0.0.1 port=5432 dbname=site_abcd1234 user=setu_restore_abcd1234 passfile='{}'",
        passfile.display()
    );
    assert_eq!(
        restore,
        vec![
            "pg_restore",
            "--no-owner",
            "--no-privileges",
            "--role=site_abcd1234",
            "-d",
            conninfo.as_str(),
        ]
    );
    assert!(
        restore.iter().all(|a| !a.contains(password)),
        "the password is never in argv"
    );
    assert_eq!(
        calls[2].1, b"PGDMP-bytes",
        "the dump goes to pg_restore on stdin"
    );
    assert!(!passfile.exists(), "the password file is removed");

    assert_lock_then_cleanup(&calls);

    // dump: pg_dump -Fc to stdout, captured.
    runner.push(RunOutput {
        success: true,
        stdout: b"PGDMP-out".to_vec(),
        stderr: Vec::new(),
    });
    let out = dir.path().join("out.dump");
    let size = pg.dump("site_abcd1234", &out).await.expect("dump");
    assert_eq!(size, 9);
    assert_eq!(std::fs::read(&out).expect("dump file"), b"PGDMP-out");
    assert_eq!(
        argv(&runner.calls()[5]),
        vec![
            "sudo",
            "-n",
            "-u",
            "postgres",
            "pg_dump",
            "-Fc",
            "site_abcd1234"
        ]
    );
}

/// Calls 3 and 4 of a restore: the lock from `postgres`, then the drop in
/// the site database.
fn assert_lock_then_cleanup(calls: &[(Vec<String>, Vec<u8>)]) {
    // Then the role is locked (whatever the dump set its password to),
    // from the postgres database...
    assert_eq!(argv(&calls[3]), psql());
    let lock = stdin(&calls[3]);
    assert!(lock.starts_with(PIN), "{lock}");
    assert!(lock.contains("ALTER ROLE %I NOLOGIN PASSWORD NULL"));
    assert!(
        lock.contains("count(pg_terminate_backend(pid)) FROM pg_stat_activity WHERE usename = 'setu_restore_abcd1234'"),
        "a session the site opened as the restore role ends: {lock}"
    );
    // ...and goes, from inside the site database, read-write even if the
    // dump made the database read-only by default, with utility statements
    // only: nothing there is looked up by name in a schema the site owns.
    assert_eq!(argv(&calls[4]), psql_in("site_abcd1234"));
    let cleanup = stdin(&calls[4]);
    assert_eq!(
        cleanup,
        format!(
            "{PIN}SET default_transaction_read_only = off;\n\
             REASSIGN OWNED BY \"setu_restore_abcd1234\" TO \"site_abcd1234\";\n\
             DROP OWNED BY \"setu_restore_abcd1234\";\n\
             DROP ROLE \"setu_restore_abcd1234\";\n"
        )
    );
}

/// A failed `pg_restore` still drops the restore role and the password
/// file, and reports the restore's error.
#[tokio::test]
async fn a_failed_restore_still_drops_the_restore_role() {
    let runner = FakeRunner::new();
    let pg = known(runner.clone()).with_site_address("127.0.0.1", 55440);
    let dir = tempfile::tempdir().expect("tempdir");
    let input = dir.path().join("in.dump");
    std::fs::write(&input, b"PGDMP-bytes").expect("write dump");
    runner.push(RunOutput {
        success: true,
        ..RunOutput::default()
    });
    runner.push(RunOutput {
        success: true,
        ..RunOutput::default()
    });
    runner.push(RunOutput {
        success: false,
        stdout: Vec::new(),
        stderr: b"pg_restore: error: could not execute query\n".to_vec(),
    });
    runner.push(present());
    let err = pg
        .restore_replace("site_abcd1234", "site_abcd1234", &input)
        .await
        .expect_err("restore fails");
    assert!(
        err.to_string()
            .contains("pg_restore failed: pg_restore: error"),
        "{err}"
    );
    let calls = runner.calls();
    assert_eq!(calls.len(), 5);
    assert!(argv(&calls[2]).iter().any(|a| a.contains("port=55440")));
    assert!(stdin(&calls[3]).contains("NOLOGIN PASSWORD NULL"));
    assert!(stdin(&calls[4]).contains("DROP ROLE \"setu_restore_abcd1234\";"));
    assert!(!dir.path().join(".restore.pgpass").exists());
}

/// A failure while making the database and the role (not one transaction)
/// still runs the cleanup, and reports the first error.
#[tokio::test]
async fn a_failed_setup_still_cleans_up_the_restore_role() {
    let runner = FakeRunner::new();
    let pg = known(runner.clone());
    let dir = tempfile::tempdir().expect("tempdir");
    let input = dir.path().join("in.dump");
    std::fs::write(&input, b"PGDMP-bytes").expect("write dump");
    runner.push(RunOutput {
        success: true,
        ..RunOutput::default()
    });
    runner.push(RunOutput {
        success: false,
        stdout: Vec::new(),
        stderr: b"ERROR:  permission denied to grant role\n".to_vec(),
    });
    runner.push(present());
    let err = pg
        .restore_replace("site_abcd1234", "site_abcd1234", &input)
        .await
        .expect_err("setup fails");
    assert!(
        err.to_string().contains("permission denied to grant role"),
        "{err}"
    );
    let calls = runner.calls();
    assert_eq!(calls.len(), 4, "no pg_restore; lock, then drop");
    assert!(stdin(&calls[2]).contains("NOLOGIN PASSWORD NULL"));
    assert!(stdin(&calls[3]).contains("DROP ROLE \"setu_restore_abcd1234\";"));
    assert!(!dir.path().join(".restore.pgpass").exists());
}

/// When the drop in the site database fails (the database is gone, say),
/// the role is dropped from the postgres database instead.
#[tokio::test]
async fn a_failed_drop_in_the_site_database_falls_back_to_the_postgres_database() {
    let runner = FakeRunner::new();
    let pg = known(runner.clone());
    let dir = tempfile::tempdir().expect("tempdir");
    let input = dir.path().join("in.dump");
    std::fs::write(&input, b"PGDMP-bytes").expect("write dump");
    for _ in 0..3 {
        runner.push(ok());
    }
    runner.push(present());
    runner.push(RunOutput {
        success: false,
        stdout: Vec::new(),
        stderr: b"FATAL:  database \"site_abcd1234\" does not exist\n".to_vec(),
    });
    pg.restore_replace("site_abcd1234", "site_abcd1234", &input)
        .await
        .expect("the fallback drop succeeded");
    let calls = runner.calls();
    assert_eq!(calls.len(), 6);
    assert_eq!(argv(&calls[5]), psql());
    assert_eq!(
        stdin(&calls[5]),
        format!("{PIN}DROP ROLE IF EXISTS \"setu_restore_abcd1234\";\n")
    );
}

/// A restore role the lock step does not find (the run failed before
/// making it) is not looked for in the site database at all.
#[tokio::test]
async fn an_absent_restore_role_is_not_dropped_in_the_site_database() {
    let runner = FakeRunner::new();
    let pg = known(runner.clone());
    let dir = tempfile::tempdir().expect("tempdir");
    let input = dir.path().join("in.dump");
    std::fs::write(&input, b"PGDMP-bytes").expect("write dump");
    pg.restore_replace("site_abcd1234", "site_abcd1234", &input)
        .await
        .expect("restore_replace");
    let calls = runner.calls();
    assert_eq!(calls.len(), 4, "drop, create, pg_restore, lock; no drop");
    assert!(stdin(&calls[3]).contains("NOLOGIN PASSWORD NULL"));
}

/// When the lock step itself fails, whether the role exists is unknown:
/// the drop in the site database still runs.
#[tokio::test]
async fn a_failed_lock_still_drops_in_the_site_database() {
    let runner = FakeRunner::new();
    let pg = known(runner.clone());
    let dir = tempfile::tempdir().expect("tempdir");
    let input = dir.path().join("in.dump");
    std::fs::write(&input, b"PGDMP-bytes").expect("write dump");
    for _ in 0..3 {
        runner.push(ok());
    }
    runner.push(RunOutput {
        success: false,
        stdout: Vec::new(),
        stderr: b"ERROR:  canceling statement due to lock timeout\n".to_vec(),
    });
    pg.restore_replace("site_abcd1234", "site_abcd1234", &input)
        .await
        .expect("the drop in the site database succeeded");
    let calls = runner.calls();
    assert_eq!(calls.len(), 5);
    assert!(stdin(&calls[4]).contains("DROP ROLE \"setu_restore_abcd1234\";"));
}

/// The database list (run as the superuser in `postgres`, where on
/// Postgres 14 and below any role can create objects in `public`) pins
/// `search_path` too.
#[tokio::test]
async fn list_databases_pins_the_search_path() {
    let runner = FakeRunner::new();
    let pg = known(runner.clone());
    pg.list_databases().await.expect("list");
    let calls = runner.calls();
    let args = &calls[0].0;
    let at = args.iter().position(|a| a == "-c").expect("-c");
    let sql = &args[at + 1];
    assert_eq!(
        args.last(),
        Some(&superuser_conninfo("postgres", true)),
        "timeouts off from the start"
    );
    assert!(
        sql.starts_with("SET search_path = pg_catalog, pg_temp;"),
        "{sql}"
    );
}

#[tokio::test]
async fn revoke_public_connect_is_issued() {
    let runner = FakeRunner::new();
    let pg = known(runner.clone());
    pg.create_or_alter("site_abcd1234", "site_abcd1234", PW)
        .await
        .expect("create_or_alter");
    let input = stdin(&runner.calls()[0]);
    let create = input.find("CREATE DATABASE").expect("create database");
    let revoke = input
        .find("REVOKE CONNECT ON DATABASE \"site_abcd1234\" FROM PUBLIC;")
        .expect("revoke issued");
    assert!(revoke > create, "revoke follows the create");

    pg.drop("site_abcd1234", "site_abcd1234")
        .await
        .expect("drop");
    let input = stdin(&runner.calls()[1]);
    assert!(input.contains("DROP DATABASE IF EXISTS \"site_abcd1234\" WITH (FORCE);"));
    assert!(input.contains("DROP ROLE IF EXISTS \"site_abcd1234\";"));
    assert!(
        input.contains("DROP ROLE IF EXISTS \"setu_restore_abcd1234\";"),
        "a site's removal also drops a restore role a failed restore left"
    );
}

/// Every database and role name is `site_<short>` (`^site_[a-z0-9]{8}$`):
/// anything else — `postgres`, `template1`, another app's database — is
/// refused before psql runs (M11).
#[tokio::test]
async fn postgres_refuses_non_site_identifiers() {
    let runner = FakeRunner::new();
    let pg = known(runner.clone());
    let dir = tempfile::tempdir().expect("tempdir");
    let file = dir.path().join("x.dump");
    std::fs::write(&file, b"PGDMP").expect("write");
    for bad in [
        "postgres",
        "template1",
        "site_ABCD1234",
        "site_abcd123",
        "site_abcd12345",
        "vyasa",
        "site_abcd_234",
    ] {
        pg.create_or_alter(bad, "site_abcd1234", PW)
            .await
            .expect_err(bad);
        pg.create_or_alter("site_abcd1234", bad, PW)
            .await
            .expect_err(bad);
        pg.drop(bad, "site_abcd1234").await.expect_err(bad);
        pg.drop("site_abcd1234", bad).await.expect_err(bad);
        pg.dump(bad, &file).await.expect_err(bad);
        pg.restore_replace(bad, "site_abcd1234", &file)
            .await
            .expect_err(bad);
        pg.restore_replace("site_abcd1234", bad, &file)
            .await
            .expect_err(bad);
    }
    assert!(runner.calls().is_empty(), "nothing reached psql");
}
