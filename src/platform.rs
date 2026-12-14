//! What native Windows doesn't run yet (D248).

use std::fs::OpenOptions;
use std::io;
use std::path::Path;

/// The error a path not yet built for Windows returns.
#[cfg(windows)]
pub fn unsupported(what: &str) -> io::Error {
    io::Error::new(
        io::ErrorKind::Unsupported,
        format!("{what} isn't supported on Windows yet"),
    )
}

/// Refuses `what`, which needs a lead, on Windows, where herds run without leads.
pub fn refuse_lead_on_windows(what: &str) -> anyhow::Result<()> {
    if cfg!(windows) {
        anyhow::bail!(
            "{what} isn't available on native Windows, which runs herds without leads (D248)"
        );
    }
    Ok(())
}

/// Whether a file's mode lets someone run it; on Windows any file does.
pub fn executable(meta: &std::fs::Metadata) -> bool {
    #[cfg(unix)]
    return std::os::unix::fs::PermissionsExt::mode(&meta.permissions()) & 0o111 != 0;
    #[cfg(windows)]
    return meta.is_file();
}

/// This process's parent, which Windows doesn't keep yet.
pub fn parent_id() -> Option<u32> {
    #[cfg(unix)]
    return Some(std::os::unix::process::parent_id());
    #[cfg(windows)]
    return None;
}

/// `options` creating its file with Unix `mode`; Windows's owner-only DACL isn't built yet.
pub fn with_mode(options: &mut OpenOptions, mode: u32) -> io::Result<&mut OpenOptions> {
    #[cfg(unix)]
    return Ok(std::os::unix::fs::OpenOptionsExt::mode(options, mode));
    #[cfg(windows)]
    {
        let _ = (options, mode);
        Err(unsupported("a file with Unix permissions"))
    }
}

/// `meta`'s Unix mode bits, which Windows doesn't have.
pub fn mode_of(meta: &std::fs::Metadata) -> io::Result<u32> {
    #[cfg(unix)]
    return Ok(std::os::unix::fs::PermissionsExt::mode(&meta.permissions()));
    #[cfg(windows)]
    {
        let _ = meta;
        Err(unsupported("a file's Unix permissions"))
    }
}

/// Sets `path`'s Unix mode bits, past the umask.
pub fn set_mode(path: &Path, mode: u32) -> io::Result<()> {
    #[cfg(unix)]
    return std::fs::set_permissions(path, std::os::unix::fs::PermissionsExt::from_mode(mode));
    #[cfg(windows)]
    {
        let _ = (path, mode);
        Err(unsupported("a file's Unix permissions"))
    }
}

/// Whether this process may write in `path`, as access(2) judges it.
pub fn can_write(path: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        let c_path = std::ffi::CString::new(path.as_os_str().as_bytes())?;
        // SAFETY: access only reads a C string the call borrows.
        match unsafe { libc::access(c_path.as_ptr(), libc::W_OK) } {
            0 => Ok(()),
            _ => Err(io::Error::last_os_error()),
        }
    }
    // Windows has no access(2); creating a file there, deleted on close, is the test.
    #[cfg(windows)]
    tempfile::tempfile_in(path).map(drop)
}

/// Creates `dir` and any missing parents, each owner-only (0700).
pub fn create_private_dir_all(dir: &Path) -> io::Result<()> {
    #[cfg(unix)]
    return std::os::unix::fs::DirBuilderExt::mode(
        std::fs::DirBuilder::new().recursive(true),
        0o700,
    )
    .create(dir);
    #[cfg(windows)]
    {
        let _ = dir;
        Err(unsupported("making a private folder"))
    }
}

/// Whether `meta` is a character device, as `/dev/null` mounted over a file is.
pub fn is_char_device(meta: &std::fs::Metadata) -> bool {
    #[cfg(unix)]
    return std::os::unix::fs::FileTypeExt::is_char_device(&meta.file_type());
    #[cfg(windows)]
    {
        let _ = meta;
        false
    }
}

/// A symlink at `at` to `target`; Windows's junction isn't built yet.
pub fn symlink(target: &Path, at: &Path) -> io::Result<()> {
    #[cfg(unix)]
    return std::os::unix::fs::symlink(target, at);
    #[cfg(windows)]
    {
        let _ = (target, at);
        Err(unsupported("linking a folder"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_folder_is_writable_and_a_missing_one_is_not() {
        let dir = tempfile::tempdir().unwrap();
        can_write(dir.path()).unwrap();
        assert!(can_write(&dir.path().join("missing")).is_err());
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
    }
}
