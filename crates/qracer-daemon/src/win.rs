//! Windows security calls: the SID a process runs as, a security
//! descriptor that admits the current user only, the server process of a
//! named pipe, the owner and DACL of an open file, and private files and
//! directories (see `private.rs`).

use std::ffi::c_void;
use std::fs;
use std::io;
use std::os::windows::io::{AsRawHandle, RawHandle};
use std::path::Path;
use std::ptr::null_mut;

use windows_sys::Win32::Foundation::{
    CloseHandle, ERROR_ALREADY_EXISTS, HANDLE, HLOCAL, LocalFree,
};
use windows_sys::Win32::Security::Authorization::{
    ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW, GetSecurityInfo,
    SDDL_REVISION_1, SE_FILE_OBJECT, SetNamedSecurityInfoW,
};
use windows_sys::Win32::Security::{
    ACCESS_ALLOWED_ACE, ACE_HEADER, ACL, ACL_SIZE_INFORMATION, AclSizeInformation,
    DACL_SECURITY_INFORMATION, GetAce, GetAclInformation, GetSecurityDescriptorDacl,
    GetSecurityDescriptorOwner, GetTokenInformation, OWNER_SECURITY_INFORMATION,
    PROTECTED_DACL_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR, PSID, SECURITY_ATTRIBUTES,
    TOKEN_QUERY, TOKEN_USER, TokenUser,
};
use windows_sys::Win32::Storage::FileSystem::CreateDirectoryW;
use windows_sys::Win32::System::Pipes::GetNamedPipeServerProcessId;
use windows_sys::Win32::System::Threading::{
    GetCurrentProcess, OpenProcess, OpenProcessToken, PROCESS_QUERY_LIMITED_INFORMATION,
};

use crate::acl::{Ace, AceKind, ace_kind, unreadable};

const INHERIT_ONLY_ACE: u8 = 0x08;

/// A kernel handle closed on drop.
struct Owned(HANDLE);

impl Drop for Owned {
    fn drop(&mut self) {
        // SAFETY: the handle is owned by this value and closed once.
        unsafe {
            CloseHandle(self.0);
        }
    }
}

/// Memory from LocalAlloc (returned by the conversion functions), freed on drop.
struct Local(*mut c_void);

impl Drop for Local {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: the pointer came from a function documented to
            // allocate it with LocalAlloc; it is freed once.
            unsafe {
                LocalFree(self.0 as HLOCAL);
            }
        }
    }
}

fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(Some(0)).collect()
}

/// # Safety
/// `text` points to a NUL-terminated UTF-16 string.
unsafe fn from_wide(text: *const u16) -> String {
    let mut len = 0;
    // SAFETY: the string is NUL-terminated (caller's contract).
    while unsafe { *text.add(len) } != 0 {
        len += 1;
    }
    // SAFETY: `len` code units were just read.
    String::from_utf16_lossy(unsafe { std::slice::from_raw_parts(text, len) })
}

/// `sid` as an SDDL string such as `S-1-5-21-...-1001`.
///
/// # Safety
/// `sid` points to a valid SID.
unsafe fn sid_string(sid: PSID) -> io::Result<String> {
    let mut text = null_mut();
    // SAFETY: valid SID (caller's contract) and an out pointer.
    if unsafe { ConvertSidToStringSidW(sid, &mut text) } == 0 {
        return Err(io::Error::last_os_error());
    }
    let text = Local(text.cast());
    // SAFETY: the function returned a NUL-terminated string.
    Ok(unsafe { from_wide(text.0.cast()) })
}

/// The user SID of the process `process` (a handle with query rights).
fn token_user(process: HANDLE) -> io::Result<String> {
    let mut token = null_mut();
    // SAFETY: a process handle and an out pointer.
    if unsafe { OpenProcessToken(process, TOKEN_QUERY, &mut token) } == 0 {
        return Err(io::Error::last_os_error());
    }
    let token = Owned(token);
    let mut needed = 0u32;
    // SAFETY: a size query with no buffer; it fails with the needed size.
    unsafe { GetTokenInformation(token.0, TokenUser, null_mut(), 0, &mut needed) };
    if needed == 0 {
        return Err(io::Error::last_os_error());
    }
    // u64 elements keep the TOKEN_USER aligned.
    let mut buffer = vec![0u64; (needed as usize).div_ceil(8)];
    // SAFETY: the buffer holds `needed` bytes.
    if unsafe {
        GetTokenInformation(
            token.0,
            TokenUser,
            buffer.as_mut_ptr().cast(),
            needed,
            &mut needed,
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: the buffer now starts with a TOKEN_USER whose SID points into it.
    unsafe {
        let user = &*(buffer.as_ptr() as *const TOKEN_USER);
        sid_string(user.User.Sid)
    }
}

/// The SID of the user this process runs as.
pub fn current_user_sid() -> io::Result<String> {
    // SAFETY: the pseudo handle of the current process needs no closing.
    token_user(unsafe { GetCurrentProcess() })
}

/// The SID of the user process `pid` runs as.
pub fn process_user_sid(pid: u32) -> io::Result<String> {
    // SAFETY: plain OpenProcess; the handle is closed by `Owned`.
    let process = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
    if process.is_null() {
        return Err(io::Error::last_os_error());
    }
    let process = Owned(process);
    token_user(process.0)
}

/// The PID of the server end of the connected pipe `pipe`.
pub fn pipe_server_pid(pipe: &impl AsRawHandle) -> io::Result<u32> {
    let mut pid = 0u32;
    // SAFETY: a pipe handle and an out pointer.
    if unsafe { GetNamedPipeServerProcessId(pipe.as_raw_handle() as HANDLE, &mut pid) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(pid)
}

/// The security descriptor written as `sddl`.
fn descriptor(sddl: &str) -> io::Result<Local> {
    let sddl = wide(sddl);
    let mut descriptor: PSECURITY_DESCRIPTOR = null_mut();
    // SAFETY: a NUL-terminated SDDL string and an out pointer.
    if unsafe {
        ConvertStringSecurityDescriptorToSecurityDescriptorW(
            sddl.as_ptr(),
            SDDL_REVISION_1,
            &mut descriptor,
            null_mut(),
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    Ok(Local(descriptor))
}

fn wide_path(path: &Path) -> Vec<u16> {
    use std::os::windows::ffi::OsStrExt;
    path.as_os_str().encode_wide().chain(Some(0)).collect()
}

/// Creates `dir` and its missing parents, each with the private descriptor
/// of [`crate::private::sddl`] from the start. Existing directories are
/// left as they are; `dir` itself, existing as a file, a symbolic link or a
/// junction, is refused ([`crate::private::existing_dir`]).
pub fn create_private_dir_all(dir: &Path) -> io::Result<()> {
    let missing: Vec<&Path> = dir
        .ancestors()
        .take_while(|path| !path.as_os_str().is_empty() && fs::symlink_metadata(path).is_err())
        .collect();
    if missing.is_empty() {
        return crate::private::existing_dir(&fs::symlink_metadata(dir)?, dir);
    }
    let private = descriptor(&crate::private::sddl(&current_user_sid()?, true))?;
    let attributes = SECURITY_ATTRIBUTES {
        nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
        lpSecurityDescriptor: private.0,
        bInheritHandle: 0,
    };
    for path in missing.into_iter().rev() {
        let name = wide_path(path);
        // SAFETY: a NUL-terminated path and attributes whose descriptor
        // lives until the end of this function.
        if unsafe { CreateDirectoryW(name.as_ptr(), &attributes) } == 0 {
            let error = io::Error::last_os_error();
            // Created meanwhile by someone else: left as it is if it is a
            // real directory (not followed through a link).
            if error.raw_os_error() == Some(ERROR_ALREADY_EXISTS as i32) {
                crate::private::existing_dir(&fs::symlink_metadata(path)?, path)?;
                continue;
            }
            return Err(error);
        }
    }
    Ok(())
}

/// Gives `path` the private descriptor: the user as owner and a protected
/// DACL for the user and SYSTEM (inherited by children of a directory).
pub fn make_private(path: &Path, dir: bool) -> io::Result<()> {
    let private = descriptor(&crate::private::sddl(&current_user_sid()?, dir))?;
    let (mut owner, mut dacl): (PSID, *mut ACL) = (null_mut(), null_mut());
    let (mut defaulted, mut present) = (0, 0);
    // SAFETY: a valid descriptor and out pointers into it, used while
    // `private` lives.
    unsafe {
        if GetSecurityDescriptorOwner(private.0, &mut owner, &mut defaulted) == 0
            || GetSecurityDescriptorDacl(private.0, &mut present, &mut dacl, &mut defaulted) == 0
        {
            return Err(io::Error::last_os_error());
        }
    }
    let name = wide_path(path);
    // SAFETY: a NUL-terminated path, and SID and ACL pointers into `private`.
    let status = unsafe {
        SetNamedSecurityInfoW(
            name.as_ptr(),
            SE_FILE_OBJECT,
            OWNER_SECURITY_INFORMATION
                | DACL_SECURITY_INFORMATION
                | PROTECTED_DACL_SECURITY_INFORMATION,
            owner,
            null_mut(),
            dacl,
            null_mut(),
        )
    };
    if status != 0 {
        return Err(io::Error::from_raw_os_error(status as i32));
    }
    Ok(())
}

/// A security descriptor with a protected DACL that grants full access to
/// one SID and nothing to anyone else.
pub struct PrivateSecurity(Local);

// SAFETY: the descriptor is immutable memory owned by this value.
unsafe impl Send for PrivateSecurity {}
unsafe impl Sync for PrivateSecurity {}

impl PrivateSecurity {
    pub fn for_sid(sid: &str) -> io::Result<Self> {
        descriptor(&format!("D:P(A;;GA;;;{sid})")).map(PrivateSecurity)
    }

    /// Attributes that point at this descriptor; valid while `self` lives.
    pub fn attributes(&self) -> SECURITY_ATTRIBUTES {
        SECURITY_ATTRIBUTES {
            nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: self.0.0,
            bInheritHandle: 0,
        }
    }
}

/// Owner SID and DACL (`None`: null DACL) of an open file or directory.
/// The handle needs READ_CONTROL access.
pub fn file_security(handle: RawHandle) -> io::Result<(String, Option<Vec<Ace>>)> {
    let mut owner: PSID = null_mut();
    let mut dacl: *mut ACL = null_mut();
    let mut descriptor: PSECURITY_DESCRIPTOR = null_mut();
    // SAFETY: a file handle and out pointers; owner and DACL point into the
    // returned descriptor, freed by `Local` after the last use below.
    let status = unsafe {
        GetSecurityInfo(
            handle as HANDLE,
            SE_FILE_OBJECT,
            OWNER_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION,
            &mut owner,
            null_mut(),
            &mut dacl,
            null_mut(),
            &mut descriptor,
        )
    };
    if status != 0 {
        return Err(io::Error::from_raw_os_error(status as i32));
    }
    let _descriptor = Local(descriptor);
    // SAFETY: the owner SID is valid while the descriptor lives.
    let owner = unsafe { sid_string(owner) }?;
    if dacl.is_null() {
        return Ok((owner, None));
    }
    let mut info = ACL_SIZE_INFORMATION::default();
    // SAFETY: a valid ACL and a buffer of the given size.
    if unsafe {
        GetAclInformation(
            dacl,
            (&raw mut info).cast(),
            std::mem::size_of::<ACL_SIZE_INFORMATION>() as u32,
            AclSizeInformation,
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    let mut aces = Vec::new();
    for index in 0..info.AceCount {
        let mut ace = null_mut();
        // SAFETY: index < AceCount of a valid ACL.
        if unsafe { GetAce(dacl, index, &mut ace) } == 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: every ACE starts with an ACE_HEADER.
        let header = unsafe { &*(ace as *const ACE_HEADER) };
        let inherit_only = header.AceFlags & INHERIT_ONLY_ACE != 0;
        match ace_kind(header.AceType) {
            AceKind::Deny => continue,
            AceKind::AllowWithSid => {
                // SAFETY: ACCESS_ALLOWED and ACCESS_ALLOWED_CALLBACK ACEs
                // share this layout; the SID starts at SidStart.
                let (mask, sid) = unsafe {
                    let allowed = &*(ace as *const ACCESS_ALLOWED_ACE);
                    (
                        allowed.Mask,
                        sid_string((&raw const allowed.SidStart) as PSID)?,
                    )
                };
                aces.push(Ace {
                    allow: true,
                    inherit_only,
                    mask,
                    sid,
                });
            }
            AceKind::Unreadable => {
                // Every ACE is at least a header and a mask (checked
                // against AceSize before reading).
                let mask = if usize::from(header.AceSize) >= 8 {
                    // SAFETY: the ACE is AceSize bytes long.
                    unsafe { (ace as *const u8).add(4).cast::<u32>().read_unaligned() }
                } else {
                    u32::MAX
                };
                aces.push(unreadable(header.AceType, inherit_only, mask));
            }
        }
    }
    Ok((owner, Some(aces)))
}
