//! Owner-only files and folders on Windows: a protected DACL granting this
//! user and SYSTEM alone, set explicitly rather than inherited.

use std::fs::File;
use std::io;
use std::mem::size_of;
use std::os::windows::ffi::OsStrExt;
use std::os::windows::io::FromRawHandle;
use std::path::Path;
use std::ptr::null_mut;

use windows_sys::Win32::Foundation::{
    CloseHandle, ERROR_SUCCESS, HANDLE, INVALID_HANDLE_VALUE, LocalFree,
};
use windows_sys::Win32::Security::Authorization::{
    ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW,
    GetNamedSecurityInfoW, SDDL_REVISION_1, SE_FILE_OBJECT, SetNamedSecurityInfoW,
};
use windows_sys::Win32::Security::{
    ACL, DACL_SECURITY_INFORMATION, EqualSid, GetSecurityDescriptorControl,
    GetSecurityDescriptorDacl, GetTokenInformation, OWNER_SECURITY_INFORMATION,
    PROTECTED_DACL_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR, PSID, SE_DACL_PROTECTED,
    SECURITY_ATTRIBUTES, TOKEN_INFORMATION_CLASS, TOKEN_OWNER, TOKEN_QUERY, TOKEN_USER, TokenOwner,
    TokenUser,
};
use windows_sys::Win32::Storage::FileSystem::{
    CREATE_NEW, CreateDirectoryW, CreateFileW, FILE_ATTRIBUTE_NORMAL, FILE_FLAG_OPEN_REPARSE_POINT,
    FILE_GENERIC_READ, FILE_SHARE_READ, FILE_SHARE_WRITE,
};
use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

/// Gives `path` the owner-only DACL, replacing whatever it inherited.
pub fn protect(path: &Path) -> io::Result<()> {
    let descriptor = owner_only(path.is_dir())?;
    let dacl = descriptor.dacl()?;
    let name = wide(path);
    // SAFETY: name is NUL-terminated and dacl points into descriptor, alive for the call.
    let status = unsafe {
        SetNamedSecurityInfoW(
            name.as_ptr(),
            SE_FILE_OBJECT,
            DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION,
            null_mut(),
            null_mut(),
            dacl,
            null_mut(),
        )
    };
    win32(status)
}

/// Creates the folder `path` with the owner-only DACL, so it never exists
/// with the one it would inherit.
pub fn create_dir(path: &Path) -> io::Result<()> {
    let descriptor = owner_only(true)?;
    let name = wide(path);
    // SAFETY: name is NUL-terminated and the attributes point into descriptor, alive for the call.
    match unsafe { CreateDirectoryW(name.as_ptr(), &descriptor.attributes()) } {
        0 => Err(io::Error::last_os_error()),
        _ => Ok(()),
    }
}

/// Creates the file `path` with the owner-only DACL, failing if any name is
/// there, symlinks included. While the handle is open nobody can rename or
/// delete the file, so reopening `path` reaches this one; the share mode only
/// binds because the handle can read.
pub fn create_file(path: &Path) -> io::Result<File> {
    let descriptor = owner_only(false)?;
    let name = wide(path);
    // SAFETY: as in create_dir; a valid handle is owned by the File made from it.
    unsafe {
        let handle = CreateFileW(
            name.as_ptr(),
            FILE_GENERIC_READ,
            FILE_SHARE_READ | FILE_SHARE_WRITE,
            &descriptor.attributes(),
            CREATE_NEW,
            FILE_ATTRIBUTE_NORMAL | FILE_FLAG_OPEN_REPARSE_POINT,
            null_mut(),
        );
        if handle == INVALID_HANDLE_VALUE {
            return Err(io::Error::last_os_error());
        }
        Ok(File::from_raw_handle(handle))
    }
}

/// The protected DACL granting this user and SYSTEM alone. It names the
/// user rather than the object's owner, which is Administrators for what an
/// elevated run makes, so elevated and plain runs share files.
fn owner_only(dir: bool) -> io::Result<Descriptor> {
    let user = user_sid_string()?;
    let inherit = if dir { "OICI" } else { "" };
    Descriptor::from_sddl(&format!(
        "D:P(A;{inherit};FA;;;SY)(A;{inherit};FA;;;{user})"
    ))
}

/// Whether `path`'s DACL is protected from inheritance, as [`protect`] leaves it.
pub fn is_protected(path: &Path) -> io::Result<bool> {
    let descriptor = Descriptor::of(path, DACL_SECURITY_INFORMATION, &mut null_mut())?;
    let mut control = 0u16;
    let mut revision = 0u32;
    // SAFETY: descriptor holds a valid security descriptor.
    if unsafe { GetSecurityDescriptorControl(descriptor.0, &mut control, &mut revision) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(control & SE_DACL_PROTECTED != 0)
}

/// Whether `path` is owned by this user, or by the owner this process
/// gives what it makes (Administrators, when elevated).
pub fn owned_by_me(path: &Path) -> io::Result<bool> {
    let mut owner: PSID = null_mut();
    let _descriptor = Descriptor::of(path, OWNER_SECURITY_INFORMATION, &mut owner)?;
    if owner.is_null() {
        return Ok(false);
    }
    let user = token_info(TokenUser)?;
    let default = token_info(TokenOwner)?;
    // SAFETY: owner points into _descriptor; each buffer holds the struct its
    // class names, whose SID points into the same buffer.
    let mine = unsafe {
        [
            (*user.as_ptr().cast::<TOKEN_USER>()).User.Sid,
            (*default.as_ptr().cast::<TOKEN_OWNER>()).Owner,
        ]
    };
    // SAFETY: as above, all three SIDs are alive here.
    Ok(mine.iter().any(|&sid| unsafe { EqualSid(owner, sid) } != 0))
}

/// Whether `path` is owned by Administrators, as what an elevated run makes is.
pub fn owned_by_administrators(path: &Path) -> io::Result<bool> {
    let mut owner: PSID = null_mut();
    let _descriptor = Descriptor::of(path, OWNER_SECURITY_INFORMATION, &mut owner)?;
    if owner.is_null() {
        return Ok(false);
    }
    // SAFETY: owner points into _descriptor, alive here.
    Ok(unsafe { sid_string(owner) }? == "S-1-5-32-544")
}

/// This process's user SID as SDDL text, such as `S-1-5-21-…-1001`.
fn user_sid_string() -> io::Result<String> {
    let user = token_info(TokenUser)?;
    // SAFETY: the buffer holds a TOKEN_USER whose SID points into it.
    unsafe { sid_string((*user.as_ptr().cast::<TOKEN_USER>()).User.Sid) }
}

/// `sid` as SDDL text.
///
/// # Safety
/// `sid` must point to a valid SID for the call.
unsafe fn sid_string(sid: PSID) -> io::Result<String> {
    let mut text: windows_sys::core::PWSTR = null_mut();
    // SAFETY: text receives a LocalAlloc'd, NUL-terminated string, freed once copied.
    unsafe {
        if ConvertSidToStringSidW(sid, &mut text) == 0 {
            return Err(io::Error::last_os_error());
        }
        let len = (0..).take_while(|&i| *text.add(i) != 0).count();
        let string = String::from_utf16_lossy(std::slice::from_raw_parts(text, len));
        LocalFree(text.cast());
        Ok(string)
    }
}

/// This process token's `class` information, as its raw bytes.
fn token_info(class: TOKEN_INFORMATION_CLASS) -> io::Result<Vec<u64>> {
    let mut token: HANDLE = null_mut();
    // SAFETY: GetCurrentProcess's pseudo-handle needs no closing; token is closed below.
    if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) } == 0 {
        return Err(io::Error::last_os_error());
    }
    let mut needed = 0u32;
    // SAFETY: a null buffer of length 0 only asks for the size.
    unsafe { GetTokenInformation(token, class, null_mut(), 0, &mut needed) };
    // u64s keep the pointers inside the struct aligned.
    let mut buffer = vec![0u64; (needed as usize).div_ceil(8)];
    // SAFETY: buffer holds at least `needed` bytes.
    let got = unsafe {
        GetTokenInformation(
            token,
            class,
            buffer.as_mut_ptr().cast(),
            needed,
            &mut needed,
        )
    };
    let error = (got == 0).then(io::Error::last_os_error);
    // SAFETY: token came from OpenProcessToken.
    unsafe { CloseHandle(token) };
    error.map_or(Ok(buffer), Err)
}

/// A security descriptor Windows allocated, freed on drop.
struct Descriptor(PSECURITY_DESCRIPTOR);

impl Descriptor {
    fn from_sddl(sddl: &str) -> io::Result<Descriptor> {
        let text: Vec<u16> = sddl.encode_utf16().chain([0]).collect();
        let mut descriptor: PSECURITY_DESCRIPTOR = null_mut();
        // SAFETY: text is NUL-terminated; descriptor receives a LocalAlloc'd block.
        let made = unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                text.as_ptr(),
                SDDL_REVISION_1,
                &mut descriptor,
                null_mut(),
            )
        };
        match made {
            0 => Err(io::Error::last_os_error()),
            _ => Ok(Descriptor(descriptor)),
        }
    }

    /// `path`'s `info`, its owner written to `owner` when asked for.
    fn of(path: &Path, info: u32, owner: &mut PSID) -> io::Result<Descriptor> {
        let name = wide(path);
        let mut descriptor: PSECURITY_DESCRIPTOR = null_mut();
        let wants_owner = info & OWNER_SECURITY_INFORMATION != 0;
        // SAFETY: name is NUL-terminated; the out-pointers are valid or null.
        let status = unsafe {
            GetNamedSecurityInfoW(
                name.as_ptr(),
                SE_FILE_OBJECT,
                info,
                if wants_owner { owner } else { null_mut() },
                null_mut(),
                null_mut(),
                null_mut(),
                &mut descriptor,
            )
        };
        win32(status)?;
        Ok(Descriptor(descriptor))
    }

    fn attributes(&self) -> SECURITY_ATTRIBUTES {
        SECURITY_ATTRIBUTES {
            nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: self.0,
            bInheritHandle: 0,
        }
    }

    fn dacl(&self) -> io::Result<*const ACL> {
        let mut present = 0;
        let mut defaulted = 0;
        let mut dacl: *mut ACL = null_mut();
        // SAFETY: self.0 is a valid security descriptor.
        let got =
            unsafe { GetSecurityDescriptorDacl(self.0, &mut present, &mut dacl, &mut defaulted) };
        match (got, present) {
            (0, _) => Err(io::Error::last_os_error()),
            // A missing DACL would grant everyone everything.
            (_, 0) => Err(io::Error::other("the descriptor has no DACL")),
            _ => Ok(dacl),
        }
    }
}

impl Drop for Descriptor {
    fn drop(&mut self) {
        // SAFETY: self.0 was LocalAlloc'd by the call that made it.
        unsafe { LocalFree(self.0) };
    }
}

fn wide(path: &Path) -> Vec<u16> {
    path.as_os_str().encode_wide().chain([0]).collect()
}

fn win32(status: u32) -> io::Result<()> {
    match status {
        ERROR_SUCCESS => Ok(()),
        code => Err(io::Error::from_raw_os_error(code as i32)),
    }
}

#[cfg(test)]
pub mod tests {
    use super::*;

    /// This user's SID as `whoami` prints it, independent of the code under test.
    pub fn whoami_sid() -> String {
        let out = std::process::Command::new("whoami")
            .args(["/user", "/fo", "csv", "/nh"])
            .output()
            .unwrap();
        let line = String::from_utf8_lossy(&out.stdout);
        let sid = line.trim().rsplit(',').next().unwrap();
        sid.trim_matches('"').to_string()
    }
    use windows_sys::Win32::Security::Authorization::ConvertSecurityDescriptorToStringSecurityDescriptorW;

    /// `path`'s DACL as SDDL, read back from the file system.
    pub fn dacl_of(path: &Path) -> String {
        sddl_of(&Descriptor::of(path, DACL_SECURITY_INFORMATION, &mut null_mut()).unwrap())
    }

    /// `sddl` as Windows prints it back, which writes some SIDs as aliases
    /// (the built-in Administrator's as `LA`).
    pub fn canonical(sddl: &str) -> String {
        sddl_of(&Descriptor::from_sddl(sddl).unwrap())
    }

    fn sddl_of(descriptor: &Descriptor) -> String {
        let mut text: windows_sys::core::PWSTR = null_mut();
        let mut len = 0u32;
        // SAFETY: descriptor is valid; text receives a LocalAlloc'd string.
        let made = unsafe {
            ConvertSecurityDescriptorToStringSecurityDescriptorW(
                descriptor.0,
                SDDL_REVISION_1,
                DACL_SECURITY_INFORMATION,
                &mut text,
                &mut len,
            )
        };
        assert_ne!(made, 0, "{}", io::Error::last_os_error());
        // SAFETY: text holds len UTF-16 units, the last a NUL, and is freed once copied.
        let sddl = unsafe {
            let units = std::slice::from_raw_parts(text, len as usize);
            let sddl = String::from_utf16_lossy(units);
            LocalFree(text.cast());
            sddl
        };
        sddl.trim_end_matches('\0').to_string()
    }
}
