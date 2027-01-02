//! Where Unix and native Windows differ, and what Windows doesn't run yet (D248).

use std::fs::{File, OpenOptions};
use std::io;
use std::path::Path;

#[cfg(windows)]
mod acl;

/// The error a path not yet built for Windows returns.
#[cfg(windows)]
pub fn unsupported(what: &str) -> io::Error {
    io::Error::new(
        io::ErrorKind::Unsupported,
        format!("{what} isn't supported on Windows yet"),
    )
}

/// What Windows refuses in a file name or, as `:`, reads as another stream of
/// the file before it, and the `%` that escapes them.
const ESCAPED: &str = "<>:\"/\\|?*%";

/// `text` as one file name NTFS takes, percent-encoded alike on every
/// platform, as a pane id such as `w1:p1` or a path isn't one.
pub fn file_name(text: &str) -> String {
    let mut name = String::new();
    for c in text.chars() {
        match c.is_ascii_control() || ESCAPED.contains(c) {
            true => name += &format!("%{:02X}", u32::from(c)),
            false => name.push(c),
        }
    }
    name
}

/// Whether a file's mode lets someone run it; on Windows any file does.
pub fn executable(meta: &std::fs::Metadata) -> bool {
    #[cfg(unix)]
    return std::os::unix::fs::PermissionsExt::mode(&meta.permissions()) & 0o111 != 0;
    #[cfg(windows)]
    return meta.is_file();
}

/// Whether Windows lets programs use paths over `MAX_PATH`, as its
/// `LongPathsEnabled` value says; `None` when it can't be read.
#[cfg(windows)]
pub fn long_paths_enabled() -> Option<bool> {
    use windows_sys::Win32::System::Registry::{
        HKEY_LOCAL_MACHINE, RRF_RT_REG_DWORD, RegGetValueW,
    };
    let wide = |s: &str| s.encode_utf16().chain([0]).collect::<Vec<u16>>();
    let key = wide(r"SYSTEM\CurrentControlSet\Control\FileSystem");
    let value = wide("LongPathsEnabled");
    let mut data = 0u32;
    let mut bytes = std::mem::size_of::<u32>() as u32;
    // SAFETY: both names are NUL-terminated, and `data` holds `bytes` bytes.
    let status = unsafe {
        RegGetValueW(
            HKEY_LOCAL_MACHINE,
            key.as_ptr(),
            value.as_ptr(),
            RRF_RT_REG_DWORD,
            std::ptr::null_mut(),
            (&raw mut data).cast(),
            &mut bytes,
        )
    };
    // A missing value is Windows's default: long paths off.
    match status {
        0 => Some(data != 0),
        windows_sys::Win32::Foundation::ERROR_FILE_NOT_FOUND => Some(false),
        _ => None,
    }
}

/// Points this process's stderr, and that of children it starts later, at the
/// null device, closing what it was open on. Call while no other thread writes
/// to stderr or starts a child.
pub fn silence_stderr() -> io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::fd::AsRawFd;
        let null = OpenOptions::new().write(true).open("/dev/null")?;
        // SAFETY: `null` is open, and dup2 leaves descriptor 2 open whether or not it fails.
        match unsafe { libc::dup2(null.as_raw_fd(), libc::STDERR_FILENO) } {
            -1 => Err(io::Error::last_os_error()),
            _ => Ok(()),
        }
    }
    #[cfg(windows)]
    {
        use std::os::windows::io::{AsRawHandle, IntoRawHandle};
        use windows_sys::Win32::Foundation::{CloseHandle, INVALID_HANDLE_VALUE};
        use windows_sys::Win32::System::Console::{GetStdHandle, STD_ERROR_HANDLE, SetStdHandle};
        let null = OpenOptions::new().write(true).open("NUL")?;
        // SAFETY: `null` is open, and stays so once it is the std handle. The old
        // handle is closed once, after nothing can look it up any more.
        unsafe {
            let old = GetStdHandle(STD_ERROR_HANDLE);
            if SetStdHandle(STD_ERROR_HANDLE, null.as_raw_handle()) == 0 {
                return Err(io::Error::last_os_error());
            }
            let _ = null.into_raw_handle();
            if !old.is_null() && old != INVALID_HANDLE_VALUE {
                CloseHandle(old);
            }
        }
        Ok(())
    }
}

/// This process's parent; on Windows `None` once it has ended.
pub fn parent_id() -> Option<u32> {
    #[cfg(unix)]
    return Some(std::os::unix::process::parent_id());
    #[cfg(windows)]
    return crate::process::Procs::parent(&crate::process::ProcFs, std::process::id());
}

/// Whether [`open_with_mode`] makes a missing file; it sets `options`' create flags to match.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Create {
    Never,
    IfMissing,
    New,
}

/// Opens `path` with `options`, a file it creates getting Unix `mode`. On
/// Windows an owner-only `mode` creates the file with the owner-only DACL,
/// before anyone else can open it.
pub fn open_with_mode(
    options: &mut OpenOptions,
    path: &Path,
    mode: u32,
    create: Create,
) -> io::Result<File> {
    options
        .create(create == Create::IfMissing)
        .create_new(create == Create::New);
    #[cfg(unix)]
    return std::os::unix::fs::OpenOptionsExt::mode(options, mode).open(path);
    #[cfg(windows)]
    {
        if create == Create::Never || mode & 0o077 != 0 {
            return options.open(path);
        }
        let made = match acl::create_file(path) {
            Ok(made) => made,
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => return options.open(path),
            Err(e) => return Err(e),
        };
        let reopened = options.clone().create_new(false).create(false).open(path);
        drop(made);
        if reopened.is_err() {
            let _ = std::fs::remove_file(path);
        }
        reopened
    }
}

/// `path`'s Unix mode bits; on Windows 0o600 for an owner-only DACL, else 0o644.
pub fn mode_of(path: &Path) -> io::Result<u32> {
    #[cfg(unix)]
    return Ok(std::os::unix::fs::PermissionsExt::mode(
        &std::fs::metadata(path)?.permissions(),
    ));
    #[cfg(windows)]
    return Ok(if acl::is_protected(path)? {
        0o600
    } else {
        0o644
    });
}

/// Sets `path`'s Unix mode bits, past the umask. On Windows an owner-only
/// `mode` sets the owner-only DACL, and any other leaves the DACL as it is.
pub fn set_mode(path: &Path, mode: u32) -> io::Result<()> {
    #[cfg(unix)]
    return std::fs::set_permissions(path, std::os::unix::fs::PermissionsExt::from_mode(mode));
    #[cfg(windows)]
    match mode & 0o077 {
        0 => acl::protect(path),
        _ => Ok(()),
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

/// The bytes this user can still write to the disk holding `path`; `None`
/// when it can't be read, and on Windows, where nothing asks yet.
pub fn free_space(path: &Path) -> Option<u64> {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        let c_path = std::ffi::CString::new(path.as_os_str().as_bytes()).ok()?;
        // SAFETY: statvfs is plain data, for which all zeroes is a valid value.
        let mut stat: libc::statvfs = unsafe { std::mem::zeroed() };
        // SAFETY: statvfs reads a C string and fills a struct, both the call borrows.
        if unsafe { libc::statvfs(c_path.as_ptr(), &mut stat) } != 0 {
            return None;
        }
        // The field types differ between Linux and macOS.
        #[allow(clippy::unnecessary_cast)]
        return Some((stat.f_bavail as u64).saturating_mul(stat.f_frsize as u64));
    }
    #[cfg(windows)]
    {
        let _ = path;
        None
    }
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
        let missing: Vec<&Path> = (dir.ancestors())
            .take_while(|d| !d.as_os_str().is_empty() && !d.exists())
            .collect();
        for made in missing.into_iter().rev() {
            match acl::create_dir(made) {
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists && made.is_dir() => {
                    acl::protect(made)?;
                }
                other => other?,
            }
        }
        Ok(())
    }
}

/// Makes `dir` owner-only (0700), and tightens it to that if it is already
/// this user's directory: older installs made such folders 0755.
pub fn create_private_dir(dir: &Path) -> io::Result<()> {
    #[cfg(unix)]
    let made =
        std::os::unix::fs::DirBuilderExt::mode(&mut std::fs::DirBuilder::new(), 0o700).create(dir);
    #[cfg(windows)]
    let made = acl::create_dir(dir);
    match made {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists && dir.is_dir() => {}
        Err(e) => return Err(e),
    }
    let meta = std::fs::symlink_metadata(dir)?;
    if meta.is_dir() && owned_by_me(dir, &meta)? {
        // The umask can strip owner bits from a new folder too.
        set_mode(dir, 0o700)?;
    }
    Ok(())
}

/// Whether this process's user owns `path`: its uid, or its owner SID on Windows.
fn owned_by_me(path: &Path, meta: &std::fs::Metadata) -> io::Result<bool> {
    #[cfg(unix)]
    {
        let _ = path;
        // SAFETY: geteuid has no preconditions.
        Ok(std::os::unix::fs::MetadataExt::uid(meta) == unsafe { libc::geteuid() })
    }
    #[cfg(windows)]
    {
        let _ = meta;
        acl::owned_by_me(path)
    }
}

/// The controlling terminal to read answers from and write questions to:
/// `/dev/tty`, or on Windows the console stdin is on; `None` without one.
pub fn terminal() -> Option<(File, File)> {
    // `CONIN$` opens on a hidden console too, where nobody can answer.
    #[cfg(windows)]
    if !stdin_is_console() {
        return None;
    }
    #[cfg(unix)]
    let (input, output) = ("/dev/tty", "/dev/tty");
    #[cfg(windows)]
    let (input, output) = ("CONIN$", "CONOUT$");
    let input = OpenOptions::new().read(true).write(true).open(input).ok()?;
    let output = OpenOptions::new()
        .read(true)
        .write(true)
        .open(output)
        .ok()?;
    Some((input, output))
}

/// Stricter than `IsTerminal`, which also takes the pipe an MSYS terminal
/// like Git Bash's gives, whose keys never reach `CONIN$`.
#[cfg(windows)]
fn stdin_is_console() -> bool {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::System::Console::GetConsoleMode;
    let mut mode = 0;
    // SAFETY: only reads the handle's mode into `mode`, and fails on a non-console.
    unsafe { GetConsoleMode(io::stdin().as_raw_handle(), &mut mode) != 0 }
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

/// A link at `at` to the folder `target`, which may be relative to `at`'s
/// folder: a symlink, or on Windows a junction, which needs neither Developer
/// Mode nor a privilege but only takes an absolute target.
pub fn link_dir(target: &Path, at: &Path) -> io::Result<()> {
    #[cfg(unix)]
    return std::os::unix::fs::symlink(target, at);
    #[cfg(windows)]
    {
        // A relative target counts from the folder's physical path, as on Unix.
        let folder = std::fs::canonicalize(at.parent().unwrap_or(Path::new(".")))?;
        let made = junction::create(folder.join(target), at);
        // The crate makes the folder before the junction in it; AlreadyExists
        // means it made nothing, and what is at `at` belongs to someone else.
        if made
            .as_ref()
            .is_err_and(|e| e.kind() != io::ErrorKind::AlreadyExists)
        {
            let _ = std::fs::remove_dir(at);
        }
        made
    }
}

/// Removes a link [`link_dir`] made, leaving its target alone.
pub fn remove_dir_link(at: &Path) -> io::Result<()> {
    #[cfg(unix)]
    return std::fs::remove_file(at);
    #[cfg(windows)]
    return std::fs::remove_dir(at);
}

#[cfg(all(test, windows))]
mod windows_tests {
    use super::*;
    use acl::tests::{canonical, dacl_of, whoami_sid};

    fn owner_only_file() -> String {
        canonical(&format!("D:P(A;;FA;;;SY)(A;;FA;;;{})", whoami_sid()))
    }

    fn owner_only_dir() -> String {
        canonical(&format!(
            "D:P(A;OICI;FA;;;SY)(A;OICI;FA;;;{})",
            whoami_sid()
        ))
    }

    /// `path`'s DACL, less the auto-inherited flag (`AI`) that Windows adds
    /// to a DACL set after the create but not to one set by it.
    fn dacl(path: &Path) -> String {
        dacl_of(path).replacen("D:PAI(", "D:P(", 1)
    }

    fn create(path: &Path, mode: u32) {
        open_with_mode(OpenOptions::new().write(true), path, mode, Create::New).unwrap();
    }

    #[test]
    fn an_owner_only_file_gets_a_protected_dacl_for_its_owner_and_system() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("secret");

        create(&file, 0o600);

        assert_eq!(dacl(&file), owner_only_file());
        assert_eq!(mode_of(&file).unwrap(), 0o600);
    }

    #[test]
    fn a_file_others_may_read_keeps_the_dacl_it_inherits() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("plain");

        create(&file, 0o644);

        assert!(!dacl_of(&file).starts_with("D:P"), "{}", dacl_of(&file));
        assert_eq!(mode_of(&file).unwrap(), 0o644);
    }

    #[test]
    fn a_file_that_already_exists_keeps_its_dacl_as_on_unix_it_keeps_its_mode() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("mark");
        std::fs::write(&file, "").unwrap();
        let before = dacl_of(&file);

        open_with_mode(
            OpenOptions::new().append(true),
            &file,
            0o600,
            Create::IfMissing,
        )
        .unwrap();

        assert_eq!(dacl_of(&file), before);
    }

    #[test]
    fn private_dirs_and_their_missing_parents_get_the_protected_dacl() {
        let dir = tempfile::tempdir().unwrap();
        let top = dir.path().join("a");
        let leaf = top.join("b");

        create_private_dir_all(&leaf).unwrap();

        assert_eq!(dacl(&top), owner_only_dir());
        assert_eq!(dacl(&leaf), owner_only_dir());
        assert!(!dacl_of(dir.path()).starts_with("D:P"));
    }

    #[test]
    fn an_existing_folder_of_this_users_is_tightened() {
        let dir = tempfile::tempdir().unwrap();
        let existing = dir.path().join("broker");
        std::fs::create_dir(&existing).unwrap();

        create_private_dir(&existing).unwrap();

        assert_eq!(dacl(&existing), owner_only_dir());
    }

    #[test]
    fn a_junction_links_to_its_folder() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("real");
        std::fs::create_dir(&target).unwrap();
        std::fs::write(target.join("SKILL.md"), "skill").unwrap();
        let at = dir.path().join("link");

        link_dir(&target, &at).unwrap();

        assert_eq!(
            std::fs::read_to_string(at.join("SKILL.md")).unwrap(),
            "skill"
        );
    }

    #[test]
    fn a_link_that_finds_another_in_its_place_leaves_that_one() {
        let dir = tempfile::tempdir().unwrap();
        let (theirs, ours) = (dir.path().join("theirs"), dir.path().join("ours"));
        std::fs::create_dir(&theirs).unwrap();
        std::fs::write(theirs.join("SKILL.md"), "theirs").unwrap();
        std::fs::create_dir(&ours).unwrap();
        let at = dir.path().join("link");
        link_dir(&theirs, &at).unwrap();

        let err = link_dir(&ours, &at).unwrap_err();

        assert_eq!(err.kind(), io::ErrorKind::AlreadyExists);
        assert_eq!(
            std::fs::read_to_string(at.join("SKILL.md")).unwrap(),
            "theirs"
        );
    }

    #[test]
    fn creating_an_owner_only_file_over_one_that_exists_fails_and_keeps_it() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("taken");
        std::fs::write(&file, "theirs").unwrap();
        let before = dacl_of(&file);

        let err =
            open_with_mode(OpenOptions::new().write(true), &file, 0o600, Create::New).unwrap_err();

        assert_eq!(err.kind(), io::ErrorKind::AlreadyExists);
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "theirs");
        assert_eq!(dacl_of(&file), before);
    }

    #[test]
    fn an_owner_only_file_opened_to_append_writes_at_its_end() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("lines");
        let open = || {
            open_with_mode(
                OpenOptions::new().append(true),
                &file,
                0o600,
                Create::IfMissing,
            )
            .unwrap()
        };

        std::io::Write::write_all(&mut open(), b"one\n").unwrap();
        std::io::Write::write_all(&mut open(), b"two\n").unwrap();

        assert_eq!(std::fs::read_to_string(&file).unwrap(), "one\ntwo\n");
        assert_eq!(dacl(&file), owner_only_file());
    }
}

/// Fills `buf` from `file` at `offset`. Windows moves the file's cursor; Unix leaves it.
pub fn read_exact_at(file: &std::fs::File, mut buf: &mut [u8], mut offset: u64) -> io::Result<()> {
    while !buf.is_empty() {
        match read_at(file, buf, offset)? {
            0 => return Err(io::ErrorKind::UnexpectedEof.into()),
            n => {
                buf = &mut buf[n..];
                offset += n as u64;
            }
        }
    }
    Ok(())
}

/// Writes all of `buf` to `file` at `offset`. Windows moves the file's cursor; Unix leaves it.
pub fn write_all_at(file: &std::fs::File, mut buf: &[u8], mut offset: u64) -> io::Result<()> {
    while !buf.is_empty() {
        #[cfg(unix)]
        let written = std::os::unix::fs::FileExt::write_at(file, buf, offset)?;
        #[cfg(windows)]
        let written = std::os::windows::fs::FileExt::seek_write(file, buf, offset)?;
        if written == 0 {
            return Err(io::ErrorKind::WriteZero.into());
        }
        buf = &buf[written..];
        offset += written as u64;
    }
    Ok(())
}

/// Reads into `buf` from `file` at `offset`, returning how many bytes it read: 0 at the end.
pub fn read_at(file: &std::fs::File, buf: &mut [u8], offset: u64) -> io::Result<usize> {
    #[cfg(unix)]
    return std::os::unix::fs::FileExt::read_at(file, buf, offset);
    #[cfg(windows)]
    return std::os::windows::fs::FileExt::seek_read(file, buf, offset);
}

/// Where a file sits on its volume, and how many names it has there.
#[cfg(windows)]
pub struct FileId {
    pub volume: u32,
    pub index: u64,
    pub links: u64,
}

/// `file`'s [`FileId`], from its file index, which Windows's std metadata lacks.
#[cfg(windows)]
pub fn file_id(file: &std::fs::File) -> io::Result<FileId> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::{
        BY_HANDLE_FILE_INFORMATION, GetFileInformationByHandle,
    };
    // SAFETY: plain data, valid all zeroes.
    let mut info: BY_HANDLE_FILE_INFORMATION = unsafe { std::mem::zeroed() };
    // SAFETY: `file` keeps its handle open for the call, which fills `info`.
    if unsafe { GetFileInformationByHandle(file.as_raw_handle(), &mut info) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(FileId {
        volume: info.dwVolumeSerialNumber,
        index: u64::from(info.nFileIndexHigh) << 32 | u64::from(info.nFileIndexLow),
        links: u64::from(info.nNumberOfLinks),
    })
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

    #[test]
    fn opening_a_missing_owner_only_file_without_create_makes_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("mark");

        let err =
            open_with_mode(OpenOptions::new().read(true), &file, 0o600, Create::Never).unwrap_err();

        assert_eq!(err.kind(), io::ErrorKind::NotFound);
        assert!(!file.exists());
    }

    #[test]
    fn create_if_missing_keeps_what_the_file_holds() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("lines");
        std::fs::write(&file, "one\n").unwrap();

        let opened = open_with_mode(
            OpenOptions::new().append(true),
            &file,
            0o600,
            Create::IfMissing,
        );
        std::io::Write::write_all(&mut opened.unwrap(), b"two\n").unwrap();

        assert_eq!(std::fs::read_to_string(&file).unwrap(), "one\ntwo\n");
    }

    #[test]
    fn create_new_refuses_a_file_that_exists() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("taken");
        std::fs::write(&file, "theirs").unwrap();

        let err =
            open_with_mode(OpenOptions::new().write(true), &file, 0o600, Create::New).unwrap_err();

        assert_eq!(err.kind(), io::ErrorKind::AlreadyExists);
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "theirs");
    }
}
