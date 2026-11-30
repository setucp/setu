// Test crate: a panic is the failure report (R146).
#![allow(clippy::unwrap_used, clippy::expect_used)]
//! `PsqlSudo` over a recording `FakeRunner` (plan Task 10c): exact argv,
//! password only on stdin, redacted errors, REVOKE, and the replacing
//! restore order.

use setu_agent::postgres::{FakeRunner, PostgresAdmin, PsqlSudo, RunOutput};

const PSQL: [&str; 9] = [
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
const PW: &str = "Zx9secretPw42";

fn argv(call: &(Vec<String>, Vec<u8>)) -> Vec<&str> {
    call.0.iter().map(String::as_str).collect()
}

fn stdin(call: &(Vec<String>, Vec<u8>)) -> String {
    String::from_utf8(call.1.clone()).expect("utf8 stdin")
}

#[tokio::test]
async fn create_or_alter_sends_password_on_stdin_only() {
    let runner = FakeRunner::new();
    let pg = PsqlSudo::new(runner.clone());
    pg.create_or_alter("site_abcd1234", "site_abcd1234", PW)
        .await
        .expect("create_or_alter");
    let calls = runner.calls();
    assert_eq!(calls.len(), 1);
    assert_eq!(argv(&calls[0]), PSQL.to_vec(), "argv is exact");
    assert!(
        calls.iter().all(|c| c.0.iter().all(|a| !a.contains(PW))),
        "password on argv"
    );
    let input = stdin(&calls[0]);
    assert!(
        input.starts_with(&format!("\\set pw '{PW}'\n")),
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
    assert!(stdin(&runner.calls()[1]).starts_with("\\set pw 'a''b\\\\c'\n"));
    pg.create_or_alter("site_abcd1234", "site_abcd1234", "a\nb")
        .await
        .expect_err("newline refused");
    pg.create_or_alter("site_x; DROP", "r", "pw")
        .await
        .expect_err("bad identifier refused");
    assert_eq!(runner.calls().len(), 2, "refused before running anything");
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
    let pg = PsqlSudo::new(runner.clone());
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
    let pg = PsqlSudo::new(runner.clone());
    let dir = tempfile::tempdir().expect("tempdir");
    let input = dir.path().join("in.dump");
    std::fs::write(&input, b"PGDMP-bytes").expect("write dump");
    pg.restore_replace("site_abcd1234", "site_abcd1234", &input)
        .await
        .expect("restore_replace");
    let calls = runner.calls();
    assert_eq!(
        calls.len(),
        4,
        "drop, create, pg_restore, drop the restore role"
    );
    assert_eq!(argv(&calls[0]), PSQL.to_vec());
    assert!(
        stdin(&calls[0]).contains("DROP DATABASE IF EXISTS \"site_abcd1234\" WITH (FORCE);"),
        "first the database is dropped with force"
    );
    assert_eq!(argv(&calls[1]), PSQL.to_vec());
    let create = stdin(&calls[1]);
    assert!(create.contains("CREATE DATABASE %I OWNER %I"));
    assert!(create.contains("REVOKE CONNECT ON DATABASE \"site_abcd1234\" FROM PUBLIC;"));
    assert!(
        !create.contains("ALTER ROLE \"site_abcd1234\""),
        "restore keeps the site role's password"
    );
    // S-H1: a login role for this restore, a member of the site role and
    // nothing more, with a fresh password passed as a psql variable.
    assert!(create.contains("DROP ROLE IF EXISTS \"setu_restore_abcd1234\";"));
    assert!(create.contains(
        "CREATE ROLE \"setu_restore_abcd1234\" LOGIN NOSUPERUSER NOCREATEDB NOCREATEROLE NOREPLICATION NOBYPASSRLS CONNECTION LIMIT 2 PASSWORD :'pw';"
    ));
    assert!(create.contains("GRANT \"site_abcd1234\" TO \"setu_restore_abcd1234\";"));
    let pw_line = create.lines().next().expect("first line");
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
        "host=127.0.0.1 port=5432 dbname=site_abcd1234 user=setu_restore_abcd1234 passfile={}",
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

    // Then the role goes, from inside the site database.
    let mut in_db = PSQL.to_vec();
    in_db.extend(["-d", "site_abcd1234"]);
    assert_eq!(argv(&calls[3]), in_db);
    assert_eq!(
        stdin(&calls[3]),
        "REASSIGN OWNED BY \"setu_restore_abcd1234\" TO \"site_abcd1234\";\n\
         DROP OWNED BY \"setu_restore_abcd1234\";\n\
         DROP ROLE \"setu_restore_abcd1234\";\n"
    );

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
        argv(&runner.calls()[4]),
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

/// A failed `pg_restore` still drops the restore role and the password
/// file, and reports the restore's error.
#[tokio::test]
async fn a_failed_restore_still_drops_the_restore_role() {
    let runner = FakeRunner::new();
    let pg = PsqlSudo::new(runner.clone()).with_site_address("127.0.0.1", 55440);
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
    assert_eq!(calls.len(), 4);
    assert!(argv(&calls[2]).iter().any(|a| a.contains("port=55440")));
    assert!(stdin(&calls[3]).contains("DROP ROLE \"setu_restore_abcd1234\";"));
    assert!(!dir.path().join(".restore.pgpass").exists());
}

#[tokio::test]
async fn revoke_public_connect_is_issued() {
    let runner = FakeRunner::new();
    let pg = PsqlSudo::new(runner.clone());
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
}

/// Every database and role name is `site_<short>` (`^site_[a-z0-9]{8}$`):
/// anything else — `postgres`, `template1`, another app's database — is
/// refused before psql runs (M11).
#[tokio::test]
async fn postgres_refuses_non_site_identifiers() {
    let runner = FakeRunner::new();
    let pg = PsqlSudo::new(runner.clone());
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
