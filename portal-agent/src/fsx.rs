//! Directory handles: every step is relative to an open directory and refuses symbolic
//! links.
//!
//! The agent is root and works in places ordinary users can write to (a volume on the NAS,
//! a home directory). A path that is resolved again for every call can be swapped for a
//! link to `/etc` between two calls; a held descriptor cannot.

use std::ffi::{CStr, CString, OsStr, OsString};
use std::fs::File;
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::path::Path;

/// `NFS_SUPER_MAGIC`.
const NFS_MAGIC: i64 = 0x6969;

pub struct Dir(OwnedFd);

/// Owner, group and permission bits (including setuid, setgid and sticky).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Meta {
    pub uid: u32,
    pub gid: u32,
    pub mode: u32,
}

fn cstr(s: &OsStr) -> io::Result<CString> {
    CString::new(s.as_bytes()).map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "NUL in a file name"))
}

/// One path component: not empty, no `/`, not `.` or `..`.
fn component(name: &OsStr) -> io::Result<CString> {
    let b = name.as_bytes();
    if b.is_empty() || b == b"." || b == b".." || b.contains(&b'/') {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("{name:?} is not a single path component"),
        ));
    }
    cstr(name)
}

fn check(ret: libc::c_int) -> io::Result<libc::c_int> {
    if ret < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(ret)
    }
}

impl Dir {
    /// Opens a directory by path. For places only root controls (a mount point, `/etc`).
    pub fn open(path: &Path) -> io::Result<Self> {
        let p = cstr(path.as_os_str())?;
        // SAFETY: `p` is a valid NUL terminated string; the descriptor is owned from here on.
        let fd = check(unsafe { libc::open(p.as_ptr(), libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC) })?;
        Ok(Self(unsafe { OwnedFd::from_raw_fd(fd) }))
    }

    /// Like [`Dir::open`], but the last component must not be a symbolic link.
    pub fn open_nofollow(path: &Path) -> io::Result<Self> {
        let p = cstr(path.as_os_str())?;
        let flags = libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC | libc::O_NOFOLLOW;
        // SAFETY: as in `open`.
        let fd = check(unsafe { libc::open(p.as_ptr(), flags) })?;
        Ok(Self(unsafe { OwnedFd::from_raw_fd(fd) }))
    }

    /// A directory directly inside this one. Fails when the entry is a symbolic link or
    /// anything else that is not a directory.
    pub fn child(&self, name: &OsStr) -> io::Result<Self> {
        let n = component(name)?;
        let flags = libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC | libc::O_NOFOLLOW;
        // SAFETY: the descriptor is open, `n` is a valid C string.
        let fd = check(unsafe { libc::openat(self.0.as_raw_fd(), n.as_ptr(), flags) })?;
        Ok(Self(unsafe { OwnedFd::from_raw_fd(fd) }))
    }

    /// `true` when the directory was created, `false` when the name already existed.
    pub fn mkdir(&self, name: &OsStr, mode: u32) -> io::Result<bool> {
        let n = component(name)?;
        // SAFETY: as above.
        match check(unsafe { libc::mkdirat(self.0.as_raw_fd(), n.as_ptr(), mode as libc::mode_t) }) {
            Ok(_) => Ok(true),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => Ok(false),
            Err(e) => Err(e),
        }
    }

    pub fn meta(&self) -> io::Result<Meta> {
        // SAFETY: `st` is written by fstat before it is read.
        let st = unsafe {
            let mut st = std::mem::zeroed::<libc::stat>();
            check(libc::fstat(self.0.as_raw_fd(), &mut st))?;
            st
        };
        Ok(Meta {
            uid: st.st_uid,
            gid: st.st_gid,
            mode: st.st_mode & 0o7777,
        })
    }

    pub fn chown(&self, uid: u32, gid: u32) -> io::Result<()> {
        // SAFETY: plain system call on an open descriptor.
        check(unsafe { libc::fchown(self.0.as_raw_fd(), uid, gid) }).map(drop)
    }

    pub fn chmod(&self, mode: u32) -> io::Result<()> {
        // SAFETY: plain system call on an open descriptor.
        check(unsafe { libc::fchmod(self.0.as_raw_fd(), mode as libc::mode_t) }).map(drop)
    }

    /// Whether this directory is on an NFS mount.
    pub fn is_nfs(&self) -> io::Result<bool> {
        // SAFETY: `st` is written by fstatfs before it is read.
        let st = unsafe {
            let mut st = std::mem::zeroed::<libc::statfs>();
            check(libc::fstatfs(self.0.as_raw_fd(), &mut st))?;
            st
        };
        Ok(st.f_type as i64 == NFS_MAGIC)
    }

    /// A new file in this directory; fails when the name exists, link or not.
    pub fn create(&self, name: &OsStr, mode: u32) -> io::Result<File> {
        let n = component(name)?;
        let flags = libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL | libc::O_NOFOLLOW | libc::O_CLOEXEC;
        // SAFETY: as above; the mode is passed as the variadic argument open expects.
        let fd = check(unsafe { libc::openat(self.0.as_raw_fd(), n.as_ptr(), flags, mode as libc::c_uint) })?;
        Ok(unsafe { File::from_raw_fd(fd) })
    }

    /// Reads a regular file in this directory without following a link.
    pub fn read(&self, name: &OsStr) -> io::Result<Vec<u8>> {
        let n = component(name)?;
        let flags = libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_CLOEXEC;
        // SAFETY: as above.
        let fd = check(unsafe { libc::openat(self.0.as_raw_fd(), n.as_ptr(), flags) })?;
        let mut out = Vec::new();
        io::Read::read_to_end(&mut unsafe { File::from_raw_fd(fd) }, &mut out)?;
        Ok(out)
    }

    pub fn rename(&self, from: &OsStr, to: &OsStr) -> io::Result<()> {
        let (a, b) = (component(from)?, component(to)?);
        let fd = self.0.as_raw_fd();
        // SAFETY: both names are valid C strings relative to the same open directory.
        check(unsafe { libc::renameat(fd, a.as_ptr(), fd, b.as_ptr()) }).map(drop)
    }

    /// Removes a file; a name that is not there is fine.
    pub fn unlink(&self, name: &OsStr) -> io::Result<()> {
        let n = component(name)?;
        // SAFETY: as above.
        match check(unsafe { libc::unlinkat(self.0.as_raw_fd(), n.as_ptr(), 0) }) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
            _ => Ok(()),
        }
    }

    /// Makes what was created or renamed in this directory durable.
    pub fn sync(&self) -> io::Result<()> {
        // SAFETY: plain system call on an open descriptor.
        check(unsafe { libc::fsync(self.0.as_raw_fd()) }).map(drop)
    }

    /// Writes `data` to `name` so that readers see either the old file or the new one:
    /// temporary file, fsync, rename.
    pub fn replace(&self, name: &OsStr, data: &[u8], meta: Meta) -> io::Result<()> {
        let mut tmp_name = OsStr::new(".").to_os_string();
        tmp_name.push(name);
        tmp_name.push(format!(".tmp{}", std::process::id()));
        self.unlink(&tmp_name)?;
        let result = (|| {
            // Private until it has its final owner and mode.
            let mut f = self.create(&tmp_name, 0o600)?;
            match std::os::unix::fs::fchown(&f, Some(meta.uid), Some(meta.gid)) {
                // Not root (a test, a dry environment): the file stays ours.
                Err(e) if e.kind() == io::ErrorKind::PermissionDenied => {}
                other => other?,
            }
            io::Write::write_all(&mut f, data)?;
            // SAFETY: plain system call on the file we just created.
            check(unsafe { libc::fchmod(f.as_raw_fd(), meta.mode as libc::mode_t) })?;
            f.sync_all()?;
            self.rename(&tmp_name, name)
        })();
        if result.is_err() {
            let _ = self.unlink(&tmp_name);
        }
        result?;
        self.sync()
    }
}

/// What a directory entry is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Dir,
    File,
    Symlink,
    Other,
}

/// A directory entry held by descriptor (`O_PATH`, never following a link): what was
/// looked at is what gets changed, whatever happens to the name in the meantime.
pub struct Entry {
    fd: OwnedFd,
    pub meta: Meta,
    pub kind: Kind,
    pub size: u64,
    /// Bytes it takes on disk.
    pub blocks: u64,
    /// Unix seconds.
    pub mtime: i64,
}

impl Entry {
    /// Changes the group of the entry itself; a symbolic link is not followed.
    pub fn chgrp(&self, gid: u32) -> io::Result<()> {
        // SAFETY: an empty path with AT_EMPTY_PATH names the open descriptor.
        check(unsafe {
            libc::fchownat(
                self.fd.as_raw_fd(),
                c"".as_ptr(),
                u32::MAX,
                gid,
                libc::AT_EMPTY_PATH | libc::AT_SYMLINK_NOFOLLOW,
            )
        })
        .map(drop)
    }

    /// Not for symbolic links: they have no mode of their own.
    pub fn chmod(&self, mode: u32) -> io::Result<()> {
        if self.kind == Kind::Symlink {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "a symbolic link has no mode",
            ));
        }
        // fchmod refuses an O_PATH descriptor; its name under /proc leads to the same inode.
        let path = cstr(OsStr::new(&format!("/proc/self/fd/{}", self.fd.as_raw_fd())))?;
        // SAFETY: a valid C string.
        check(unsafe { libc::chmod(path.as_ptr(), mode as libc::mode_t) }).map(drop)
    }

    /// The directory behind the entry, for reading it.
    pub fn into_dir(self) -> io::Result<Dir> {
        let flags = libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC | libc::O_NOFOLLOW;
        // SAFETY: "." relative to the held directory is that directory.
        let fd = check(unsafe { libc::openat(self.fd.as_raw_fd(), c".".as_ptr(), flags) })?;
        Ok(Dir(unsafe { OwnedFd::from_raw_fd(fd) }))
    }
}

impl Dir {
    /// The names in the directory, without `.` and `..`.
    pub fn names(&self) -> io::Result<Vec<OsString>> {
        // fdopendir takes its descriptor over, and a duplicate shares the read position.
        // SAFETY: plain system calls; the stream is closed below on every path.
        unsafe {
            let fd = check(libc::fcntl(self.0.as_raw_fd(), libc::F_DUPFD_CLOEXEC, 0))?;
            let stream = libc::fdopendir(fd);
            if stream.is_null() {
                let e = io::Error::last_os_error();
                libc::close(fd);
                return Err(e);
            }
            libc::rewinddir(stream);
            let mut out = Vec::new();
            let result = loop {
                *libc::__errno_location() = 0;
                let entry = libc::readdir(stream);
                if entry.is_null() {
                    break match *libc::__errno_location() {
                        0 => Ok(()),
                        e => Err(io::Error::from_raw_os_error(e)),
                    };
                }
                let name = CStr::from_ptr((*entry).d_name.as_ptr()).to_bytes();
                if name != b"." && name != b".." {
                    out.push(OsStr::from_bytes(name).to_os_string());
                }
            };
            libc::closedir(stream);
            result.map(|()| out)
        }
    }

    /// Holds `name` without following it, and says what it is.
    pub fn entry(&self, name: &OsStr) -> io::Result<Entry> {
        let n = component(name)?;
        let flags = libc::O_PATH | libc::O_NOFOLLOW | libc::O_CLOEXEC;
        // SAFETY: `n` is a valid C string; `st` is written by fstat before it is read.
        let (fd, st) = unsafe {
            let fd = OwnedFd::from_raw_fd(check(libc::openat(self.0.as_raw_fd(), n.as_ptr(), flags))?);
            let mut st = std::mem::zeroed::<libc::stat>();
            check(libc::fstat(fd.as_raw_fd(), &mut st))?;
            (fd, st)
        };
        Ok(Entry {
            fd,
            meta: Meta {
                uid: st.st_uid,
                gid: st.st_gid,
                mode: st.st_mode & 0o7777,
            },
            kind: match st.st_mode & libc::S_IFMT {
                libc::S_IFDIR => Kind::Dir,
                libc::S_IFREG => Kind::File,
                libc::S_IFLNK => Kind::Symlink,
                _ => Kind::Other,
            },
            size: st.st_size as u64,
            blocks: (st.st_blocks as u64).saturating_mul(512),
            mtime: st.st_mtime,
        })
    }

    /// Removes the directory `name` of this one; only an empty one.
    pub fn rmdir(&self, name: &OsStr) -> io::Result<()> {
        let n = component(name)?;
        // SAFETY: `n` is a valid C string relative to the open directory.
        check(unsafe { libc::unlinkat(self.0.as_raw_fd(), n.as_ptr(), libc::AT_REMOVEDIR) }).map(drop)
    }

    /// Whether there is anything called `name` here, a dangling link included.
    pub fn has(&self, name: &OsStr) -> io::Result<bool> {
        match self.entry(name) {
            Ok(_) => Ok(true),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
            Err(e) => Err(e),
        }
    }

    /// Moves `from` of this directory to `to` in `target`: one rename, nothing is copied.
    /// The caller makes sure `to` is free; a rename replaces what it finds.
    pub fn rename_into(&self, from: &OsStr, target: &Dir, to: &OsStr) -> io::Result<()> {
        let (a, b) = (component(from)?, component(to)?);
        // SAFETY: both names are valid C strings relative to open directories.
        check(unsafe { libc::renameat(self.0.as_raw_fd(), a.as_ptr(), target.0.as_raw_fd(), b.as_ptr()) }).map(drop)
    }

    /// The file system the directory is on, as the kernel numbers it.
    pub fn dev(&self) -> io::Result<u64> {
        // SAFETY: `st` is written by fstat before it is read.
        let st = unsafe {
            let mut st = std::mem::zeroed::<libc::stat>();
            check(libc::fstat(self.0.as_raw_fd(), &mut st))?;
            st
        };
        Ok(st.st_dev as u64)
    }
}

pub fn is_root() -> bool {
    // SAFETY: geteuid has no preconditions.
    unsafe { libc::geteuid() == 0 }
}

/// An exclusive lock on a file, released when dropped. This is the lock `lckpwdf(3)` takes,
/// so `passwd`, `useradd` and friends wait for the agent and the agent waits for them.
pub struct FileLock(#[allow(dead_code)] File);

impl FileLock {
    pub fn acquire(path: &Path, wait: std::time::Duration) -> io::Result<Self> {
        let file = std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(false)
            .open(path)?;
        let _ = std::fs::set_permissions(path, std::os::unix::fs::PermissionsExt::from_mode(0o600));
        let deadline = std::time::Instant::now() + wait;
        loop {
            // SAFETY: `lock` is a fully initialised flock for a whole-file write lock.
            let ret = unsafe {
                let mut lock = std::mem::zeroed::<libc::flock>();
                lock.l_type = libc::F_WRLCK as libc::c_short;
                lock.l_whence = libc::SEEK_SET as libc::c_short;
                libc::fcntl(file.as_raw_fd(), libc::F_SETLK, &lock)
            };
            if ret == 0 {
                return Ok(Self(file));
            }
            let err = io::Error::last_os_error();
            let busy = matches!(err.raw_os_error(), Some(libc::EACCES) | Some(libc::EAGAIN));
            if !busy || std::time::Instant::now() >= deadline {
                return Err(io::Error::new(err.kind(), format!("lock {}: {err}", path.display())));
            }
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
    }
}

/// Starts a program. A file that was just written can still be open for writing in a process
/// that is between fork and exec (every thread of this one forks), and the kernel does not
/// run it meanwhile ("text file busy"): that passes in a moment, so try again.
pub fn spawn(cmd: &mut std::process::Command) -> io::Result<std::process::Child> {
    let mut tries = 0;
    loop {
        match cmd.spawn() {
            Err(e) if e.raw_os_error() == Some(libc::ETXTBSY) && tries < 50 => {
                tries += 1;
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            other => return other,
        }
    }
}

#[cfg(test)]
pub mod tests {
    use std::os::unix::fs::{symlink, PermissionsExt};
    use std::path::PathBuf;

    use super::*;

    /// A fresh directory under the system's temporary directory, removed when dropped.
    pub struct Tmp(pub PathBuf);

    impl Tmp {
        pub fn new(tag: &str) -> Self {
            static N: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
            let n = N.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!("portal-agent-{tag}-{}-{n}", std::process::id()));
            let _ = std::fs::remove_dir_all(&path);
            std::fs::create_dir_all(&path).unwrap();
            Self(path)
        }
        pub fn path(&self, rel: &str) -> PathBuf {
            self.0.join(rel)
        }
    }

    impl Drop for Tmp {
        fn drop(&mut self) {
            // Directories the tests left without permissions.
            let _ = std::process::Command::new("chmod")
                .arg("-R")
                .arg("u+rwx")
                .arg(&self.0)
                .status();
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn os(s: &str) -> &OsStr {
        OsStr::new(s)
    }

    #[test]
    fn refuses_links_and_paths() {
        let tmp = Tmp::new("fsx");
        std::fs::create_dir(tmp.path("real")).unwrap();
        std::fs::create_dir(tmp.path("target")).unwrap();
        symlink(tmp.path("target"), tmp.path("link")).unwrap();
        std::fs::write(tmp.path("file"), "x").unwrap();
        let dir = Dir::open(&tmp.0).unwrap();
        assert!(dir.child(os("real")).is_ok());
        assert!(
            dir.child(os("link")).is_err(),
            "a link to a directory is not a directory"
        );
        assert!(dir.child(os("file")).is_err());
        assert!(dir.child(os("missing")).is_err());
        for bad in ["", ".", "..", "a/b", "/etc"] {
            assert!(dir.child(os(bad)).is_err(), "{bad}");
            assert!(dir.mkdir(os(bad), 0o755).is_err(), "{bad}");
        }
        assert!(Dir::open_nofollow(&tmp.path("link")).is_err());
        assert!(Dir::open(&tmp.path("link")).is_ok());
        // mkdir reports whether it made the directory
        assert!(dir.mkdir(os("new"), 0o700).unwrap());
        assert!(!dir.mkdir(os("new"), 0o700).unwrap());
        assert!(!dir.mkdir(os("link"), 0o700).unwrap(), "exists, as a link");
        assert!(!dir.is_nfs().unwrap());
    }

    #[test]
    fn replace_is_atomic_and_keeps_the_mode() {
        let tmp = Tmp::new("replace");
        let dir = Dir::open(&tmp.0).unwrap();
        let me = dir.meta().unwrap();
        let meta = Meta { mode: 0o640, ..me };
        dir.replace(os("shadow"), b"one\n", meta).unwrap();
        dir.replace(os("shadow"), b"two\n", meta).unwrap();
        assert_eq!(std::fs::read(tmp.path("shadow")).unwrap(), b"two\n");
        let mode = std::fs::metadata(tmp.path("shadow")).unwrap().permissions().mode() & 0o7777;
        assert_eq!(mode, 0o640);
        assert_eq!(dir.read(os("shadow")).unwrap(), b"two\n");
        // nothing temporary is left behind
        let names: Vec<_> = std::fs::read_dir(&tmp.0)
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(names, [std::ffi::OsString::from("shadow")]);
        // a link planted under the name is replaced, not followed
        std::fs::write(tmp.path("victim"), "untouched").unwrap();
        std::fs::remove_file(tmp.path("shadow")).unwrap();
        symlink(tmp.path("victim"), tmp.path("shadow")).unwrap();
        assert!(dir.read(os("shadow")).is_err());
        dir.replace(os("shadow"), b"three\n", meta).unwrap();
        assert_eq!(std::fs::read(tmp.path("victim")).unwrap(), b"untouched");
        assert_eq!(std::fs::read(tmp.path("shadow")).unwrap(), b"three\n");
        dir.unlink(os("shadow")).unwrap();
        dir.unlink(os("shadow")).unwrap();
    }

    #[test]
    fn lock_excludes_another_process() {
        let tmp = Tmp::new("lock");
        let path = tmp.path(".pwd.lock");
        let held = FileLock::acquire(&path, std::time::Duration::from_secs(1)).unwrap();
        // fcntl locks belong to the process, so the second taker has to be another one.
        let script = "import fcntl,sys\nf=open(sys.argv[1],'r+')\ntry:\n  fcntl.lockf(f,fcntl.LOCK_EX|fcntl.LOCK_NB)\n  print('got')\nexcept OSError:\n  print('busy')\n";
        let try_lock = || {
            let out = std::process::Command::new("python3")
                .arg("-c")
                .arg(script)
                .arg(&path)
                .output()
                .unwrap();
            String::from_utf8_lossy(&out.stdout).trim().to_string()
        };
        assert_eq!(try_lock(), "busy");
        drop(held);
        assert_eq!(try_lock(), "got");
    }
}
