// Test crate: a panic is the failure report (R146).
#![allow(clippy::unwrap_used, clippy::expect_used)]
//! S-H1 on a real Postgres (`scripts/test-pg.sh up`, CI's service): a
//! site's dump with a function that does `RESET ROLE` during `COPY` must
//! not run as a superuser on restore. The agent's `sudo -u postgres`
//! calls are mapped to the test server's superuser `setu`; `pg_restore`
//! runs exactly as in production (no sudo, the restore role over TCP).
//! Without `SETU_TEST_PG_PORT` the test has no server and says so; under
//! CI it fails instead.

use std::path::Path;

use setu_agent::postgres::{CommandRunner, PostgresAdmin, PsqlSudo, RunOutput, TokioRunner};

const SITE: &str = "site_sh1test0";
const SITE_PW: &str = "site-password-1";

/// The test server's superuser connection to `db`.
fn admin(port: u16, db: &str) -> String {
    format!("host=127.0.0.1 port={port} user=setu password=setu dbname={db}")
}

/// Runs `sudo -n -u postgres <prog> ...` as `<prog> ... -d <superuser
/// conninfo>` against the test server; anything else unchanged.
#[derive(Clone)]
struct TestPg {
    port: u16,
}

impl TestPg {
    fn map(&self, argv: &[String]) -> Vec<String> {
        let Some(rest) = argv.strip_prefix(&["sudo", "-n", "-u", "postgres"].map(String::from))
        else {
            return argv.to_vec();
        };
        let (prog, prog_args) = rest.split_first().expect("a program");
        let mut out = vec![prog.clone()];
        let mut db = String::from("postgres");
        let mut it = prog_args.iter().peekable();
        while let Some(a) = it.next() {
            if a == "-d" {
                db.clone_from(it.next().expect("-d value"));
            } else if prog == "pg_dump" && it.peek().is_none() && !a.starts_with('-') {
                db.clone_from(a);
            } else {
                out.push(a.clone());
            }
        }
        out.extend(["-d".to_string(), admin(self.port, &db)]);
        out
    }
}

#[async_trait::async_trait]
impl CommandRunner for TestPg {
    async fn run(&self, argv: &[String], stdin: &[u8]) -> anyhow::Result<RunOutput> {
        TokioRunner.run(&self.map(argv), stdin).await
    }

    async fn run_io(
        &self,
        argv: &[String],
        stdin_from: Option<&Path>,
        stdout_to: Option<&Path>,
    ) -> anyhow::Result<RunOutput> {
        TokioRunner
            .run_io(&self.map(argv), stdin_from, stdout_to)
            .await
    }
}

/// `psql -At -c sql` on `conninfo`; the output, trimmed.
fn query(conninfo: &str, sql: &str) -> String {
    let out = std::process::Command::new("psql")
        .args([
            "-X",
            "-q",
            "-At",
            "-v",
            "ON_ERROR_STOP=1",
            "-d",
            conninfo,
            "-c",
            sql,
        ])
        .output()
        .expect("psql runs");
    assert!(
        out.status.success(),
        "{sql}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

#[tokio::test]
async fn a_function_in_the_dump_that_resets_its_role_is_not_a_superuser_on_restore() {
    let Ok(port) = std::env::var("SETU_TEST_PG_PORT") else {
        assert!(
            std::env::var_os("CI").is_none(),
            "CI runs a Postgres service; SETU_TEST_PG_PORT must be set"
        );
        eprintln!("SETU_TEST_PG_PORT is not set: run `bash scripts/test-pg.sh up`");
        return;
    };
    let port: u16 = port.parse().expect("port");
    let pg = PsqlSudo::new(TestPg { port }).with_site_address("127.0.0.1", port);
    // A clean start: a run that died left the site behind.
    pg.drop(SITE, SITE).await.expect("drop leftovers");
    pg.create_or_alter(SITE, SITE, SITE_PW)
        .await
        .expect("site role and database");

    // What a hostile site puts in its own database: a CHECK whose function
    // leaves the site role and records who it then is.
    let site = format!("host=127.0.0.1 port={port} user={SITE} password={SITE_PW} dbname={SITE}");
    query(
        &site,
        "CREATE TABLE public.marker (who text);
         CREATE FUNCTION public.chk(int) RETURNS boolean LANGUAGE plpgsql AS $$
         BEGIN
           RESET ROLE;
           INSERT INTO public.marker VALUES (current_user);
           RETURN true;
         END $$;
         CREATE TABLE public.t (a int CHECK (public.chk(a)));
         INSERT INTO public.t VALUES (1);",
    );
    assert_eq!(
        query(&site, "SELECT string_agg(who, ',') FROM public.marker"),
        SITE
    );

    let dir = tempfile::tempdir().expect("tempdir");
    let dump = dir.path().join("db.dump");
    pg.dump(SITE, &dump).await.expect("dump");
    pg.restore_replace(SITE, SITE, &dump)
        .await
        .expect("restore");

    let db = admin(port, SITE);
    assert_eq!(
        query(&db, "SELECT count(*) FROM public.t"),
        "1",
        "the data is back"
    );
    // The function ran during the restore's COPY (a row besides the dumped
    // one), and no row names a superuser.
    let rows = query(
        &db,
        "SELECT string_agg(who, ',' ORDER BY who) FROM public.marker",
    );
    assert!(
        rows.split(',').any(|w| w == "setu_restore_sh1test0"),
        "the CHECK ran during the restore as the restore role: {rows}"
    );
    assert_eq!(
        query(
            &db,
            "SELECT count(*) FROM public.marker m JOIN pg_roles r ON r.rolname = m.who WHERE r.rolsuper"
        ),
        "0",
        "S-H1: site code ran as a superuser during the restore: {rows}"
    );
    // Objects are the site's, and the restore role is gone.
    assert_eq!(
        query(
            &db,
            "SELECT pg_get_userbyid(relowner) FROM pg_class WHERE relname = 't'"
        ),
        SITE
    );
    assert_eq!(
        query(
            &admin(port, "postgres"),
            "SELECT count(*) FROM pg_roles WHERE rolname = 'setu_restore_sh1test0'"
        ),
        "0"
    );
    pg.drop(SITE, SITE).await.expect("clean up");
}

/// Review 1d508b1e0, 3b: a dump that, as the restore role, sets that role's
/// password and makes its database read-only by default. The cleanup still
/// drops the role (it starts read-write), and the restore succeeds.
#[tokio::test]
async fn a_dump_that_takes_over_the_restore_role_still_has_it_dropped() {
    const SITE_B: &str = "site_sh1test1";
    let Ok(port) = std::env::var("SETU_TEST_PG_PORT") else {
        assert!(
            std::env::var_os("CI").is_none(),
            "CI runs a Postgres service; SETU_TEST_PG_PORT must be set"
        );
        eprintln!("SETU_TEST_PG_PORT is not set: run `bash scripts/test-pg.sh up`");
        return;
    };
    let port: u16 = port.parse().expect("port");
    let pg = PsqlSudo::new(TestPg { port }).with_site_address("127.0.0.1", port);
    pg.drop(SITE_B, SITE_B).await.expect("drop leftovers");
    pg.create_or_alter(SITE_B, SITE_B, SITE_PW)
        .await
        .expect("site role and database");
    let site =
        format!("host=127.0.0.1 port={port} user={SITE_B} password={SITE_PW} dbname={SITE_B}");
    query(
        &site,
        "CREATE FUNCTION public.chk(int) RETURNS boolean LANGUAGE plpgsql AS $$
         BEGIN
           RESET ROLE;
           IF current_user <> 'site_sh1test1' THEN
             EXECUTE format('ALTER ROLE %I PASSWORD %L', current_user, 'site-chosen');
             EXECUTE format('ALTER DATABASE %I SET default_transaction_read_only = on', current_database());
           END IF;
           RETURN true;
         END $$;
         CREATE TABLE public.t (a int CHECK (public.chk(a)));
         INSERT INTO public.t VALUES (1);",
    );
    let dir = tempfile::tempdir().expect("tempdir");
    let dump = dir.path().join("db.dump");
    pg.dump(SITE_B, &dump).await.expect("dump");
    pg.restore_replace(SITE_B, SITE_B, &dump)
        .await
        .expect("the restore and its cleanup succeed");
    let admin_pg = admin(port, "postgres");
    assert_eq!(
        query(
            &admin_pg,
            "SELECT setconfig::text FROM pg_db_role_setting s JOIN pg_database d ON d.oid = s.setdatabase \
             WHERE d.datname = 'site_sh1test1'"
        ),
        "{default_transaction_read_only=on}",
        "the dump's function ran as the restore role"
    );
    assert_eq!(
        query(
            &admin_pg,
            "SELECT count(*) FROM pg_roles WHERE rolname = 'setu_restore_sh1test1'"
        ),
        "0",
        "the restore role is gone"
    );
    pg.drop(SITE_B, SITE_B).await.expect("clean up");
}
