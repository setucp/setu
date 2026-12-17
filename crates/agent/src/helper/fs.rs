//! fd-relative filesystem primitives: every component below the helper
//! root is opened with `openat(O_NOFOLLOW)`, so a symlink planted
//! anywhere on the way is refused rather than followed (no `lstat` then
//! `open` race). Writes are temp-file-plus-rename in the same dir.

use std::ffi::{OsStr, OsString};
use std::io::Write;
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::path::Path;

use nix::errno::Errno;
use nix::fcntl::{openat, renameat, AtFlags, OFlag, AT_FDCWD};
use nix::sys::stat::{fstatat, mkdirat, FileStat, Mode, SFlag};
use nix::unistd::{unlinkat, UnlinkatFlags};

use super::{HelperError, Ownership};

const DIR_FLAGS: OFlag = OFlag::O_DIRECTORY
    .union(OFlag::O_NOFOLLOW)
    .union(OFlag::O_RDONLY)
    .union(OFlag::O_CLOEXEC);

/// Kind of an existing directory entry (never following a symlink).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    File,
    Dir,
    Symlink,
    Other,
}

/// Map an errno from a no-follow open to a refusal or an I/O error.
fn open_err(name: &OsStr, e: Errno) -> HelperError {
    match e {
        Errno::ELOOP | Errno::ENOTDIR => HelperError::Refused(format!(
            "{} is a symlink or not a directory",
            name.to_string_lossy()
        )),
        other => HelperError::io(name.to_string_lossy(), other),
    }
}

/// A single path component: no `/`, not empty, not `.` or `..`.
fn check_name(name: &OsStr) -> Result<(), HelperError> {
    let b = name.as_bytes();
    if b.is_empty() || b == b"." || b == b".." || b.contains(&b'/') || b.contains(&0) {
        return Err(HelperError::Invalid("path component".to_string()));
    }
    Ok(())
}

/// Open the helper root itself (trusted: `/` or the test tempdir).
pub fn open_root(root: &Path) -> Result<OwnedFd, HelperError> {
    openat(
        AT_FDCWD,
        root,
        OFlag::O_DIRECTORY | OFlag::O_RDONLY | OFlag::O_CLOEXEC,
        Mode::empty(),
    )
    .map_err(|e| HelperError::io(root.display(), e))
}

/// Open one child directory without following a symlink; `Ok(None)` when missing (`ENOENT`).
pub fn open_dir_nofollow_opt(
    dir: BorrowedFd<'_>,
    name: &OsStr,
) -> Result<Option<OwnedFd>, HelperError> {
    check_name(name)?;
    match openat(dir, name, DIR_FLAGS, Mode::empty()) {
        Ok(fd) => Ok(Some(fd)),
        Err(Errno::ENOENT) => Ok(None),
        Err(e) => Err(open_err(name, e)),
    }
}

/// Open one child directory without following a symlink.
pub fn open_dir_nofollow(dir: BorrowedFd<'_>, name: &OsStr) -> Result<OwnedFd, HelperError> {
    open_dir_nofollow_opt(dir, name)?.ok_or_else(|| open_err(name, Errno::ENOENT))
}

/// Walk `comps` from `root`, each step `O_NOFOLLOW|O_DIRECTORY`.
pub fn walk_nofollow(root: BorrowedFd<'_>, comps: &[&str]) -> Result<OwnedFd, HelperError> {
    let mut cur =
        openat(root, ".", DIR_FLAGS, Mode::empty()).map_err(|e| HelperError::io(".", e))?;
    for c in comps {
        cur = open_dir_nofollow(cur.as_fd(), OsStr::new(c))?;
    }
    Ok(cur)
}

/// Walk `comps` from `root`, returning `Ok(None)` if any component is missing
/// (`ENOENT`) and propagating every other error (such as `ELOOP` or `EACCES`).
pub fn walk_nofollow_opt(
    root: BorrowedFd<'_>,
    comps: &[&str],
) -> Result<Option<OwnedFd>, HelperError> {
    let mut cur =
        openat(root, ".", DIR_FLAGS, Mode::empty()).map_err(|e| HelperError::io(".", e))?;
    for c in comps {
        let Some(next) = open_dir_nofollow_opt(cur.as_fd(), OsStr::new(c))? else {
            return Ok(None);
        };
        cur = next;
    }
    Ok(Some(cur))
}

/// Like [`walk_nofollow`] but creates missing components (mode 0755,
/// owned by the caller: root in production). For the fixed system dirs.
pub fn walk_create(root: BorrowedFd<'_>, comps: &[&str]) -> Result<OwnedFd, HelperError> {
    let mut cur =
        openat(root, ".", DIR_FLAGS, Mode::empty()).map_err(|e| HelperError::io(".", e))?;
    for c in comps {
        cur = ensure_dir(cur.as_fd(), OsStr::new(c), 0o755)?.0;
    }
    Ok(cur)
}

/// `mkdirat` (an existing directory is fine), then open it no-follow.
/// Returns the fd and whether it was created.
pub fn ensure_dir(
    dir: BorrowedFd<'_>,
    name: &OsStr,
    mode: u32,
) -> Result<(OwnedFd, bool), HelperError> {
    check_name(name)?;
    let created = match mkdirat(dir, name, Mode::from_bits_truncate(mode & 0o777)) {
        Ok(()) => true,
        Err(Errno::EEXIST) => false,
        Err(e) => return Err(HelperError::io(name.to_string_lossy(), e)),
    };
    Ok((open_dir_nofollow(dir, name)?, created))
}

/// `fstatat(AT_SYMLINK_NOFOLLOW)`; `None` when missing.
pub fn stat_at(dir: BorrowedFd<'_>, name: &OsStr) -> Result<Option<FileStat>, HelperError> {
    check_name(name)?;
    match fstatat(dir, name, AtFlags::AT_SYMLINK_NOFOLLOW) {
        Ok(st) => Ok(Some(st)),
        Err(Errno::ENOENT) => Ok(None),
        Err(e) => Err(HelperError::io(name.to_string_lossy(), e)),
    }
}

/// Kind of a stat result.
pub fn kind(st: &FileStat) -> Kind {
    let fmt = SFlag::from_bits_truncate(st.st_mode) & SFlag::S_IFMT;
    if fmt == SFlag::S_IFREG {
        Kind::File
    } else if fmt == SFlag::S_IFDIR {
        Kind::Dir
    } else if fmt == SFlag::S_IFLNK {
        Kind::Symlink
    } else {
        Kind::Other
    }
}

/// Kind of `name` in `dir`, `None` when missing.
pub fn kind_at(dir: BorrowedFd<'_>, name: &OsStr) -> Result<Option<Kind>, HelperError> {
    Ok(stat_at(dir, name)?.as_ref().map(kind))
}

/// Read a regular file without following a symlink; `None` when missing.
/// Anything but a regular file is refused.
pub fn read_file_nofollow(
    dir: BorrowedFd<'_>,
    name: &OsStr,
) -> Result<Option<Vec<u8>>, HelperError> {
    match kind_at(dir, name)? {
        None => return Ok(None),
        Some(Kind::File) => {}
        Some(_) => {
            return Err(HelperError::Refused(format!(
                "{} is not a regular file",
                name.to_string_lossy()
            )))
        }
    }
    let fd = openat(
        dir,
        name,
        OFlag::O_RDONLY | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC | OFlag::O_NONBLOCK,
        Mode::empty(),
    )
    .map_err(|e| open_err(name, e))?;
    let mut f = std::fs::File::from(fd);
    let mut buf = Vec::new();
    std::io::Read::read_to_end(&mut f, &mut buf)
        .map_err(|e| HelperError::io(name.to_string_lossy(), e))?;
    Ok(Some(buf))
}

/// Unique temp name in the helper's own namespace (leading dot).
pub fn tmp_name(prefix: &str) -> OsString {
    use std::time::{SystemTime, UNIX_EPOCH};
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    OsString::from(format!(".setu-{prefix}-{}-{nanos}", std::process::id()))
}

/// Create a new file exclusively (`O_CREAT|O_EXCL|O_NOFOLLOW`), mode
/// `0600` until the caller sets the final mode.
pub fn create_new(dir: BorrowedFd<'_>, name: &OsStr) -> Result<std::fs::File, HelperError> {
    check_name(name)?;
    let fd = openat(
        dir,
        name,
        OFlag::O_CREAT | OFlag::O_EXCL | OFlag::O_WRONLY | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC,
        Mode::from_bits_truncate(0o600),
    )
    .map_err(|e| match e {
        Errno::EEXIST => HelperError::Refused(format!("{} already exists", name.to_string_lossy())),
        other => open_err(name, other),
    })?;
    Ok(std::fs::File::from(fd))
}

/// Atomic write of `bytes` to `dir/name`: temp file, owner + mode set on
/// the open fd, fsync, `renameat`. A symlink or non-file at `name` is
/// refused (rename would replace the link, but its presence means
/// someone is playing games). `path` names the target in records.
#[allow(clippy::too_many_arguments)]
pub fn write_atomic(
    own: &dyn Ownership,
    dir: BorrowedFd<'_>,
    name: &OsStr,
    path: &Path,
    bytes: &[u8],
    uid: u32,
    gid: u32,
    mode: u32,
) -> Result<(), HelperError> {
    match kind_at(dir, name)? {
        None | Some(Kind::File) => {}
        Some(_) => {
            return Err(HelperError::Refused(format!(
                "{} is a symlink or not a regular file",
                path.display()
            )))
        }
    }
    let tmp = tmp_name("tmp");
    let mut f = create_new(dir, &tmp)?;
    let result = (|| {
        own.chown(f.as_fd(), path, uid, gid)?;
        own.chmod(f.as_fd(), path, mode)?;
        f.write_all(bytes)
            .and_then(|()| f.sync_all())
            .map_err(|e| HelperError::io(path.display(), e))?;
        renameat(dir, tmp.as_os_str(), dir, name).map_err(|e| HelperError::io(path.display(), e))
    })();
    if result.is_err() {
        let _ = unlinkat(dir, tmp.as_os_str(), UnlinkatFlags::NoRemoveDir);
    }
    result
}

/// Most directory fds [`remove_tree_at`] keeps open at once. A deeper
/// tree drops the fds of its upper levels and, on the way back up, opens
/// each one again as `..` of its child, checked against the device and
/// inode recorded when it was first opened, so the depth of a tree the
/// site user built cannot exhaust the helper's fd limit (S-L15) and the
/// walk stays linear in the depth.
pub const REMOVE_MAX_OPEN_DIRS: usize = 64;

/// One directory level of [`remove_tree_at`]'s walk.
struct Level {
    /// Name in the parent level (or in the starting `dir`).
    name: OsString,
    /// Open fd, or `None` while dropped to bound the open fds.
    fd: Option<OwnedFd>,
    /// Entries not yet removed, popped from the end.
    pending: Vec<OsString>,
    /// `(st_dev, st_ino)` when first opened: every reopen (via `..` or
    /// by name in [`reopen_last`]) must still be this directory.
    id: (u64, u64),
}

/// `(st_dev, st_ino)` of an open directory.
fn dir_id(fd: BorrowedFd<'_>) -> Result<(u64, u64), HelperError> {
    let st = fstatat(fd, ".", AtFlags::AT_SYMLINK_NOFOLLOW).map_err(|e| HelperError::io(".", e))?;
    #[allow(clippy::useless_conversion)] // reviewed: st_dev/st_ino widths differ by target
    Ok((u64::from(st.st_dev), u64::from(st.st_ino)))
}

impl Level {
    fn open(fd: OwnedFd, name: OsString) -> Result<Self, HelperError> {
        let mut pending = list_dir(fd.as_fd())?;
        pending.reverse();
        let id = dir_id(fd.as_fd())?;
        Ok(Self {
            name,
            fd: Some(fd),
            pending,
            id,
        })
    }
}

/// `..` of `child`, refused unless it is `parent` (recorded `id`): a
/// level moved out of its parent during the walk is never followed.
fn reopen_parent(child: BorrowedFd<'_>, parent: &mut Level) -> Result<(), HelperError> {
    let fd = openat(child, "..", DIR_FLAGS, Mode::empty()).map_err(|e| HelperError::io("..", e))?;
    if dir_id(fd.as_fd())? != parent.id {
        return Err(HelperError::Refused(format!(
            "{} moved while removing",
            parent.name.to_string_lossy()
        )));
    }
    parent.fd = Some(fd);
    Ok(())
}

/// Open the last level of `stack` again by walking names down from its
/// nearest open ancestor (or from `dir`), checking every reopened level
/// against its recorded `id` and keeping the fds of the last
/// [`REMOVE_MAX_OPEN_DIRS`] levels so the next pops need no walk.
fn reopen_last(dir: BorrowedFd<'_>, stack: &mut [Level]) -> Result<(), HelperError> {
    let Some(last) = stack.len().checked_sub(1) else {
        return Ok(());
    };
    if stack[last].fd.is_some() {
        return Ok(());
    }
    let first = stack[..last]
        .iter()
        .rposition(|l| l.fd.is_some())
        .map_or(0, |i| i + 1);
    let keep_from = (last + 1).saturating_sub(REMOVE_MAX_OPEN_DIRS);
    let mut walking: Option<OwnedFd> = None;
    for k in first..=last {
        let fd = {
            let parent = match k.checked_sub(1) {
                None => dir,
                Some(p) => match (&stack[p].fd, &walking) {
                    (Some(fd), _) | (None, Some(fd)) => fd.as_fd(),
                    (None, None) => {
                        return Err(HelperError::Refused(format!(
                            "{} lost its parent while removing",
                            stack[k].name.to_string_lossy()
                        )))
                    }
                },
            };
            open_dir_nofollow(parent, &stack[k].name)?
        };
        if dir_id(fd.as_fd())? != stack[k].id {
            return Err(HelperError::Refused(format!(
                "{} moved while removing",
                stack[k].name.to_string_lossy()
            )));
        }
        if k >= keep_from {
            stack[k].fd = Some(fd);
            walking = None;
        } else {
            walking = Some(fd);
        }
    }
    Ok(())
}

/// Remove `dir/name` recursively without ever following a symlink
/// (symlinks are unlinked, not traversed). Missing is fine.
///
/// Iterative, with at most [`REMOVE_MAX_OPEN_DIRS`] directory fds open
/// (plus one while one is opened again): a tree of any depth goes. The
/// caller makes sure nothing writes into the tree meanwhile (the site
/// unit is stopped); a directory swapped for a symlink is refused, never
/// followed.
pub fn remove_tree_at(dir: BorrowedFd<'_>, name: &OsStr) -> Result<(), HelperError> {
    match kind_at(dir, name)? {
        None => return Ok(()),
        Some(Kind::Dir) => {}
        Some(_) => {
            return unlinkat(dir, name, UnlinkatFlags::NoRemoveDir)
                .map_err(|e| HelperError::io(name.to_string_lossy(), e))
        }
    }
    let mut stack = vec![Level::open(
        open_dir_nofollow(dir, name)?,
        name.to_os_string(),
    )?];
    while let Some(top) = stack.last_mut() {
        if let Some(entry) = top.pending.pop() {
            reopen_last(dir, &mut stack)?;
            let parent = match stack.last().and_then(|l| l.fd.as_ref()) {
                Some(fd) => fd.as_fd(),
                None => {
                    return Err(HelperError::Refused(
                        "directory fd lost while removing".into(),
                    ))
                }
            };
            match kind_at(parent, &entry)? {
                None => {}
                Some(Kind::Dir) => {
                    let level = Level::open(open_dir_nofollow(parent, &entry)?, entry)?;
                    // Keep only the fds of the last REMOVE_MAX_OPEN_DIRS levels.
                    if let Some(l) = stack
                        .len()
                        .checked_sub(REMOVE_MAX_OPEN_DIRS)
                        .and_then(|i| stack.get_mut(i))
                    {
                        l.fd = None;
                    }
                    stack.push(level);
                }
                Some(_) => unlinkat(parent, entry.as_os_str(), UnlinkatFlags::NoRemoveDir)
                    .map_err(|e| HelperError::io(entry.to_string_lossy(), e))?,
            }
        } else {
            let Some(done) = stack.pop() else { break };
            if let (Some(parent), Some(fd)) = (stack.last_mut(), done.fd.as_ref()) {
                if parent.fd.is_none() {
                    reopen_parent(fd.as_fd(), parent)?;
                }
            }
            drop(done.fd);
            reopen_last(dir, &mut stack)?;
            let parent = match stack.last() {
                None => dir,
                Some(l) => match &l.fd {
                    Some(fd) => fd.as_fd(),
                    None => {
                        return Err(HelperError::Refused(
                            "directory fd lost while removing".into(),
                        ))
                    }
                },
            };
            unlinkat(parent, done.name.as_os_str(), UnlinkatFlags::RemoveDir)
                .map_err(|e| HelperError::io(done.name.to_string_lossy(), e))?;
        }
    }
    Ok(())
}

/// Entry names of an open directory (no `.`/`..`), sorted.
pub fn list_dir(dir: BorrowedFd<'_>) -> Result<Vec<OsString>, HelperError> {
    let fd = openat(dir, ".", DIR_FLAGS, Mode::empty()).map_err(|e| HelperError::io(".", e))?;
    let mut d = nix::dir::Dir::from_fd(fd).map_err(|e| HelperError::io("readdir", e))?;
    let mut names = Vec::new();
    for entry in d.iter() {
        let entry = entry.map_err(|e| HelperError::io("readdir", e))?;
        let b = entry.file_name().to_bytes();
        if b == b"." || b == b".." {
            continue;
        }
        names.push(OsStr::from_bytes(b).to_os_string());
    }
    names.sort();
    Ok(names)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn walk_refuses_symlinked_component() {
        let dir = tempfile::tempdir().expect("tempdir");
        std::fs::create_dir_all(dir.path().join("real/inner")).expect("mkdir");
        std::os::unix::fs::symlink(dir.path().join("real"), dir.path().join("link"))
            .expect("symlink");
        let root = open_root(dir.path()).expect("root");
        walk_nofollow(root.as_fd(), &["real", "inner"]).expect("real path");
        let err = walk_nofollow(root.as_fd(), &["link", "inner"]).expect_err("symlink");
        assert!(matches!(err, HelperError::Refused(_)), "{err:?}");
    }

    #[test]
    fn write_atomic_refuses_symlinked_target() {
        let dir = tempfile::tempdir().expect("tempdir");
        let victim = dir.path().join("victim");
        std::fs::write(&victim, b"keep").expect("write");
        std::os::unix::fs::symlink(&victim, dir.path().join("env")).expect("symlink");
        let root = open_root(dir.path()).expect("root");
        let own = crate::helper::Recording::new();
        let err = write_atomic(
            &own,
            root.as_fd(),
            OsStr::new("env"),
            &dir.path().join("env"),
            b"x",
            0,
            0,
            0o600,
        )
        .expect_err("symlink target");
        assert!(matches!(err, HelperError::Refused(_)), "{err:?}");
        assert_eq!(std::fs::read(&victim).expect("read"), b"keep");
        assert_eq!(list_dir(root.as_fd()).expect("ls").len(), 2, "no temp left");
    }

    #[test]
    fn remove_tree_unlinks_symlinks_without_following() {
        let dir = tempfile::tempdir().expect("tempdir");
        let outside = dir.path().join("outside");
        std::fs::create_dir_all(&outside).expect("mkdir");
        std::fs::write(outside.join("keep"), b"x").expect("write");
        std::fs::create_dir_all(dir.path().join("tree/sub")).expect("mkdir");
        std::os::unix::fs::symlink(&outside, dir.path().join("tree/sub/link")).expect("symlink");
        let root = open_root(dir.path()).expect("root");
        remove_tree_at(root.as_fd(), OsStr::new("tree")).expect("remove");
        assert!(!dir.path().join("tree").exists());
        assert!(outside.join("keep").is_file(), "symlink target untouched");
        remove_tree_at(root.as_fd(), OsStr::new("tree")).expect("missing is fine");
    }

    /// `depth` nested `d` directories under `root/name`, built fd by fd
    /// (the path is longer than PATH_MAX), with a file and an empty
    /// sibling directory at every `every`-th level.
    fn deep_tree(root: BorrowedFd<'_>, name: &str, depth: usize, every: usize) {
        let mode = Mode::from_bits_truncate(0o755);
        mkdirat(root, name, mode).expect("mkdir top");
        let mut cur = open_dir_nofollow(root, OsStr::new(name)).expect("open top");
        for level in 0..depth {
            if every > 0 && level % every == 0 {
                drop(create_new(cur.as_fd(), OsStr::new("f")).expect("file"));
                mkdirat(cur.as_fd(), "e", mode).expect("mkdir sibling");
            }
            mkdirat(cur.as_fd(), "d", mode).expect("mkdir");
            cur = open_dir_nofollow(cur.as_fd(), OsStr::new("d")).expect("open");
        }
    }

    #[test]
    fn remove_tree_of_2000_levels() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = open_root(dir.path()).expect("root");
        deep_tree(root.as_fd(), "tree", 2000, 0);
        remove_tree_at(root.as_fd(), OsStr::new("tree")).expect("remove");
        assert_eq!(list_dir(root.as_fd()).expect("ls"), Vec::<OsString>::new());
    }

    #[test]
    fn remove_deep_tree_with_entries_on_many_levels() {
        // Siblings left pending on levels whose fds were dropped must be
        // found again when the walk comes back up.
        let dir = tempfile::tempdir().expect("tempdir");
        let root = open_root(dir.path()).expect("root");
        deep_tree(root.as_fd(), "tree", 3 * REMOVE_MAX_OPEN_DIRS + 7, 5);
        std::fs::write(dir.path().join("keep"), b"x").expect("write");
        remove_tree_at(root.as_fd(), OsStr::new("tree")).expect("remove");
        assert_eq!(
            list_dir(root.as_fd()).expect("ls"),
            vec![OsString::from("keep")]
        );
    }

    #[test]
    fn remove_tree_of_a_plain_file() {
        let dir = tempfile::tempdir().expect("tempdir");
        std::fs::write(dir.path().join("f"), b"x").expect("write");
        let root = open_root(dir.path()).expect("root");
        remove_tree_at(root.as_fd(), OsStr::new("f")).expect("remove");
        assert!(!dir.path().join("f").exists());
    }

    #[test]
    fn walk_nofollow_opt_distinguishes_missing_from_other_errors() {
        use std::os::unix::fs::PermissionsExt as _;

        let dir = tempfile::tempdir().expect("tempdir");
        let root = open_root(dir.path()).expect("root");
        assert!(walk_nofollow_opt(root.as_fd(), &["missing", "sub"])
            .expect("missing")
            .is_none());

        std::fs::create_dir_all(dir.path().join("real/sub")).expect("mkdir");
        assert!(walk_nofollow_opt(root.as_fd(), &["real", "sub"])
            .expect("present")
            .is_some());

        std::os::unix::fs::symlink(dir.path().join("real"), dir.path().join("link"))
            .expect("symlink");
        let err = walk_nofollow_opt(root.as_fd(), &["link", "sub"]).expect_err("symlink");
        assert!(matches!(err, HelperError::Refused(_)), "{err:?}");

        if !nix::unistd::geteuid().is_root() {
            let locked = dir.path().join("locked");
            std::fs::create_dir_all(locked.join("sub")).expect("mkdir");
            std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o000)).expect("000");
            let res = walk_nofollow_opt(root.as_fd(), &["locked", "sub"]);
            std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o755)).expect("755");
            let err = res.expect_err("EACCES");
            assert!(matches!(err, HelperError::Io(..)), "{err:?}");
        }
    }

    #[test]
    fn reopen_last_refuses_swapped_intermediate_level() {
        let dir = tempfile::tempdir().expect("tempdir");
        std::fs::create_dir_all(dir.path().join("a/b/c")).expect("mkdir tree");
        std::fs::create_dir_all(dir.path().join("decoy/c")).expect("mkdir decoy");
        let root = open_root(dir.path()).expect("root");

        let fd_a = open_dir_nofollow(root.as_fd(), OsStr::new("a")).expect("open a");
        let fd_b = open_dir_nofollow(fd_a.as_fd(), OsStr::new("b")).expect("open b");
        let fd_c = open_dir_nofollow(fd_b.as_fd(), OsStr::new("c")).expect("open c");
        let mut stack = vec![
            Level::open(fd_a, OsString::from("a")).expect("level a"),
            Level::open(fd_b, OsString::from("b")).expect("level b"),
            Level::open(fd_c, OsString::from("c")).expect("level c"),
        ];

        // Drop every fd so `reopen_last` walks down from `root` by name.
        for level in &mut stack {
            level.fd = None;
        }
        // Unchanged tree reopens cleanly.
        reopen_last(root.as_fd(), &mut stack).expect("unchanged tree");
        assert!(stack[2].fd.is_some());

        // Drop fds again, then swap `a/b` for a different directory that also contains `c`.
        for level in &mut stack {
            level.fd = None;
        }
        std::fs::rename(dir.path().join("a/b"), dir.path().join("orig_b")).expect("move orig b");
        std::fs::rename(dir.path().join("decoy"), dir.path().join("a/b")).expect("swap decoy");

        let err = reopen_last(root.as_fd(), &mut stack).expect_err("swapped intermediate dir");
        assert!(
            matches!(&err, HelperError::Refused(msg) if msg.contains("moved while removing")),
            "{err:?}"
        );
        assert!(stack[1].fd.is_none(), "swapped level not stored");
        assert!(stack[2].fd.is_none(), "leaf below swapped level not opened");
    }

    #[test]
    fn reopen_last_refuses_swapped_leaf_level() {
        let dir = tempfile::tempdir().expect("tempdir");
        std::fs::create_dir_all(dir.path().join("a/b/c")).expect("mkdir tree");
        std::fs::create_dir_all(dir.path().join("decoy_c")).expect("mkdir decoy");
        let root = open_root(dir.path()).expect("root");

        let fd_a = open_dir_nofollow(root.as_fd(), OsStr::new("a")).expect("open a");
        let fd_b = open_dir_nofollow(fd_a.as_fd(), OsStr::new("b")).expect("open b");
        let fd_c = open_dir_nofollow(fd_b.as_fd(), OsStr::new("c")).expect("open c");
        let mut stack = vec![
            Level::open(fd_a, OsString::from("a")).expect("level a"),
            Level::open(fd_b, OsString::from("b")).expect("level b"),
            Level::open(fd_c, OsString::from("c")).expect("level c"),
        ];

        // Keep `a` open so `reopen_last` walks from an open ancestor (`first > 0`).
        stack[1].fd = None;
        stack[2].fd = None;
        std::fs::rename(dir.path().join("a/b/c"), dir.path().join("orig_c")).expect("move orig c");
        std::fs::rename(dir.path().join("decoy_c"), dir.path().join("a/b/c")).expect("swap decoy");

        let err = reopen_last(root.as_fd(), &mut stack).expect_err("swapped leaf dir");
        assert!(
            matches!(&err, HelperError::Refused(msg) if msg.contains("moved while removing")),
            "{err:?}"
        );
        assert!(stack[2].fd.is_none(), "swapped leaf not stored");
    }
}
