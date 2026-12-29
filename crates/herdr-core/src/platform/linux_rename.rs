use std::ffi::CString;
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::Path;

/// Moves the file `from` to `to`, or fails with `AlreadyExists` when `to` is taken. An error can leave both
/// names on the file when a filesystem without no-replace renames also refuses the cleanup.
pub fn rename_noreplace(from: &Path, to: &Path) -> io::Result<()> {
    match renameat2_noreplace(from, to) {
        Err(error) if matches!(error.raw_os_error(), Some(libc::EINVAL | libc::ENOSYS)) => link_noreplace(from, to),
        result => result,
    }
}

fn link_noreplace(from: &Path, to: &Path) -> io::Result<()> {
    std::fs::hard_link(from, to)?;
    match std::fs::remove_file(from) {
        Err(error) if error.kind() != io::ErrorKind::NotFound => {
            if same_file(from, to) {
                let _ = std::fs::remove_file(to);
            }
            Err(error)
        }
        _ => Ok(()),
    }
}

/// An unlink can fail after the server did it, and `to` is then the only name left.
fn same_file(from: &Path, to: &Path) -> bool {
    let identity = |path| std::fs::symlink_metadata(path).map(|m| (m.dev(), m.ino()));
    matches!((identity(from), identity(to)), (Ok(from), Ok(to)) if from == to)
}

fn renameat2_noreplace(from: &Path, to: &Path) -> io::Result<()> {
    let from = CString::new(from.as_os_str().as_bytes())?;
    let to = CString::new(to.as_os_str().as_bytes())?;
    let result = unsafe {
        libc::syscall(
            libc::SYS_renameat2,
            libc::AT_FDCWD,
            from.as_ptr(),
            libc::AT_FDCWD,
            to.as_ptr(),
            libc::RENAME_NOREPLACE,
        )
    };
    if result == 0 { Ok(()) } else { Err(io::Error::last_os_error()) }
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use std::fs;
    use std::os::unix::fs::PermissionsExt;
    use std::path::PathBuf;

    /// Runs `work` on a thread where the kernel answers each listed syscall with its errno.
    pub(crate) fn refusing<T: Send>(syscalls: &[(libc::c_long, i32)], work: impl FnOnce() -> T + Send) -> T {
        let op = |code: u32, jf: u8, k: u32| libc::sock_filter { code: code as u16, jt: 0, jf, k };
        let mut filter = vec![op(libc::BPF_LD | libc::BPF_W | libc::BPF_ABS, 0, 0)];
        for (syscall, errno) in syscalls {
            filter.push(op(libc::BPF_JMP | libc::BPF_JEQ | libc::BPF_K, 1, *syscall as u32));
            filter.push(op(libc::BPF_RET | libc::BPF_K, 0, libc::SECCOMP_RET_ERRNO | *errno as u32));
        }
        filter.push(op(libc::BPF_RET | libc::BPF_K, 0, libc::SECCOMP_RET_ALLOW));
        let install = move || {
            let program = libc::sock_fprog { len: filter.len() as u16, filter: filter.as_ptr().cast_mut() };
            unsafe {
                assert_eq!(libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0), 0);
                assert_eq!(libc::prctl(libc::PR_SET_SECCOMP, libc::SECCOMP_MODE_FILTER, &program), 0);
            }
            work()
        };
        std::thread::scope(|scope| scope.spawn(install).join().unwrap())
    }

    fn files() -> (PathBuf, PathBuf, PathBuf) {
        let dir = crate::test_tmp().join(format!("hc-rename-{}", crate::platform::random_hex()));
        fs::create_dir_all(dir.join("source")).unwrap();
        let (from, to) = (dir.join("source/from"), dir.join("to"));
        fs::write(&from, "mine").unwrap();
        (dir, from, to)
    }

    #[test]
    fn a_file_moves_without_replacing_another_where_no_replace_rename_is_unsupported() {
        for errno in [libc::EINVAL, libc::ENOSYS] {
            let (dir, from, to) = files();
            let rename = || refusing(&[(libc::SYS_renameat2, errno)], || rename_noreplace(&from, &to));
            fs::write(&to, "theirs").unwrap();
            assert_eq!(rename().unwrap_err().kind(), io::ErrorKind::AlreadyExists);
            assert_eq!((fs::read(&from).unwrap(), fs::read(&to).unwrap()), (b"mine".to_vec(), b"theirs".to_vec()));
            fs::remove_file(&to).unwrap();
            rename().unwrap();
            assert!(!from.exists());
            assert_eq!(fs::read(&to).unwrap(), b"mine");
            fs::remove_dir_all(dir).unwrap();
        }
    }

    #[test]
    fn a_refusal_to_rename_or_link_leaves_the_file_where_it_was() {
        let unsupported = (libc::SYS_renameat2, libc::EINVAL);
        for refused in [&[(libc::SYS_renameat2, libc::EPERM)][..], &[unsupported, (libc::SYS_linkat, libc::EPERM)]] {
            let (dir, from, to) = files();
            let error = refusing(refused, || rename_noreplace(&from, &to)).unwrap_err();
            assert_eq!(error.raw_os_error(), Some(libc::EPERM));
            assert!(from.exists() && !to.exists());
            fs::remove_dir_all(dir).unwrap();
        }
    }

    #[test]
    fn a_failed_unlink_gives_the_destination_back() {
        let (dir, from, to) = files();
        let source = from.parent().unwrap();
        fs::set_permissions(source, fs::Permissions::from_mode(0o500)).unwrap();
        let error = refusing(&[(libc::SYS_renameat2, libc::EINVAL)], || rename_noreplace(&from, &to)).unwrap_err();
        fs::set_permissions(source, fs::Permissions::from_mode(0o700)).unwrap();
        assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
        assert!(from.exists() && !to.exists());
        fs::remove_dir_all(dir).unwrap();
    }
}
