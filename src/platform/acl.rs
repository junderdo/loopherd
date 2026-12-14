//! Owner-only files and folders on Windows: a protected DACL granting the
//! owner and SYSTEM alone, set explicitly rather than inherited.

use std::io;
use std::os::windows::ffi::OsStrExt;
use std::path::Path;
use std::ptr::null_mut;

use windows_sys::Win32::Foundation::{CloseHandle, ERROR_SUCCESS, HANDLE, LocalFree};
use windows_sys::Win32::Security::Authorization::{
    ConvertStringSecurityDescriptorToSecurityDescriptorW, GetNamedSecurityInfoW, SDDL_REVISION_1,
    SE_FILE_OBJECT, SetNamedSecurityInfoW,
};
use windows_sys::Win32::Security::{
    ACL, DACL_SECURITY_INFORMATION, EqualSid, GetSecurityDescriptorControl,
    GetSecurityDescriptorDacl, GetTokenInformation, OWNER_SECURITY_INFORMATION,
    PROTECTED_DACL_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR, PSID, SE_DACL_PROTECTED,
    TOKEN_OWNER, TOKEN_QUERY, TokenOwner,
};
use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

/// Full access for SYSTEM and whoever owns the object (`OW`, as herdr's pipe has it).
const FILE_SDDL: &str = "D:P(A;;FA;;;SY)(A;;FA;;;OW)";
/// The same, inherited by everything made inside the folder.
const DIR_SDDL: &str = "D:P(A;OICI;FA;;;SY)(A;OICI;FA;;;OW)";

/// Gives `path` the owner-only DACL, replacing whatever it inherited.
pub fn protect(path: &Path) -> io::Result<()> {
    let sddl = if path.is_dir() { DIR_SDDL } else { FILE_SDDL };
    let descriptor = Descriptor::from_sddl(sddl)?;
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

/// Whether `path`'s owner is the owner this process gives what it makes.
pub fn owned_by_me(path: &Path) -> io::Result<bool> {
    let mut owner: PSID = null_mut();
    let _descriptor = Descriptor::of(path, OWNER_SECURITY_INFORMATION, &mut owner)?;
    let mine = default_owner()?;
    let sid = mine.as_ptr().cast::<TOKEN_OWNER>();
    // SAFETY: owner points into _descriptor, and sid into mine, both alive here.
    Ok(unsafe { EqualSid(owner, (*sid).Owner) } != 0)
}

/// This process token's `TokenOwner`, as its raw bytes.
fn default_owner() -> io::Result<Vec<u64>> {
    let mut token: HANDLE = null_mut();
    // SAFETY: GetCurrentProcess's pseudo-handle needs no closing; token is closed below.
    if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) } == 0 {
        return Err(io::Error::last_os_error());
    }
    let mut needed = 0u32;
    // SAFETY: a null buffer of length 0 only asks for the size.
    unsafe { GetTokenInformation(token, TokenOwner, null_mut(), 0, &mut needed) };
    // u64s keep the TOKEN_OWNER pointer inside aligned.
    let mut buffer = vec![0u64; (needed as usize).div_ceil(8)];
    // SAFETY: buffer holds at least `needed` bytes.
    let got = unsafe {
        GetTokenInformation(
            token,
            TokenOwner,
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

    fn dacl(&self) -> io::Result<*const ACL> {
        let mut present = 0;
        let mut defaulted = 0;
        let mut dacl: *mut ACL = null_mut();
        // SAFETY: self.0 is a valid security descriptor.
        let got =
            unsafe { GetSecurityDescriptorDacl(self.0, &mut present, &mut dacl, &mut defaulted) };
        match got {
            0 => Err(io::Error::last_os_error()),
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
    use windows_sys::Win32::Security::Authorization::ConvertSecurityDescriptorToStringSecurityDescriptorW;

    /// `path`'s DACL as SDDL, read back from the file system.
    pub fn dacl_of(path: &Path) -> String {
        let descriptor = Descriptor::of(path, DACL_SECURITY_INFORMATION, &mut null_mut()).unwrap();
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
