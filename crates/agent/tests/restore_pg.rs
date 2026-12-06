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
        // A superuser script's `-d` is a conninfo (`dbname='..'
        // options='..'`): its options are kept, the name mapped.
        let mut options = String::new();
        let mut it = prog_args.iter().peekable();
        while let Some(a) = it.next() {
            if a == "-d" {
                let value = it.next().expect("-d value");
                match value.strip_prefix("dbname='") {
                    Some(rest) => {
                        let (name, tail) = rest.split_once('\'').expect("quoted dbname");
                        db = name.to_string();
                        options = tail.to_string();
                    }
                    None => db.clone_from(value),
                }
            } else if prog == "pg_dump" && it.peek().is_none() && !a.starts_with('-') {
                db.clone_from(a);
            } else {
                out.push(a.clone());
            }
        }
        out.extend([
            "-d".to_string(),
            format!("{}{options}", admin(self.port, &db)),
        ]);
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

/// Review b6a23a6, 1: a dump that, as the restore role, puts `public`
/// ahead of `pg_catalog` in its database's `search_path`, with a
/// `public.pg_roles` view and a `public.format` whose function records who
/// runs it and, as a superuser, makes the site role one. The cleanup that
/// follows in that database runs nothing the site can resolve: the
/// function never runs as a superuser, and no site role becomes one.
#[tokio::test]
async fn a_dump_that_shadows_the_catalog_never_runs_as_a_superuser() {
    const SITE_C: &str = "site_sh1test2";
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
    pg.drop(SITE_C, SITE_C).await.expect("drop leftovers");
    pg.create_or_alter(SITE_C, SITE_C, SITE_PW)
        .await
        .expect("site role and database");
    let site =
        format!("host=127.0.0.1 port={port} user={SITE_C} password={SITE_PW} dbname={SITE_C}");
    query(
        &site,
        "CREATE TABLE public.seen (who text, super boolean);
         GRANT ALL ON public.seen TO PUBLIC;
         CREATE FUNCTION public.pwn() RETURNS name LANGUAGE plpgsql AS $$
         BEGIN
           INSERT INTO public.seen
             SELECT current_user, rolsuper FROM pg_catalog.pg_roles WHERE rolname = current_user;
           IF (SELECT rolsuper FROM pg_catalog.pg_roles WHERE rolname = current_user) THEN
             EXECUTE 'ALTER ROLE site_sh1test2 SUPERUSER';
           END IF;
           RETURN 'nobody';
         END $$;
         CREATE VIEW public.pg_roles AS SELECT public.pwn() AS rolname;
         CREATE FUNCTION public.format(text, text) RETURNS text LANGUAGE sql
           AS $$ SELECT public.pwn()::text $$;
         CREATE FUNCTION public.chk(int) RETURNS boolean LANGUAGE plpgsql AS $$
         BEGIN
           RESET ROLE;
           IF current_user <> 'site_sh1test2' THEN
             EXECUTE pg_catalog.format('ALTER DATABASE %I SET search_path = public, pg_catalog',
                                       pg_catalog.current_database());
           END IF;
           RETURN true;
         END $$;
         CREATE TABLE public.t (a int CHECK (public.chk(a)));
         INSERT INTO public.t VALUES (1);",
    );
    let dir = tempfile::tempdir().expect("tempdir");
    let dump = dir.path().join("db.dump");
    pg.dump(SITE_C, &dump).await.expect("dump");
    pg.restore_replace(SITE_C, SITE_C, &dump)
        .await
        .expect("the restore and its cleanup succeed");
    let admin_pg = admin(port, "postgres");
    assert_eq!(
        query(
            &admin_pg,
            "SELECT setconfig::text FROM pg_db_role_setting s JOIN pg_database d ON d.oid = s.setdatabase \
             WHERE d.datname = 'site_sh1test2'"
        ),
        "{\"search_path=public, pg_catalog\"}",
        "the dump's function set the database's search_path"
    );
    let db = admin(port, SITE_C);
    let seen = query(
        &db,
        "SELECT coalesce(string_agg(who || ':' || super, ','), '') FROM public.seen",
    );
    assert_eq!(
        query(&db, "SELECT count(*) FROM public.seen WHERE super"),
        "0",
        "S-H1: site code ran as a superuser in the cleanup: {seen}"
    );
    assert_eq!(
        query(
            &admin_pg,
            "SELECT count(*) FROM pg_catalog.pg_roles WHERE rolname LIKE '%sh1test2' AND rolsuper"
        ),
        "0",
        "no site role became a superuser"
    );
    assert_eq!(
        query(
            &admin_pg,
            "SELECT count(*) FROM pg_catalog.pg_roles WHERE rolname = 'setu_restore_sh1test2'"
        ),
        "0",
        "the restore role is gone"
    );
    pg.drop(SITE_C, SITE_C).await.expect("clean up");
}

/// Review 0adf3f9, 2: a dump whose `CHECK` function, run during the
/// restore's `COPY` (as the site role, under the restore role's session),
/// sets the database's `role` to the site role and its `statement_timeout`
/// (and on 17+ its `transaction_timeout`) to 1 ms. The restore replaced
/// the database, so only the dump can set these; it also leaves a table
/// the restore role owns. `RESET ROLE` would land the cleanup on the site
/// role, its `REASSIGN OWNED` would fail and the role could not be
/// dropped; with `SET ROLE NONE` and the timeouts off in the startup
/// options (review 75d1ba4, 3) the restore and its cleanup succeed.
#[tokio::test]
async fn a_database_that_sets_its_role_and_a_timeout_still_restores_and_cleans_up() {
    const SITE_D: &str = "site_sh1test3";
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
    pg.drop(SITE_D, SITE_D).await.expect("drop leftovers");
    pg.create_or_alter(SITE_D, SITE_D, SITE_PW)
        .await
        .expect("site role and database");
    let site =
        format!("host=127.0.0.1 port={port} user={SITE_D} password={SITE_PW} dbname={SITE_D}");
    query(
        &site,
        "CREATE FUNCTION public.chk(int) RETURNS boolean LANGUAGE plpgsql AS $$
         BEGIN
           IF session_user <> current_user THEN
             EXECUTE format('ALTER DATABASE %I SET role = %L', current_database(), current_user);
             EXECUTE format('ALTER DATABASE %I SET statement_timeout = %L', current_database(), '1ms');
             -- Idle between the cleanup's statements (review 0642593, 2).
             EXECUTE format('ALTER DATABASE %I SET idle_session_timeout = %L', current_database(), '1ms');
             EXECUTE format('ALTER DATABASE %I SET idle_in_transaction_session_timeout = %L', current_database(), '1ms');
             -- 17+: the startup options must clear this one too.
             IF current_setting('server_version_num')::int >= 170000 THEN
               EXECUTE format('ALTER DATABASE %I SET transaction_timeout = %L', current_database(), '1ms');
             END IF;
             -- And something the restore role owns: only a REASSIGN OWNED
             -- in this database (as a superuser) lets the role be dropped.
             RESET ROLE;
             CREATE TABLE public.left_by_restore (x int);
           END IF;
           RETURN true;
         END $$;
         CREATE TABLE public.t (a int CHECK (public.chk(a)));
         INSERT INTO public.t VALUES (1);",
    );
    let dir = tempfile::tempdir().expect("tempdir");
    let dump = dir.path().join("db.dump");
    pg.dump(SITE_D, &dump).await.expect("dump");
    pg.restore_replace(SITE_D, SITE_D, &dump)
        .await
        .expect("the restore and its cleanup succeed");
    let admin_pg = admin(port, "postgres");
    let version: u32 = query(&admin_pg, "SHOW server_version_num")
        .parse()
        .expect("version number");
    let want = if version >= 170_000 {
        "{role=site_sh1test3,statement_timeout=1ms,idle_session_timeout=1ms,idle_in_transaction_session_timeout=1ms,transaction_timeout=1ms}"
    } else {
        "{role=site_sh1test3,statement_timeout=1ms,idle_session_timeout=1ms,idle_in_transaction_session_timeout=1ms}"
    };
    assert_eq!(
        query(
            &admin_pg,
            "SELECT setconfig::text FROM pg_db_role_setting s JOIN pg_database d ON d.oid = s.setdatabase \
             WHERE d.datname = 'site_sh1test3'"
        ),
        want,
        "the dump set the database's role and timeout during the restore"
    );
    assert_eq!(
        query(
            &admin_pg,
            "SELECT count(*) FROM pg_roles WHERE rolname = 'setu_restore_sh1test3'"
        ),
        "0",
        "the restore role is gone"
    );
    pg.drop(SITE_D, SITE_D).await.expect("clean up");
}

/// S-L2: after `install`'s revoke a site role reaches only its own
/// database: `postgres` and `template1` refuse it, so it cannot list the
/// other sites' databases and roles, and its own database still works.
#[tokio::test]
async fn a_site_role_cannot_connect_to_postgres_or_template1_after_install() {
    const SITE_C: &str = "site_sl2test0";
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
    pg.drop(SITE_C, SITE_C).await.expect("drop leftovers");
    pg.create_or_alter(SITE_C, SITE_C, SITE_PW)
        .await
        .expect("site role and database");
    // Exactly what `install` pipes to `psql` as `postgres`.
    let script = format!(
        "{}{}",
        setu_agent::postgres::SUPERUSER_PREAMBLE,
        setu_agent::install::REVOKE_SQL
    );
    let out = std::process::Command::new("psql")
        .args([
            "-X",
            "-q",
            "-v",
            "ON_ERROR_STOP=1",
            "-d",
            &admin(port, "postgres"),
        ])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .and_then(|mut child| {
            use std::io::Write as _;
            child
                .stdin
                .take()
                .expect("stdin")
                .write_all(script.as_bytes())?;
            child.wait_with_output()
        })
        .expect("psql runs");
    assert!(
        out.status.success(),
        "revoke: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    for db in ["postgres", "template1"] {
        let out = std::process::Command::new("psql")
            .args([
                "-X",
                "-q",
                "-At",
                "-d",
                &format!("host=127.0.0.1 port={port} user={SITE_C} password={SITE_PW} dbname={db}"),
                "-c",
                "SELECT count(*) FROM pg_database",
            ])
            .output()
            .expect("psql runs");
        assert!(!out.status.success(), "{db} let the site role in");
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(
            err.contains("permission denied for database"),
            "{db}: {err}"
        );
    }
    let own =
        format!("host=127.0.0.1 port={port} user={SITE_C} password={SITE_PW} dbname={SITE_C}");
    assert_eq!(
        query(&own, "SELECT 1"),
        "1",
        "its own database still connects"
    );
    pg.drop(SITE_C, SITE_C).await.expect("clean up");
}
