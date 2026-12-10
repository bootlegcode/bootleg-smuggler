//! The optional apply backend. Do not fall back to pathname-based writes on
//! systems that cannot enforce the Linux mount/descriptor invariants.
use bootleg_core::sync::{ApplyStatus, Change};
use std::{path::Path, sync::atomic::AtomicBool};

#[cfg(not(target_os = "linux"))]
pub(crate) struct Root;
#[cfg(not(target_os = "linux"))]
impl Root {
    pub fn open(_: &Path) -> std::io::Result<Self> {
        Err(std::io::ErrorKind::Unsupported.into())
    }
    pub fn apply(&self, _: &[Change], _: bool, _: &AtomicBool) -> ApplyStatus {
        ApplyStatus::Rejected
    }
}

#[cfg(target_os = "linux")]
pub(crate) use linux::Root;

#[cfg(target_os = "linux")]
mod linux {
    use super::*;
    use bootleg_core::sync::valid_changes;
    use rustix::{
        fs::{self, AtFlags, FileType, Mode, OFlags, ResolveFlags},
        io::Errno,
    };
    use sha2::{Digest, Sha256};
    use std::{
        collections::BTreeMap,
        fs::File,
        io::{Read, Write},
        os::fd::{AsRawFd, OwnedFd},
        sync::{Mutex, atomic::Ordering},
    };

    const CONFINED: ResolveFlags = ResolveFlags::BENEATH
        .union(ResolveFlags::NO_SYMLINKS)
        .union(ResolveFlags::NO_XDEV);
    const DIRECTORY: OFlags = OFlags::PATH.union(OFlags::DIRECTORY).union(OFlags::CLOEXEC);
    const NEW_MODE: Mode = Mode::RUSR.union(Mode::WUSR);
    // Keep originals only for currently overlaid paths, never send them to the relay.
    const MAX_ORIGINAL_BYTES: usize = 1024 * 1024;
    #[derive(Clone)]
    struct OverlayFile {
        original: Option<String>,
        current: Option<String>,
    }
    type Overlay = BTreeMap<String, OverlayFile>;
    pub(crate) struct Root(OwnedFd, Mutex<Option<Overlay>>);

    fn digest(text: &str) -> String {
        format!("{:x}", Sha256::digest(text.as_bytes()))
    }
    fn original_hash(file: &OverlayFile) -> Option<String> {
        file.original.as_deref().map(digest)
    }

    fn fd_path(fd: &OwnedFd) -> String {
        format!("/proc/self/fd/{}", fd.as_raw_fd())
    }
    fn temp(parent: &OwnedFd) -> rustix::io::Result<OwnedFd> {
        fs::openat2(
            parent,
            ".",
            OFlags::TMPFILE | OFlags::WRONLY | OFlags::CLOEXEC,
            NEW_MODE,
            CONFINED,
        )
    }
    impl Root {
        pub fn open(path: &Path) -> std::io::Result<Self> {
            let fd = fs::openat2(
                fs::CWD,
                path,
                DIRECTORY,
                Mode::empty(),
                ResolveFlags::NO_SYMLINKS,
            )?;
            let fdinfo = std::fs::read_to_string(format!("/proc/self/fdinfo/{}", fd.as_raw_fd()))?;
            let id = fdinfo
                .lines()
                .find_map(|line| line.strip_prefix("mnt_id:\t"))
                .ok_or(std::io::ErrorKind::Unsupported)?;
            let mountinfo = std::fs::read_to_string("/proc/self/mountinfo")?;
            let actual = std::fs::read_link(fd_path(&fd))?;
            // Require the root of a dedicated tmpfs, not a bind-mounted subtree.
            // A concurrent rename cannot move any held parent out of this filesystem.
            // Unusual escaped mountpoint names are deliberately not supported.
            let dedicated = mountinfo.lines().any(|line| {
                let Some((mount, details)) = line.split_once(" - ") else {
                    return false;
                };
                let mut fields = mount.split_ascii_whitespace();
                fields.next() == Some(id)
                    && fields.nth(2) == Some("/")
                    && fields
                        .next()
                        .is_some_and(|point| point != "/" && actual.as_os_str() == point)
                    && details.split_ascii_whitespace().next() == Some("tmpfs")
            });
            if !dedicated {
                return Err(std::io::ErrorKind::Unsupported.into());
            }
            temp(&fd)?; // fail closed if read-only, unwritable, or openat2 is blocked
            Ok(Self(fd, Mutex::new(Some(Overlay::new()))))
        }

        pub fn apply(&self, changes: &[Change], overlay: bool, stop: &AtomicBool) -> ApplyStatus {
            let Ok(mut state) = self.1.lock() else {
                return ApplyStatus::Rejected;
            };
            if !overlay {
                if state.as_ref().is_some_and(|files| !files.is_empty()) {
                    return ApplyStatus::Rejected;
                }
                let status = self.apply_changes(changes, stop);
                if !matches!(status, ApplyStatus::Rejected) {
                    *state = None;
                }
                return status;
            }
            let Some(previous) = state.as_ref() else {
                return ApplyStatus::Rejected;
            };
            let Ok((next, actions)) = self.overlay_plan(previous, changes, stop) else {
                return ApplyStatus::Rejected;
            };
            let status = if actions.is_empty() {
                ApplyStatus::Applied
            } else {
                self.apply_changes(&actions, stop)
            };
            match status {
                ApplyStatus::Applied => *state = Some(next),
                ApplyStatus::Unknown => *state = None,
                ApplyStatus::Rejected => {}
            }
            status
        }

        fn overlay_plan(
            &self,
            previous: &Overlay,
            changes: &[Change],
            stop: &AtomicBool,
        ) -> rustix::io::Result<(Overlay, Vec<Change>)> {
            if !changes.is_empty() && !valid_changes(changes) {
                return Err(Errno::INVAL);
            }
            let mut budget = MAX_ORIGINAL_BYTES;
            let mut next = Overlay::new();
            let mut actions = Vec::new();
            for change in changes {
                let path = change.path();
                let (original, current) = if let Some(file) = previous.get(path) {
                    if original_hash(file).as_deref() != change.expected() {
                        return Err(Errno::STALE);
                    }
                    if let Some(text) = &file.original {
                        budget = budget.checked_sub(text.len()).ok_or(Errno::FBIG)?;
                    }
                    (file.original.clone(), file.current.clone())
                } else {
                    let original =
                        self.inspect(path, change.expected(), stop, Some(&mut budget))?;
                    (original, change.expected().map(str::to_owned))
                };
                let desired = match change {
                    Change::Put { text, .. } => Some(text.as_str()),
                    Change::Delete { .. } => None,
                };
                let hash = desired.map(digest);
                self.transition(path, current, desired, hash.as_deref(), stop, &mut actions)?;
                next.insert(
                    path.to_owned(),
                    OverlayFile {
                        original,
                        current: hash,
                    },
                );
            }
            for (path, file) in previous
                .iter()
                .filter(|(path, _)| !next.contains_key(*path))
            {
                self.transition(
                    path,
                    file.current.clone(),
                    file.original.as_deref(),
                    original_hash(file).as_deref(),
                    stop,
                    &mut actions,
                )?;
            }
            check_stop(stop)?;
            Ok((next, actions))
        }

        fn transition(
            &self,
            path: &str,
            current: Option<String>,
            desired: Option<&str>,
            hash: Option<&str>,
            stop: &AtomicBool,
            actions: &mut Vec<Change>,
        ) -> rustix::io::Result<()> {
            if current.as_deref() == hash {
                self.inspect(path, hash, stop, None)?;
            } else if let Some(text) = desired {
                actions.push(Change::Put {
                    path: path.to_owned(),
                    expected_sha256: current,
                    text: text.to_owned(),
                });
            } else {
                actions.push(Change::Delete {
                    path: path.to_owned(),
                    expected_sha256: current.ok_or(Errno::INVAL)?,
                });
            }
            Ok(())
        }

        fn inspect(
            &self,
            path: &str,
            expected: Option<&str>,
            stop: &AtomicBool,
            budget: Option<&mut usize>,
        ) -> rustix::io::Result<Option<String>> {
            check_stop(stop)?;
            let (dir, name) = path.rsplit_once('/').unwrap_or((".", path));
            let parent = fs::openat2(&self.0, dir, DIRECTORY, Mode::empty(), CONFINED)?;
            inspect(&parent, name, expected, stop, budget)
        }

        fn apply_changes(&self, changes: &[Change], stop: &AtomicBool) -> ApplyStatus {
            if !valid_changes(changes) {
                return ApplyStatus::Rejected;
            }
            let prepared = changes
                .iter()
                .map(|change| {
                    check_stop(stop)?;
                    let (dir, name) = change
                        .path()
                        .rsplit_once('/')
                        .unwrap_or((".", change.path()));
                    let parent = fs::openat2(&self.0, dir, DIRECTORY, Mode::empty(), CONFINED)?;
                    verify(&parent, name, change.expected(), stop)?;
                    let staged = if let Change::Put { text, .. } = change {
                        let mut file = File::from(temp(&parent)?);
                        file.write_all(text.as_bytes()).map_err(|_| Errno::IO)?;
                        Some(file)
                    } else {
                        None
                    };
                    Ok::<_, Errno>((dir, name, parent, staged, change.expected()))
                })
                .collect::<rustix::io::Result<Vec<_>>>();
            let Ok(prepared) = prepared else {
                return ApplyStatus::Rejected;
            };
            let mut changed = false;
            for (dir, name, parent, staged, expected) in prepared {
                let result = (|| {
                    check_stop(stop)?;
                    let current = fs::openat2(&self.0, dir, DIRECTORY, Mode::empty(), CONFINED)?;
                    if !same_inode(&fs::fstat(&parent)?, &fs::fstat(&current)?) {
                        return Err(Errno::STALE);
                    }
                    verify(&current, name, expected, stop)?;
                    // Re-resolve after hashing, which can take time. The pinned
                    // mount still confines the final name syscall if a parent moves.
                    let resolved = fs::openat2(&self.0, dir, DIRECTORY, Mode::empty(), CONFINED)?;
                    if !same_inode(&fs::fstat(&current)?, &fs::fstat(&resolved)?) {
                        return Err(Errno::STALE);
                    }
                    check_stop(stop)?;
                    if let Some(staged) = staged {
                        let source = format!("/proc/self/fd/{}", staged.as_raw_fd());
                        if expected.is_none() {
                            // linkat cannot overwrite a path that appeared after validation.
                            fs::linkat(fs::CWD, source, &current, name, AtFlags::SYMLINK_FOLLOW)?;
                        } else {
                            let temporary =
                                format!(".bootleg-sync-{:032x}", rand::random::<u128>());
                            fs::linkat(
                                fs::CWD,
                                source,
                                &current,
                                &temporary,
                                AtFlags::SYMLINK_FOLLOW,
                            )?;
                            if let Err(error) = check_stop(stop)
                                .and_then(|()| fs::renameat(&current, &temporary, &current, name))
                            {
                                // Even if cleanup succeeds, staging became visible.
                                changed = true;
                                let _ = fs::unlinkat(&current, &temporary, AtFlags::empty());
                                return Err(error);
                            }
                        }
                    } else {
                        fs::unlinkat(&current, name, AtFlags::empty())?;
                    }
                    Ok(())
                })();
                if result.is_err() {
                    return if changed {
                        ApplyStatus::Unknown
                    } else {
                        ApplyStatus::Rejected
                    };
                }
                changed = true;
            }
            ApplyStatus::Applied
        }
    }

    fn check_stop(stop: &AtomicBool) -> rustix::io::Result<()> {
        if stop.load(Ordering::Acquire) {
            Err(Errno::CANCELED)
        } else {
            Ok(())
        }
    }
    fn same_inode(a: &fs::Stat, b: &fs::Stat) -> bool {
        a.st_ino == b.st_ino && a.st_dev == b.st_dev
    }
    fn unchanged(a: &fs::Stat, b: &fs::Stat) -> bool {
        same_inode(a, b)
            && a.st_mode == b.st_mode
            && a.st_nlink == b.st_nlink
            && a.st_size == b.st_size
            && a.st_ctime == b.st_ctime
            && a.st_ctime_nsec == b.st_ctime_nsec
            && a.st_mtime == b.st_mtime
            && a.st_mtime_nsec == b.st_mtime_nsec
    }
    fn verify(
        parent: &OwnedFd,
        name: &str,
        expected: Option<&str>,
        stop: &AtomicBool,
    ) -> rustix::io::Result<()> {
        inspect(parent, name, expected, stop, None).map(|_| ())
    }
    fn inspect(
        parent: &OwnedFd,
        name: &str,
        expected: Option<&str>,
        stop: &AtomicBool,
        mut budget: Option<&mut usize>,
    ) -> rustix::io::Result<Option<String>> {
        let target = fs::openat2(
            parent,
            name,
            OFlags::PATH | OFlags::CLOEXEC,
            Mode::empty(),
            CONFINED,
        );
        let Some(expected) = expected else {
            return if matches!(target, Err(Errno::NOENT)) {
                Ok(None)
            } else {
                Err(Errno::EXIST)
            };
        };
        let target = target?;
        let before = fs::fstat(&target)?;
        if FileType::from_raw_mode(before.st_mode) != FileType::RegularFile || before.st_nlink != 1
        {
            return Err(Errno::INVAL);
        }
        // Reopen the verified regular inode, never a substituted FIFO, device or symlink.
        let mut file = File::from(fs::open(
            fd_path(&target),
            OFlags::RDONLY | OFlags::CLOEXEC,
            Mode::empty(),
        )?);
        let mut hash = Sha256::new();
        let mut contents = budget.as_ref().map(|_| Vec::new());
        let mut block = [0; 16 * 1024];
        loop {
            check_stop(stop)?;
            let count = file.read(&mut block).map_err(|_| Errno::IO)?;
            if count == 0 {
                break;
            }
            hash.update(&block[..count]);
            if let Some(remaining) = budget.as_deref_mut() {
                *remaining = remaining.checked_sub(count).ok_or(Errno::FBIG)?;
                contents
                    .as_mut()
                    .unwrap()
                    .extend_from_slice(&block[..count]);
            }
        }
        if format!("{:x}", hash.finalize()) != expected
            || !unchanged(
                &before,
                &fs::statat(parent, name, AtFlags::SYMLINK_NOFOLLOW)?,
            )
        {
            return Err(Errno::STALE);
        }
        contents
            .map(|bytes| String::from_utf8(bytes).map_err(|_| Errno::INVAL))
            .transpose()
    }
}
