//! Nightly backup of the control plane's own database (0.1.1 #9, R145):
//! `pg_dump -Fc` (via [`crate::cli::pg_dump_invocation`]: the password in
//! the child's environment, never argv) into `<data_dir>/backups/setu/`,
//! the newest [`KEEP`] kept, the outcome stored in setting `self_backup`
//! for Settings → Panel. Due once per night at the scheduler's backup
//! hour (jittered), as soon as that time has passed; failures retry at
//! most hourly.
//!
//! The dump is created 0600 (it holds the whole database) and a dump runs
//! at most [`DUMP_TIMEOUT`] before it is killed and recorded as a failure.
//! `.partial` files older than an hour are pruned with the old dumps.
//!
//! Unsupported: two control planes sharing one data dir. Each would prune
//! the other's dumps and race on the `.partial` names.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use setu_common::AppError;
use setu_db::Db;
use setu_jobs::{Clock, SchedulerConfig};

use crate::cli::{pg_dump_invocation, Runner, TimedProcessRunner};

/// Dumps kept in [`backup_dir`].
pub const KEEP: usize = 7;
/// Longest a `pg_dump` may run before it is killed (M2).
pub const DUMP_TIMEOUT: std::time::Duration = std::time::Duration::from_mins(30);
/// `.partial` files older than this are leftovers of a crashed dump.
const PARTIAL_MAX_AGE: std::time::Duration = std::time::Duration::from_hours(1);
/// Jitter key (the scheduler's `due_at` takes a site id).
const JITTER_KEY: &str = "setu-control-plane";

/// The stored outcome (setting `self_backup`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SelfBackupRecord {
    pub last_success_at: Option<DateTime<Utc>>,
    pub file: Option<String>,
    pub size_bytes: Option<i64>,
    pub last_attempt_at: Option<DateTime<Utc>>,
    pub last_error: Option<String>,
    /// A database outage that cost a backup. Kept apart from `last_error`
    /// so the success of the dump that follows recovery does not erase it.
    #[serde(default)]
    pub last_outage: Option<String>,
    /// When that outage ended. The note is dropped by the first successful
    /// dump a day or more after this (the recovery tick's own dump keeps it).
    #[serde(default)]
    pub outage_ended_at: Option<DateTime<Utc>>,
}

/// How long a [`SelfBackupRecord::last_outage`] note outlives its outage.
const OUTAGE_NOTE_LIFE: chrono::Duration = chrono::Duration::days(1);

/// `<data_dir>/backups/setu`.
pub fn backup_dir(data_dir: &Path) -> PathBuf {
    data_dir.join("backups").join("setu")
}

/// Due when today's time has passed, nothing succeeded since 12 h
/// before it, and no attempt in the last hour.
pub fn is_due(now: DateTime<Utc>, rec: &SelfBackupRecord, cfg: &SchedulerConfig) -> bool {
    let due = setu_jobs::scheduler::due_at(now, JITTER_KEY, cfg);
    if now < due {
        return false;
    }
    if rec
        .last_success_at
        .is_some_and(|t| t >= due - chrono::Duration::hours(12))
    {
        return false;
    }
    rec.last_attempt_at
        .is_none_or(|t| now - t >= chrono::Duration::hours(1))
}

/// The stored record; missing or unreadable is the default.
pub async fn load(db: &Db) -> Result<SelfBackupRecord, AppError> {
    load_raw(db).await.map_err(|e| {
        tracing::error!(error = %e, "self-backup state unreadable");
        AppError::internal()
    })
}

/// [`load`] with the database error itself, so the loop can name the
/// cause instead of logging a bare "internal error" (#14).
async fn load_raw(db: &Db) -> Result<SelfBackupRecord, sqlx::Error> {
    Ok(db
        .settings()
        .try_get(setu_db::SELF_BACKUP)
        .await?
        .and_then(|v| serde_json::from_value(v).ok())
        .unwrap_or_default())
}

/// Why the lock was not taken.
#[derive(Debug)]
pub enum LockError {
    /// Another dump holds it.
    Busy,
    /// The directory or the lock could not be used.
    Failed(String),
}

/// Holds the exclusive backup lock until dropped. It is an `flock` on the
/// backup directory itself (`<data_dir>/backups/setu`), opened read-only, so
/// it needs no lock file whose owner could differ from the service user
/// (`setu upgrade` and `sudo setu backup` run as root), and it serialises
/// the scheduler's dump, `setu backup` and the upgrade's pre-dump whether
/// they run in one process or in two (#15).
///
/// The directory is reached from `data_dir` one level at a time, each
/// opened `O_DIRECTORY | O_NOFOLLOW` in the one above (review 0adf3f9, 1:
/// `<data_dir>` and `<data_dir>/backups` belong to `setu`, and root
/// resolving `backups/setu` by path followed a symlink swapped in at
/// `backups`). A level this call makes is handed to the owner of the level
/// above with `fchown` on its handle; the mode is set on the handle. The
/// dump, the prune and the cleanup all work in [`Self::dir`], so nothing
/// opens the directory by path again.
#[derive(Debug)]
pub struct BackupLock {
    dir: std::fs::File,
}

impl BackupLock {
    /// The lock, or [`LockError::Busy`] when another dump holds it.
    pub fn acquire(data_dir: &Path) -> Result<Self, LockError> {
        let dir = open_backup_dir(data_dir).map_err(LockError::Failed)?;
        match dir.try_lock() {
            Ok(()) => Ok(Self { dir }),
            Err(std::fs::TryLockError::WouldBlock) => Err(LockError::Busy),
            Err(std::fs::TryLockError::Error(e)) => Err(LockError::Failed(format!(
                "cannot take the backup lock: {e}"
            ))),
        }
    }

    /// The backup directory's handle (the one the lock is on).
    pub fn dir(&self) -> &std::fs::File {
        &self.dir
    }

    /// [`acquire`](Self::acquire) as an API error: `conflict` ("another
    /// backup is running") when busy.
    pub fn try_acquire(data_dir: &Path) -> Result<Self, AppError> {
        Self::acquire(data_dir).map_err(|e| match e {
            LockError::Busy => AppError::conflict("another backup is running"),
            LockError::Failed(msg) => {
                tracing::error!(error = %msg, "backup lock");
                AppError::internal()
            }
        })
    }
}

/// `<data_dir>/backups/setu` (see [`backup_dir`]), opened level by level
/// from `data_dir` without following a symlink, made where missing; mode
/// 0700 set on the handle.
fn open_backup_dir(data_dir: &Path) -> Result<std::fs::File, String> {
    use nix::fcntl::OFlag;
    use nix::sys::stat::Mode;
    use std::os::unix::fs::PermissionsExt as _;
    // `data_dir` itself is the operator's choice (its parent is root's);
    // only the levels below it are walked by handle.
    std::fs::create_dir_all(data_dir)
        .map_err(|e| format!("cannot create {}: {e}", data_dir.display()))?;
    let top = nix::fcntl::open(
        data_dir,
        OFlag::O_RDONLY | OFlag::O_DIRECTORY | OFlag::O_CLOEXEC,
        Mode::empty(),
    )
    .map_err(|e| format!("cannot open {}: {e}", data_dir.display()))?;
    let mut dir = std::fs::File::from(top);
    for level in ["backups", "setu"] {
        dir = open_level(&dir, level)
            .map_err(|e| format!("cannot open {}: {e}", backup_dir(data_dir).display()))?;
    }
    dir.set_permissions(std::fs::Permissions::from_mode(0o700))
        .map_err(|e| format!("cannot restrict {}: {e}", backup_dir(data_dir).display()))?;
    Ok(dir)
}

/// `name` in `parent`, a directory and not a symlink; made 0700 when
/// missing and then, when root, given to `parent`'s owner on its handle.
fn open_level(parent: &std::fs::File, name: &str) -> Result<std::fs::File, String> {
    use nix::errno::Errno;
    use nix::fcntl::OFlag;
    use nix::sys::stat::Mode;
    use std::os::unix::fs::MetadataExt as _;
    let flags = OFlag::O_RDONLY | OFlag::O_DIRECTORY | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC;
    let open = || nix::fcntl::openat(parent, name, flags, Mode::empty());
    match open() {
        Ok(fd) => Ok(std::fs::File::from(fd)),
        Err(Errno::ENOENT) => {
            match nix::sys::stat::mkdirat(parent, name, Mode::from_bits_truncate(0o700)) {
                Ok(()) | Err(Errno::EEXIST) => {}
                Err(e) => return Err(format!("{name}: {e}")),
            }
            let made = std::fs::File::from(open().map_err(|e| format!("{name}: {e}"))?);
            if nix::unistd::geteuid().is_root() {
                let up = parent.metadata().map_err(|e| e.to_string())?;
                let me = made.metadata().map_err(|e| e.to_string())?;
                if (me.uid(), me.gid()) != (up.uid(), up.gid()) {
                    // Made by this call as root: the service user must
                    // still open and lock it.
                    std::os::unix::fs::fchown(&made, Some(up.uid()), Some(up.gid()))
                        .map_err(|e| format!("{name}: {e}"))?;
                }
            }
            Ok(made)
        }
        Err(e) => Err(format!("{name}: {e}")),
    }
}

async fn store(db: &Db, rec: &SelfBackupRecord) -> Result<(), AppError> {
    let value = serde_json::to_value(rec).map_err(|_| AppError::internal())?;
    db.settings().set(setu_db::SELF_BACKUP, &value).await
}

/// One backup at `now`; returns (and stores) the updated record. A dump
/// failure is recorded, not returned: only database errors and a held
/// [`BackupLock`] (`conflict`) are `Err`.
pub async fn run_once(
    db: &Db,
    runner: Arc<dyn Runner + Send + Sync>,
    database_url: &str,
    data_dir: &Path,
    now: DateTime<Utc>,
) -> Result<SelfBackupRecord, AppError> {
    // Before the load: a busy lock changes nothing (no attempt is
    // recorded), the caller retries on its next tick.
    let lock = match BackupLock::acquire(data_dir) {
        Ok(lock) => lock,
        Err(LockError::Busy) => return Err(AppError::conflict("another backup is running")),
        Err(LockError::Failed(msg)) => {
            // A failed attempt: it shows in `last_error` and backs off for
            // an hour like any other failure.
            tracing::error!(error = %msg, "control-plane self-backup failed");
            let mut rec = load(db).await?;
            rec.last_attempt_at = Some(now);
            rec.last_error = Some(msg);
            store(db, &rec).await?;
            return Ok(rec);
        }
    };
    let mut rec = load(db).await?;
    rec.last_attempt_at = Some(now);
    let name = format!("setu-{}.dump", now.format("%Y%m%dT%H%M%SZ"));
    let partial = format!("{name}.partial");
    let outcome = dump(runner, database_url, lock.dir(), &name).await;
    match outcome {
        Ok(size) => {
            rec.last_success_at = Some(now);
            rec.file = Some(name);
            rec.size_bytes = Some(size);
            rec.last_error = None;
            if rec
                .outage_ended_at
                .is_some_and(|ended| now - ended >= OUTAGE_NOTE_LIFE)
            {
                rec.last_outage = None;
                rec.outage_ended_at = None;
            }
            prune(lock.dir());
        }
        Err(e) => {
            let _ = nix::unistd::unlinkat(
                lock.dir(),
                partial.as_str(),
                nix::unistd::UnlinkatFlags::NoRemoveDir,
            );
            tracing::error!(error = %e, "control-plane self-backup failed");
            rec.last_error = Some(e);
        }
    }
    store(db, &rec).await?;
    Ok(rec)
}

/// `pg_dump` into `<dir>/<name>.partial`, renamed to `<dir>/<name>`; the
/// dump's size.
///
/// Root runs this too (`setu upgrade`, `sudo setu backup`), in a directory
/// the service user owns. So no step resolves a path there (S-M4): `dir`
/// is the locked handle from [`open_backup_dir`], the file is created
/// in it with `O_EXCL | O_NOFOLLOW` and handed to `pg_dump` as stdout (no
/// `-f`, which `pg_dump` would reopen), handed to the directory's owner
/// with `fchown` on the open file, and renamed with `renameat`. A rename
/// that moved something else (the `.partial` entry swapped while
/// `pg_dump` ran) is undone and fails the dump.
async fn dump(
    runner: Arc<dyn Runner + Send + Sync>,
    database_url: &str,
    dir_fd: &std::fs::File,
    name: &str,
) -> Result<i64, String> {
    use nix::fcntl::{AtFlags, OFlag};
    use nix::sys::stat::Mode;
    use nix::unistd::UnlinkatFlags;
    use std::os::unix::fs::MetadataExt as _;
    let owner = dir_fd
        .metadata()
        .map_err(|e| format!("cannot read the backup directory: {e}"))?;
    let inv = pg_dump_invocation(database_url)?;
    let partial = format!("{name}.partial");
    // Created 0600 before pg_dump writes into it. A leftover of the same
    // name is replaced (unlinkat removes a symlink, not its target).
    let _ = nix::unistd::unlinkat(dir_fd, partial.as_str(), UnlinkatFlags::NoRemoveDir);
    let file = nix::fcntl::openat(
        dir_fd,
        partial.as_str(),
        OFlag::O_WRONLY | OFlag::O_CREAT | OFlag::O_EXCL | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC,
        Mode::from_bits_truncate(0o600),
    )
    .map_err(|e| format!("cannot create the dump file: {e}"))?;
    let file = std::fs::File::from(file);
    if nix::unistd::geteuid().is_root() && owner.uid() != 0 {
        std::os::unix::fs::fchown(&file, Some(owner.uid()), Some(owner.gid()))
            .map_err(|e| format!("cannot hand the dump file to its directory's owner: {e}"))?;
    }
    let kept = file
        .try_clone()
        .map_err(|e| format!("cannot keep the dump file open: {e}"))?;
    // The runner kills pg_dump at DUMP_TIMEOUT; this backstop (a minute
    // later) only guards a runner that does not.
    let backstop = DUMP_TIMEOUT + std::time::Duration::from_secs(60);
    tokio::time::timeout(
        backstop,
        tokio::task::spawn_blocking(move || runner.run(&inv, Some(file))),
    )
    .await
    .map_err(|_| format!("pg_dump did not finish within {} s", DUMP_TIMEOUT.as_secs()))?
    .map_err(|e| format!("pg_dump task: {e}"))??;
    nix::fcntl::renameat(dir_fd, partial.as_str(), dir_fd, name)
        .map_err(|e| format!("cannot finish the dump: {e}"))?;
    let meta = kept
        .metadata()
        .map_err(|e| format!("cannot read the dump file: {e}"))?;
    let moved = nix::sys::stat::fstatat(dir_fd, name, AtFlags::AT_SYMLINK_NOFOLLOW)
        .map_err(|e| format!("cannot read the dump file: {e}"))?;
    if (moved.st_dev, moved.st_ino) != (meta.dev(), meta.ino()) {
        let _ = nix::unistd::unlinkat(dir_fd, name, UnlinkatFlags::NoRemoveDir);
        return Err("the dump file was replaced while pg_dump ran".to_string());
    }
    Ok(i64::try_from(meta.len()).unwrap_or(i64::MAX))
}

/// Keep the newest [`KEEP`] `setu-*.dump` files (names sort by time), and
/// remove `setu-*.dump.partial` files over [`PARTIAL_MAX_AGE`] old. Lists
/// and removes in `dir` (the locked handle), never by path; an entry's age
/// is its own (`AT_SYMLINK_NOFOLLOW`).
fn prune(dir: &std::fs::File) {
    use nix::fcntl::{AtFlags, OFlag};
    use nix::sys::stat::Mode;
    use nix::unistd::UnlinkatFlags;
    let listing = nix::fcntl::openat(
        dir,
        ".",
        OFlag::O_RDONLY | OFlag::O_DIRECTORY | OFlag::O_CLOEXEC,
        Mode::empty(),
    )
    .and_then(nix::dir::Dir::from_fd);
    let Ok(mut listing) = listing else {
        return;
    };
    let now = chrono::Utc::now().timestamp();
    let max_age = i64::try_from(PARTIAL_MAX_AGE.as_secs()).unwrap_or(i64::MAX);
    let mut dumps: Vec<String> = Vec::new();
    for entry in listing.iter().filter_map(Result::ok) {
        let Ok(name) = entry.file_name().to_str().map(str::to_owned) else {
            continue;
        };
        if !name.starts_with("setu-") {
            continue;
        }
        if name.ends_with(".dump.partial") {
            let old = nix::sys::stat::fstatat(dir, name.as_str(), AtFlags::AT_SYMLINK_NOFOLLOW)
                .is_ok_and(|st| now - st.st_mtime >= max_age);
            if old {
                if let Err(e) =
                    nix::unistd::unlinkat(dir, name.as_str(), UnlinkatFlags::NoRemoveDir)
                {
                    tracing::warn!(error = %e, file = %name, "pruning a partial dump failed");
                }
            }
        } else if Path::new(&name).extension().is_some_and(|e| e == "dump") {
            dumps.push(name);
        }
    }
    dumps.sort();
    let excess = dumps.len().saturating_sub(KEEP);
    for old in dumps.into_iter().take(excess) {
        if let Err(e) = nix::unistd::unlinkat(dir, old.as_str(), UnlinkatFlags::NoRemoveDir) {
            tracing::warn!(error = %e, file = %old, "pruning a self-backup failed");
        }
    }
}

/// Consecutive unreadable-state ticks before the single warning (#14).
pub const WARN_AFTER: u32 = 5;

/// Failures of the state read, across ticks.
#[derive(Debug, Default)]
struct Outage {
    failures: u32,
    since: Option<DateTime<Utc>>,
    cause: String,
}

impl Outage {
    /// Count a failure; true exactly once, at [`WARN_AFTER`].
    fn fail(&mut self, now: DateTime<Utc>, cause: String) -> bool {
        self.failures += 1;
        self.since.get_or_insert(now);
        self.cause = cause;
        self.failures == WARN_AFTER
    }

    /// The read works again: the note for `last_outage` when the outage
    /// was long enough to have cost a backup, and the counters reset.
    fn recover(&mut self, now: DateTime<Utc>) -> Option<String> {
        let note = (self.failures >= WARN_AFTER).then(|| {
            format!(
                "the database was unreadable from {} to {} ({} attempts, no backup ran): {}",
                self.since.unwrap_or(now).format("%Y-%m-%d %H:%M UTC"),
                now.format("%Y-%m-%d %H:%M UTC"),
                self.failures,
                self.cause
            )
        });
        *self = Self::default();
        note
    }

    /// Ticks to skip after this many failures: 0, 1, 3, 7, capped at 9
    /// (about ten minutes at the scheduler's default 60 s tick), so a dead database
    /// is not asked every minute.
    fn skip(&self) -> u32 {
        match self.failures {
            0 | 1 => 0,
            n => ((1u32 << (n - 1).min(4)) - 1).min(9),
        }
    }
}

/// Tick every `cfg.tick`; run a backup when [`is_due`]. A failing state
/// read is logged with its cause, retried with backoff, warned about
/// once, and recorded in `last_outage` when it clears.
pub fn spawn(
    db: Db,
    clock: Arc<dyn Clock>,
    database_url: String,
    data_dir: PathBuf,
    cfg: SchedulerConfig,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut every = tokio::time::interval(cfg.tick);
        every.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let mut outage = Outage::default();
        let mut skipping = 0u32;
        loop {
            every.tick().await;
            if skipping > 0 {
                skipping -= 1;
                continue;
            }
            let now = clock.now();
            let mut rec = match load_raw(&db).await {
                Ok(rec) => rec,
                Err(e) => {
                    tracing::error!(error = %e, failures = outage.failures + 1, "self-backup state unreadable");
                    if outage.fail(now, e.to_string()) {
                        tracing::warn!(
                            error = %e,
                            "self-backup: the database has been unreadable for {WARN_AFTER} attempts; no backup is running"
                        );
                    }
                    skipping = outage.skip();
                    continue;
                }
            };
            if let Some(note) = outage.recover(now) {
                tracing::warn!("self-backup: {note}");
                rec.last_outage = Some(note);
                rec.outage_ended_at = Some(now);
                if let Err(e) = store(&db, &rec).await {
                    tracing::error!(error = %e, "self-backup outage note not stored");
                }
            }
            if !is_due(now, &rec, &cfg) {
                continue;
            }
            match run_once(
                &db,
                Arc::new(TimedProcessRunner {
                    timeout: DUMP_TIMEOUT,
                }),
                &database_url,
                &data_dir,
                now,
            )
            .await
            {
                Ok(r) if r.last_error.is_none() => {
                    tracing::info!(file = ?r.file, "control-plane self-backup written");
                }
                Ok(_) => {}
                Err(e) if e.code == setu_db::ErrorCode::Conflict => {
                    tracing::info!("self-backup waits: {}", e.message);
                }
                Err(e) => tracing::error!(error = %e, "self-backup record failed"),
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn t(m: u32) -> DateTime<Utc> {
        DateTime::from_timestamp(1_700_000_000 + i64::from(m) * 60, 0).unwrap()
    }

    #[test]
    fn warns_once_and_notes_a_long_outage_on_recovery() {
        let mut o = Outage::default();
        let warned: Vec<bool> = (0..7).map(|i| o.fail(t(i), format!("boom {i}"))).collect();
        assert_eq!(warned, [false, false, false, false, true, false, false]);
        let note = o.recover(t(30)).expect("long outage is noted");
        assert!(
            note.contains("7 attempts") && note.contains("boom 6"),
            "{note}"
        );
        assert_eq!(o.failures, 0);
        assert!(o.recover(t(31)).is_none());
    }

    #[test]
    fn missing_levels_are_made_0700() {
        use std::os::unix::fs::PermissionsExt as _;
        let tmp = tempfile::tempdir().unwrap();
        let lock = BackupLock::try_acquire(tmp.path()).unwrap();
        let meta = std::fs::symlink_metadata(backup_dir(tmp.path())).unwrap();
        assert!(meta.is_dir());
        assert_eq!(meta.permissions().mode() & 0o777, 0o700);
        assert!(lock.dir().metadata().unwrap().is_dir());
    }

    /// Review 0adf3f9, 1: a symlink at either level below `data_dir` is
    /// refused, and the directory it points at is left as it was.
    #[test]
    fn a_symlinked_level_is_refused_and_its_target_untouched() {
        use std::os::unix::fs::PermissionsExt as _;
        for level in ["backups", "backups/setu"] {
            let data = tempfile::tempdir().unwrap();
            let elsewhere = tempfile::tempdir().unwrap();
            std::fs::create_dir(elsewhere.path().join("setu")).unwrap();
            std::fs::set_permissions(
                elsewhere.path().join("setu"),
                std::fs::Permissions::from_mode(0o755),
            )
            .unwrap();
            let target = if level == "backups" {
                elsewhere.path().to_path_buf()
            } else {
                std::fs::create_dir(data.path().join("backups")).unwrap();
                elsewhere.path().join("setu")
            };
            std::os::unix::fs::symlink(&target, data.path().join(level)).unwrap();
            let err = BackupLock::acquire(data.path()).unwrap_err();
            assert!(matches!(err, LockError::Failed(_)), "{level}: {err:?}");
            let mode = std::fs::metadata(elsewhere.path().join("setu"))
                .unwrap()
                .permissions()
                .mode();
            assert_eq!(mode & 0o777, 0o755, "{level}: target's mode unchanged");
        }
    }

    #[test]
    fn a_short_blip_leaves_no_note() {
        let mut o = Outage::default();
        o.fail(t(0), "blip".into());
        o.fail(t(1), "blip".into());
        assert!(o.recover(t(2)).is_none());
    }

    #[test]
    fn backoff_grows_then_caps() {
        let mut o = Outage::default();
        let mut skips = Vec::new();
        for i in 0..8 {
            o.fail(t(i), String::new());
            skips.push(o.skip());
        }
        assert_eq!(skips, [0, 1, 3, 7, 9, 9, 9, 9]);
    }

    #[test]
    fn the_lock_is_exclusive_and_released_on_drop() {
        let dir = tempfile::tempdir().unwrap();
        let first = BackupLock::try_acquire(dir.path()).unwrap();
        let err = BackupLock::try_acquire(dir.path()).unwrap_err();
        assert_eq!(err.message, "another backup is running");
        drop(first);
        BackupLock::try_acquire(dir.path()).expect("free again");
    }
}
