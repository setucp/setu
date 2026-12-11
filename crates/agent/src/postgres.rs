//! Postgres admin adapter (spec §4 Postgres): the [`PostgresAdmin`]
//! trait, [`PsqlSudo`] over a [`CommandRunner`] (peer auth as `postgres`
//! through `sudo -n`), and an in-memory [`FakePostgres`].
//!
//! Passwords never reach argv: psql reads a script on stdin that starts
//! with `\set pw '<value>'` and uses `:'pw'`. Errors carry one line of
//! stderr with the password replaced by `***`. Dumps go to stdout
//! (`pg_dump -Fc <db>`), streamed into a file under the agent's own
//! `/var/lib/setu/backups`; `pg_restore` reads one streamed from a file
//! (I3: a dump never sits in agent memory); `restore_replace` drops the
//! database first so objects a failed version created do not survive.
//! Every database and role name must be `site_<short>` (M11).
//!
//! A restore never runs the dump in a superuser session (S-H1): the dump
//! is the site's own database, so a function in it (a `CHECK`, a domain,
//! a generated column, run during `COPY`) is site code, and `SET ROLE` is
//! no sandbox (`RESET ROLE` undoes it). `pg_restore` runs as the agent,
//! not through sudo, and logs in over TCP as `setu_restore_<short>`: a
//! login role made for this one restore whose only privilege is
//! membership in the site role, with a random password the agent hands
//! over in a 0600 `passfile` (never argv). It drops `--role` to the site
//! role, so objects are the site's; a `RESET ROLE` lands on the restore
//! role, which can do no more than the site. The role is dropped after.

use std::collections::{HashMap, VecDeque};
use std::path::Path;
use std::sync::{Arc, Mutex};

/// Postgres surface the agent needs. Every call is idempotent.
#[async_trait::async_trait]
pub trait PostgresAdmin: Send + Sync {
    /// Create the role (LOGIN) and database (owned by it) when absent,
    /// set the role's password, revoke `CONNECT` from `PUBLIC`.
    async fn create_or_alter(&self, db: &str, role: &str, password: &str) -> anyhow::Result<()>;
    /// Drop the database (forcing connections off) and the role.
    async fn drop(&self, db: &str, role: &str) -> anyhow::Result<()>;
    /// `pg_dump -Fc` of the database, streamed into the file `to`
    /// (created 0600); returns its size in bytes.
    async fn dump(&self, db: &str, to: &Path) -> anyhow::Result<u64>;
    /// Replace the database with the custom-format dump in the file
    /// `from`: drop with force, create again (role password untouched),
    /// then `pg_restore --no-owner --no-privileges --role=<role>` with the
    /// file streamed to its stdin, connected as a throwaway member of
    /// `role`, never as a superuser (see the module doc).
    async fn restore_replace(&self, db: &str, role: &str, from: &Path) -> anyhow::Result<()>;
    /// Databases named `site_*` (for `Inventory`).
    async fn list_databases(&self) -> anyhow::Result<Vec<String>>;
}

/// What a finished process returned.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RunOutput {
    pub success: bool,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
}

/// Runs one program with bytes on stdin and captures its output.
#[async_trait::async_trait]
pub trait CommandRunner: Send + Sync {
    async fn run(&self, argv: &[String], stdin: &[u8]) -> anyhow::Result<RunOutput>;
    /// Run with stdin streamed from the file `stdin_from` (else empty)
    /// and stdout streamed into the file `stdout_to` (then `stdout` of
    /// the result is empty), never buffering either.
    async fn run_io(
        &self,
        argv: &[String],
        stdin_from: Option<&Path>,
        stdout_to: Option<&Path>,
    ) -> anyhow::Result<RunOutput>;
}

/// Production runner: `tokio::process`, environment inherited (sudo
/// resets it), stdin written then closed.
#[derive(Debug, Clone, Copy, Default)]
pub struct TokioRunner;

#[async_trait::async_trait]
impl CommandRunner for TokioRunner {
    async fn run(&self, argv: &[String], stdin: &[u8]) -> anyhow::Result<RunOutput> {
        let out = crate::stream::run(argv, stdin.to_vec(), None, None).await?;
        Ok(RunOutput {
            success: out.success,
            stdout: out.stdout,
            stderr: out.stderr,
        })
    }

    async fn run_io(
        &self,
        argv: &[String],
        stdin_from: Option<&Path>,
        stdout_to: Option<&Path>,
    ) -> anyhow::Result<RunOutput> {
        let out = crate::stream::run(argv, Vec::new(), stdin_from, stdout_to).await?;
        Ok(RunOutput {
            success: out.success,
            stdout: out.stdout,
            stderr: out.stderr,
        })
    }
}

/// One recorded call: argv and the bytes written to stdin.
pub type RecordedCall = (Vec<String>, Vec<u8>);

/// Recording runner for tests: every call's argv and stdin; replies
/// from a queue (default: success with empty output).
#[derive(Debug, Clone, Default)]
pub struct FakeRunner {
    calls: Arc<Mutex<Vec<RecordedCall>>>,
    replies: Arc<Mutex<VecDeque<RunOutput>>>,
}

impl FakeRunner {
    pub fn new() -> Self {
        Self::default()
    }

    /// Queue the reply for the next call.
    #[allow(clippy::expect_used)] // reviewed: kept as-is (R150)
    pub fn push(&self, reply: RunOutput) {
        self.replies.lock().expect("fake runner").push_back(reply);
    }

    #[allow(clippy::expect_used)] // reviewed: kept as-is (R150)
    pub fn calls(&self) -> Vec<RecordedCall> {
        self.calls.lock().expect("fake runner").clone()
    }
}

#[async_trait::async_trait]
impl CommandRunner for FakeRunner {
    #[allow(clippy::expect_used)] // reviewed: kept as-is (R150)
    async fn run(&self, argv: &[String], stdin: &[u8]) -> anyhow::Result<RunOutput> {
        self.calls
            .lock()
            .expect("fake runner")
            .push((argv.to_vec(), stdin.to_vec()));
        Ok(self
            .replies
            .lock()
            .expect("fake runner")
            .pop_front()
            .unwrap_or(RunOutput {
                success: true,
                ..RunOutput::default()
            }))
    }

    /// Records the file's bytes as stdin; a reply's stdout goes into
    /// `stdout_to` (tests only: inputs are small).
    async fn run_io(
        &self,
        argv: &[String],
        stdin_from: Option<&Path>,
        stdout_to: Option<&Path>,
    ) -> anyhow::Result<RunOutput> {
        let stdin = match stdin_from {
            Some(path) => std::fs::read(path)?,
            None => Vec::new(),
        };
        let mut out = self.run(argv, &stdin).await?;
        if let Some(path) = stdout_to {
            std::fs::write(path, &out.stdout)?;
            out.stdout = Vec::new();
        }
        Ok(out)
    }
}

/// Database and role names are exactly `site_<short>`
/// (`^site_[a-z0-9]{8}$`): the agent never touches `postgres`,
/// `template*` or anything a site does not own (M11).
fn check_ident(name: &str, what: &str) -> anyhow::Result<()> {
    if !name
        .strip_prefix("site_")
        .is_some_and(setu_common::is_short_id)
    {
        anyhow::bail!("invalid postgres {what} name: must be site_<short id>");
    }
    Ok(())
}

/// psql single-quoted meta-command argument: `'` doubles, `\` escapes.
/// Control characters (a newline would end the `\set` line) are refused.
fn psql_quote(value: &str) -> anyhow::Result<String> {
    if value.chars().any(char::is_control) {
        anyhow::bail!("postgres password contains a control character");
    }
    Ok(format!(
        "'{}'",
        value.replace('\\', "\\\\").replace('\'', "''")
    ))
}

/// `CREATE ROLE … LOGIN` when absent (`\gexec`: no DO block needed).
fn create_role_sql(role: &str) -> String {
    format!(
        "SELECT format('CREATE ROLE %I LOGIN', '{role}') \
         WHERE NOT EXISTS (SELECT FROM pg_roles WHERE rolname = '{role}') \\gexec\n"
    )
}

/// `CREATE DATABASE … OWNER …` when absent (it cannot run inside a
/// transaction block, hence `\gexec`), then the PUBLIC revoke.
fn create_db_and_revoke_sql(db: &str, role: &str) -> String {
    format!(
        "SELECT format('CREATE DATABASE %I OWNER %I', '{db}', '{role}') \
         WHERE NOT EXISTS (SELECT FROM pg_database WHERE datname = '{db}') \\gexec\n\
         REVOKE CONNECT ON DATABASE \"{db}\" FROM PUBLIC;\n"
    )
}

/// The role a restore logs in as: `setu_restore_<short>` for the site
/// role `site_<short>` (checked by the caller).
fn restore_role(role: &str) -> String {
    format!(
        "setu_restore_{}",
        role.strip_prefix("site_").unwrap_or(role)
    )
}

/// The throwaway restore role: made if absent (a role a run that died
/// left, which could not be dropped, does not stop the restore), then set
/// to no attribute but `LOGIN`, one connection (`pg_restore` without `-j`
/// uses one, so no slot is left for anyone else), a password from the
/// `pw` variable, a day's validity, and membership in the site role
/// (`INHERIT`, for `CONNECT`; `SET`, for `--role`).
fn restore_role_sql(tmp: &str, role: &str) -> String {
    format!(
        "SELECT format('CREATE ROLE %I', '{tmp}') \
         WHERE NOT EXISTS (SELECT FROM pg_roles WHERE rolname = '{tmp}') \\gexec\n\
         ALTER ROLE \"{tmp}\" LOGIN NOSUPERUSER NOCREATEDB NOCREATEROLE NOREPLICATION NOBYPASSRLS \
         CONNECTION LIMIT 1 PASSWORD :'pw';\n\
         SELECT format('ALTER ROLE %I VALID UNTIL %L', '{tmp}', now() + interval '1 day') \\gexec\n\
         GRANT \"{role}\" TO \"{tmp}\";\n"
    )
}

/// The first lines of every superuser script. Names resolve in the system
/// catalog only, never in a schema a site can write to (a site can set its
/// database's `search_path`, and on Postgres 14 and below any role can
/// create objects in `public` of the `postgres` database). The session is
/// the superuser again and has no timeouts, whatever a site set on its
/// database (`ALTER DATABASE ... SET role` or a 1 ms `statement_timeout`
/// would otherwise make a cleanup fail; review 363518fa6). `SET ROLE NONE`,
/// not `RESET ROLE`: a reset goes back to the role the database's own
/// settings name (review 0adf3f9, 2). The timeouts are also off from the
/// connection's start ([`superuser_conninfo`]): a database's own 1 ms
/// `transaction_timeout` would otherwise end the session before any `SET`
/// in this script could clear it (review 75d1ba4, 3).
pub const SUPERUSER_PREAMBLE: &str = "SET search_path = pg_catalog, pg_temp;\n\
     SET ROLE NONE;\n\
     SET statement_timeout = 0;\n\
     SET lock_timeout = 0;\n";

/// The `psql -d` connection string for a superuser script in `db`, with
/// every session timeout off in the startup options: `statement_timeout`,
/// `lock_timeout`, `idle_session_timeout` and
/// `idle_in_transaction_session_timeout` (a script sends several statements,
/// and the backend is idle between two of them; review 0642593, 2), and from
/// Postgres 17 `transaction_timeout`. Startup options (source `client`)
/// outrank a database's own settings (source `database`), so no timeout a
/// site set on its database is in force at any point of the session. Only
/// the timeouts: the `role` and `search_path` a site set are reset by
/// [`SUPERUSER_PREAMBLE`]. Without `transaction_timeout` when
/// `with_transaction_timeout` is false (it does not exist before 17).
pub fn superuser_conninfo(db: &str, with_transaction_timeout: bool) -> String {
    let mut options = String::from(
        "-c statement_timeout=0 -c lock_timeout=0 -c idle_session_timeout=0 \
         -c idle_in_transaction_session_timeout=0",
    );
    if with_transaction_timeout {
        options.push_str(" -c transaction_timeout=0");
    }
    format!("dbname={} options='{options}'", conninfo_quote(db))
}

/// What [`lock_restore_role_sql`] prints when the restore role exists.
const RESTORE_ROLE_PRESENT: &str = "setu-restore-role-present";

/// Run first after a restore, in the `postgres` database: the restore role
/// can no longer log in, whatever the dump set its password to, so a role
/// that cannot be dropped below is at least locked. Its sessions end (one
/// the site opened between `pg_restore` exiting and the lock would hold the
/// role). Prints [`RESTORE_ROLE_PRESENT`] if the role exists; nothing else
/// happens if it is absent.
fn lock_restore_role_sql(tmp: &str) -> String {
    format!(
        "SELECT format('ALTER ROLE %I NOLOGIN PASSWORD NULL', '{tmp}') \
         WHERE EXISTS (SELECT FROM pg_roles WHERE rolname = '{tmp}') \\gexec\n\
         SELECT count(pg_terminate_backend(pid)) FROM pg_stat_activity WHERE usename = '{tmp}';\n\
         SELECT '{RESTORE_ROLE_PRESENT}' FROM pg_roles WHERE rolname = '{tmp}';\n"
    )
}

/// Run in the site database after the restore, only when the restore role
/// exists: anything it came to own (only a dump that left the site role,
/// see the module doc) goes to the site role, then the role goes. The dump
/// may have set the database read-only by default, so the session turns
/// that off first. Utility statements only: no function, operator or
/// relation is looked up in a database the site controls.
fn drop_restore_role_sql(tmp: &str, role: &str) -> String {
    format!(
        "SET default_transaction_read_only = off;\n\
         REASSIGN OWNED BY \"{tmp}\" TO \"{role}\";\n\
         DROP OWNED BY \"{tmp}\";\n\
         DROP ROLE \"{tmp}\";\n"
    )
}

/// The password file of one restore, removed when it goes out of scope:
/// also when the restore's future is dropped or fails.
struct PassFile(std::path::PathBuf);

impl Drop for PassFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

/// A libpq connection-string value, quoted: `'` and `\` escaped.
fn conninfo_quote(value: &str) -> String {
    format!("'{}'", value.replace('\\', "\\\\").replace('\'', "\\'"))
}

/// A libpq password file line: `:` and `\` escaped.
fn passfile_line(host: &str, port: u16, db: &str, user: &str, password: &str) -> String {
    let esc = |v: &str| v.replace('\\', "\\\\").replace(':', "\\:");
    format!(
        "{}:{port}:{}:{}:{}\n",
        esc(host),
        esc(db),
        esc(user),
        esc(password)
    )
}

/// Writes `contents` to a new file at `path`, mode 0600 (libpq ignores a
/// password file anyone else can read).
fn write_private(path: &Path, contents: &str) -> anyhow::Result<()> {
    use std::io::Write as _;
    use std::os::unix::fs::OpenOptionsExt as _;
    let _ = std::fs::remove_file(path);
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
        .map_err(|e| anyhow::anyhow!("cannot write the restore password file: {e}"))?;
    file.write_all(contents.as_bytes())?;
    Ok(())
}

/// Where sites reach Postgres (`postgres_url`: 127.0.0.1:5432).
const SITE_PG_HOST: &str = "127.0.0.1";
const SITE_PG_PORT: u16 = 5432;

/// Production [`PostgresAdmin`]: `sudo -n -u postgres psql -v
/// ON_ERROR_STOP=1 -X -q` with the script on stdin; a restore's
/// `pg_restore` connects as the site to [`SITE_PG_HOST`]:[`SITE_PG_PORT`]
/// (another address for tests: [`Self::with_site_address`]).
#[derive(Debug, Clone)]
pub struct PsqlSudo<R: CommandRunner = TokioRunner> {
    runner: R,
    site_host: String,
    site_port: u16,
    /// `server_version_num`, read once ([`Self::server_version_num`]):
    /// from 170000 the superuser scripts also turn `transaction_timeout`
    /// off at startup.
    server_version: Arc<tokio::sync::OnceCell<u32>>,
}

impl<R: CommandRunner + Default> Default for PsqlSudo<R> {
    fn default() -> Self {
        Self::new(R::default())
    }
}

impl PsqlSudo<TokioRunner> {
    pub fn system() -> Self {
        Self::new(TokioRunner)
    }
}

impl<R: CommandRunner> PsqlSudo<R> {
    pub fn new(runner: R) -> Self {
        Self {
            runner,
            site_host: SITE_PG_HOST.to_string(),
            site_port: SITE_PG_PORT,
            server_version: Arc::new(tokio::sync::OnceCell::new()),
        }
    }

    /// The address a restore connects to as the site (tests point it at
    /// a throwaway Postgres).
    #[must_use]
    pub fn with_site_address(mut self, host: &str, port: u16) -> Self {
        self.site_host = host.to_string();
        self.site_port = port;
        self
    }

    /// The server's `server_version_num` given up front, so no query reads
    /// it (fake-runner tests whose calls are counted).
    #[must_use]
    pub fn with_server_version(mut self, num: u32) -> Self {
        self.server_version = Arc::new(tokio::sync::OnceCell::new_with(Some(num)));
        self
    }

    /// `SHOW server_version_num`, asked once per `PsqlSudo` (clones share
    /// the answer; the agent builds one at start, so an in-place Postgres
    /// upgrade is seen after the agent restarts, which the upgrade's own
    /// restart of the cluster's clients already asks for) in the `postgres`
    /// database, which a site cannot alter,
    /// with only the timeouts every version knows off. The version is never
    /// guessed from an error: the server translates its messages
    /// (`lc_messages`), so a failed or unreadable answer fails the call
    /// (review 0642593, 1).
    async fn server_version_num(&self) -> anyhow::Result<u32> {
        self.server_version
            .get_or_try_init(|| async {
                let conninfo = superuser_conninfo("postgres", false);
                let out = self
                    .exec(
                        "psql",
                        &[
                            "-v",
                            "ON_ERROR_STOP=1",
                            "-X",
                            "-q",
                            "-At",
                            "-c",
                            "SHOW server_version_num",
                            "-d",
                            &conninfo,
                        ],
                        b"",
                        None,
                    )
                    .await?;
                let text = String::from_utf8_lossy(&out);
                text.trim().parse::<u32>().map_err(|_| {
                    anyhow::anyhow!("psql: server_version_num {:?} is not a number", text.trim())
                })
            })
            .await
            .copied()
    }

    fn as_postgres(prog: &str, args: &[&str]) -> Vec<String> {
        ["sudo", "-n", "-u", "postgres", prog]
            .iter()
            .chain(args)
            .map(std::string::ToString::to_string)
            .collect()
    }

    /// Run `prog` as postgres; a failure is one stderr line with every
    /// `secret` replaced by `***`.
    async fn exec(
        &self,
        prog: &str,
        args: &[&str],
        stdin: &[u8],
        secret: Option<&str>,
    ) -> anyhow::Result<Vec<u8>> {
        let out = self
            .runner
            .run(&Self::as_postgres(prog, args), stdin)
            .await?;
        if out.success {
            return Ok(out.stdout);
        }
        let stderr = String::from_utf8_lossy(&out.stderr);
        let mut line = stderr
            .lines()
            .find(|l| !l.trim().is_empty())
            .unwrap_or("no error output")
            .to_string();
        if let Some(secret) = secret.filter(|s| !s.is_empty()) {
            line = line.replace(secret, "***");
        }
        anyhow::bail!("{prog} failed: {line}")
    }

    /// [`Self::exec`] with stdin from / stdout into files (dumps).
    async fn exec_io(
        &self,
        prog: &str,
        args: &[&str],
        stdin_from: Option<&Path>,
        stdout_to: Option<&Path>,
    ) -> anyhow::Result<()> {
        let out = self
            .runner
            .run_io(&Self::as_postgres(prog, args), stdin_from, stdout_to)
            .await?;
        if out.success {
            return Ok(());
        }
        let stderr = String::from_utf8_lossy(&out.stderr);
        let line = stderr
            .lines()
            .find(|l| !l.trim().is_empty())
            .unwrap_or("no error output");
        anyhow::bail!("{prog} failed: {line}")
    }

    /// `psql <args> -d <superuser_conninfo(db)>` as postgres, with
    /// `transaction_timeout` in the startup options from Postgres 17 (an
    /// older server refuses the connection over it).
    async fn superuser_psql(
        &self,
        db: &str,
        args: &[&str],
        stdin: &[u8],
        secret: Option<&str>,
    ) -> anyhow::Result<Vec<u8>> {
        let with_tt = self.server_version_num().await? >= 170_000;
        let conninfo = superuser_conninfo(db, with_tt);
        let mut all: Vec<&str> = args.to_vec();
        all.extend(["-d", conninfo.as_str()]);
        self.exec("psql", &all, stdin, secret).await
    }

    /// `script` as the superuser, after [`SUPERUSER_PREAMBLE`]; its stdout.
    async fn psql_out(&self, script: &str, secret: Option<&str>) -> anyhow::Result<Vec<u8>> {
        let script = format!("{SUPERUSER_PREAMBLE}{script}");
        self.superuser_psql(
            "postgres",
            &["-v", "ON_ERROR_STOP=1", "-X", "-q"],
            script.as_bytes(),
            secret,
        )
        .await
    }

    async fn psql(&self, script: &str, secret: Option<&str>) -> anyhow::Result<()> {
        self.psql_out(script, secret).await.map(|_| ())
    }

    /// [`Self::psql`] connected to the database `db`.
    async fn psql_in(&self, db: &str, script: &str) -> anyhow::Result<()> {
        let script = format!("{SUPERUSER_PREAMBLE}{script}");
        self.superuser_psql(
            db,
            &["-v", "ON_ERROR_STOP=1", "-X", "-q"],
            script.as_bytes(),
            None,
        )
        .await
        .map(|_| ())
    }

    /// Whatever a restore did, its role goes: locked first from the
    /// `postgres` database (no login, no password, no session), then, if
    /// it exists (or the lock failed, so that is unknown), dropped from the
    /// site database with what it owns; if that fails (no such database,
    /// say), dropped from `postgres`. A role that still cannot be dropped
    /// is reported with the site-database step's error (the fallback
    /// usually fails on the same dependency); it is locked, and the next
    /// restore takes it over.
    async fn drop_restore_role(&self, db: &str, role: &str, tmp: &str) -> anyhow::Result<()> {
        let locked = self.psql_out(&lock_restore_role_sql(tmp), None).await;
        if let Ok(out) = &locked {
            if !String::from_utf8_lossy(out).contains(RESTORE_ROLE_PRESENT) {
                return Ok(());
            }
        }
        let Err(in_site) = self.psql_in(db, &drop_restore_role_sql(tmp, role)).await else {
            return Ok(());
        };
        if self
            .psql(&format!("DROP ROLE IF EXISTS \"{tmp}\";\n"), None)
            .await
            .is_ok()
        {
            return Ok(());
        }
        locked?;
        Err(in_site)
    }

    /// `pg_restore` of `from` into `db` as the agent (no sudo), logged in
    /// as `user` with the password file `passfile`, then `SET ROLE role`.
    async fn restore_as_site(
        &self,
        db: &str,
        role: &str,
        user: &str,
        passfile: &Path,
        from: &Path,
    ) -> anyhow::Result<()> {
        let conninfo = format!(
            "host={} port={} dbname={db} user={user} passfile={}",
            self.site_host,
            self.site_port,
            conninfo_quote(&passfile.display().to_string())
        );
        let argv: Vec<String> = [
            "pg_restore",
            "--no-owner",
            "--no-privileges",
            &format!("--role={role}"),
            "-d",
            &conninfo,
        ]
        .iter()
        .map(std::string::ToString::to_string)
        .collect();
        let out = self.runner.run_io(&argv, Some(from), None).await?;
        if out.success {
            return Ok(());
        }
        let stderr = String::from_utf8_lossy(&out.stderr);
        let line = stderr
            .lines()
            .find(|l| !l.trim().is_empty())
            .unwrap_or("no error output");
        anyhow::bail!("pg_restore failed: {line}")
    }
}

#[async_trait::async_trait]
impl<R: CommandRunner> PostgresAdmin for PsqlSudo<R> {
    async fn create_or_alter(&self, db: &str, role: &str, password: &str) -> anyhow::Result<()> {
        check_ident(db, "database")?;
        check_ident(role, "role")?;
        let script = format!(
            "\\set pw {pw}\n{create_role}ALTER ROLE \"{role}\" WITH LOGIN PASSWORD :'pw';\n{rest}",
            pw = psql_quote(password)?,
            create_role = create_role_sql(role),
            rest = create_db_and_revoke_sql(db, role),
        );
        self.psql(&script, Some(password)).await
    }

    async fn drop(&self, db: &str, role: &str) -> anyhow::Result<()> {
        check_ident(db, "database")?;
        check_ident(role, "role")?;
        self.psql(
            &format!(
                "DROP DATABASE IF EXISTS \"{db}\" WITH (FORCE);\nDROP ROLE IF EXISTS \"{tmp}\";\nDROP ROLE IF EXISTS \"{role}\";\n",
                tmp = restore_role(role)
            ),
            None,
        )
        .await
    }

    async fn dump(&self, db: &str, to: &Path) -> anyhow::Result<u64> {
        check_ident(db, "database")?;
        self.exec_io("pg_dump", &["-Fc", db], None, Some(to))
            .await?;
        Ok(std::fs::metadata(to)?.len())
    }

    async fn restore_replace(&self, db: &str, role: &str, from: &Path) -> anyhow::Result<()> {
        check_ident(db, "database")?;
        check_ident(role, "role")?;
        self.psql(
            &format!("DROP DATABASE IF EXISTS \"{db}\" WITH (FORCE);\n"),
            None,
        )
        .await?;
        let tmp = restore_role(role);
        let password = hex::encode(rand::random::<[u8; 24]>());
        let ensure = format!(
            "\\set pw {pw}\n{role_sql}{db_sql}{tmp_sql}",
            pw = psql_quote(&password)?,
            role_sql = create_role_sql(role),
            db_sql = create_db_and_revoke_sql(db, role),
            tmp_sql = restore_role_sql(&tmp, role),
        );
        // Not one transaction (`CREATE DATABASE`): a failure part way can
        // leave the role made, so the cleanup below runs after it too.
        let restored = match self.psql(&ensure, Some(&password)).await {
            Ok(()) => {
                let passfile = PassFile(from.with_file_name(".restore.pgpass"));
                match write_private(
                    &passfile.0,
                    &passfile_line(&self.site_host, self.site_port, db, &tmp, &password),
                ) {
                    Ok(()) => {
                        self.restore_as_site(db, role, &tmp, &passfile.0, from)
                            .await
                    }
                    Err(e) => Err(e),
                }
            }
            Err(e) => Err(e),
        };
        let dropped = self.drop_restore_role(db, role, &tmp).await;
        restored?;
        dropped
    }

    async fn list_databases(&self) -> anyhow::Result<Vec<String>> {
        let out = self
            .superuser_psql(
                "postgres",
                &[
                    "-X",
                    "-q",
                    "-At",
                    "-c",
                    &format!(
                        "{SUPERUSER_PREAMBLE}SELECT datname FROM pg_database \
                         WHERE datname LIKE 'site\\_%' ORDER BY 1"
                    ),
                ],
                &[],
                None,
            )
            .await?;
        Ok(String::from_utf8_lossy(&out)
            .lines()
            .map(str::trim)
            .filter(|l| !l.is_empty())
            .map(str::to_string)
            .collect())
    }
}

#[derive(Debug, Default)]
struct FakeInner {
    calls: Vec<String>,
    databases: HashMap<String, String>,
}

/// In-memory `PostgresAdmin` for runtime tests: `dump` returns a marker,
/// nothing touches a real server.
#[derive(Debug, Clone, Default)]
pub struct FakePostgres {
    inner: Arc<Mutex<FakeInner>>,
}

impl FakePostgres {
    pub fn new() -> Self {
        Self::default()
    }

    #[allow(clippy::expect_used)] // reviewed: kept as-is (R150)
    fn lock(&self) -> std::sync::MutexGuard<'_, FakeInner> {
        self.inner.lock().expect("fake postgres lock")
    }

    pub fn calls(&self) -> Vec<String> {
        self.lock().calls.clone()
    }

    pub fn has_db(&self, db: &str) -> bool {
        self.lock().databases.contains_key(db)
    }
}

#[async_trait::async_trait]
impl PostgresAdmin for FakePostgres {
    async fn create_or_alter(&self, db: &str, role: &str, _password: &str) -> anyhow::Result<()> {
        let mut inner = self.lock();
        inner.calls.push(format!("create {db} {role}"));
        inner.databases.insert(db.to_string(), role.to_string());
        Ok(())
    }

    async fn drop(&self, db: &str, role: &str) -> anyhow::Result<()> {
        let mut inner = self.lock();
        inner.calls.push(format!("drop {db} {role}"));
        inner.databases.remove(db);
        Ok(())
    }

    async fn dump(&self, db: &str, to: &Path) -> anyhow::Result<u64> {
        self.lock().calls.push(format!("dump {db}"));
        let bytes = format!("fake-dump-of:{db}\n").into_bytes();
        std::fs::write(to, &bytes)?;
        Ok(bytes.len() as u64)
    }

    async fn restore_replace(&self, db: &str, role: &str, from: &Path) -> anyhow::Result<()> {
        let dump = std::fs::read(from)?;
        let mut inner = self.lock();
        inner.calls.push(format!("restore {db} {role}"));
        if dump != format!("fake-dump-of:{db}\n").into_bytes() {
            anyhow::bail!("fake restore: not a dump of {db}");
        }
        inner.databases.insert(db.to_string(), role.to_string());
        Ok(())
    }

    async fn list_databases(&self) -> anyhow::Result<Vec<String>> {
        let mut dbs: Vec<String> = self.lock().databases.keys().cloned().collect();
        dbs.sort();
        Ok(dbs)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn valid_idents_pass() {
        check_ident("site_abc12345", "database").expect("valid");
    }

    #[test]
    fn hostile_idents_fail() {
        for bad in [
            "",
            "a-b",
            "a b",
            "a\"; DROP",
            "x'.y",
            "site_abc123",
            "postgres",
        ] {
            check_ident(bad, "database").expect_err("must reject");
        }
    }
}
