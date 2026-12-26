//! Windows security descriptor for the backup staging file.

use std::ffi::{CStr, c_void};
use std::fs::File;
use std::io;
use std::os::windows::ffi::OsStrExt;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::path::{Component, Path, Prefix};
use std::ptr;
use windows_sys::Win32::{
    Foundation::{GENERIC_WRITE, INVALID_HANDLE_VALUE, LocalFree, MAX_PATH},
    Security::{
        Authorization::{
            ConvertSidToStringSidA, ConvertStringSecurityDescriptorToSecurityDescriptorA,
            SDDL_REVISION_1,
        },
        GetTokenInformation, SE_SID, SECURITY_ATTRIBUTES, TOKEN_QUERY, TOKEN_USER, TokenUser,
    },
    Storage::FileSystem::{
        CREATE_NEW, CreateFileW, FILE_ATTRIBUTE_NORMAL, FILE_SHARE_DELETE, FILE_SHARE_READ,
        FILE_SHARE_WRITE,
    },
    System::Threading::{GetCurrentProcess, OpenProcessToken},
};

/// `TokenUser` includes a pointer to a SID stored after its header.
#[repr(C)]
#[derive(Default)]
struct UserBuffer {
    header: TOKEN_USER,
    sid_storage: SE_SID,
}

fn current_user() -> io::Result<Box<UserBuffer>> {
    let mut token = ptr::null_mut();
    // SAFETY: the output slot receives an owned token handle on success.
    if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) } == 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: OpenProcessToken transferred ownership above.
    let token = unsafe { OwnedHandle::from_raw_handle(token) };
    let mut user = Box::<UserBuffer>::default();
    let mut length = 0;
    // SAFETY: the buffer is aligned for TOKEN_USER and has room for the largest
    // Windows SID. Its address stays stable when the box is returned.
    if unsafe {
        GetTokenInformation(
            token.as_raw_handle(),
            TokenUser,
            (&raw mut *user).cast(),
            size_of::<UserBuffer>() as u32,
            &mut length,
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    Ok(user)
}

struct LocalAllocation(*mut c_void);

impl Drop for LocalAllocation {
    fn drop(&mut self) {
        // SAFETY: the Win32 descriptor and SID conversion functions allocate with LocalAlloc.
        unsafe { LocalFree(self.0) };
    }
}

fn owner_security() -> io::Result<LocalAllocation> {
    let user = current_user()?;
    let mut sid = ptr::null_mut();
    // SAFETY: the token buffer owns the SID, and sid receives an allocated ASCII string.
    if unsafe { ConvertSidToStringSidA(user.header.User.Sid, &mut sid) } == 0 {
        return Err(io::Error::last_os_error());
    }
    let sid = LocalAllocation(sid.cast());
    // SAFETY: ConvertSidToStringSidA returns a NUL-terminated string.
    let sid = unsafe { CStr::from_ptr(sid.0.cast()) }.to_string_lossy();
    let sddl = format!("O:{sid}D:P(A;;FA;;;{sid})\0");
    let mut descriptor = ptr::null_mut();
    // SAFETY: sddl is NUL-terminated, and the result is independently allocated.
    if unsafe {
        ConvertStringSecurityDescriptorToSecurityDescriptorA(
            sddl.as_ptr(),
            SDDL_REVISION_1,
            &mut descriptor,
            ptr::null_mut(),
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    Ok(LocalAllocation(descriptor))
}

/// Preserve std's support for long paths when opening the file through Win32.
fn wide_path(path: &Path) -> io::Result<Vec<u16>> {
    let absolute = std::path::absolute(path)?;
    let wide: Vec<_> = absolute.as_os_str().encode_wide().collect();
    let (mut prefix, mut start) = ("", 0);
    if wide.len() + 1 >= MAX_PATH as usize
        && let Some(Component::Prefix(component)) = absolute.components().next()
    {
        (prefix, start) = match component.kind() {
            Prefix::Disk(_) => (r"\\?\", 0),
            Prefix::UNC(..) => (r"\\?\UNC\", 2),
            Prefix::DeviceNS(_) => (r"\\?\", 4),
            _ => ("", 0),
        };
    }
    Ok(prefix
        .encode_utf16()
        .chain(wide[start..].iter().copied())
        .chain([0])
        .collect())
}

pub(super) fn create_private(path: &Path) -> io::Result<File> {
    let path = wide_path(path)?;
    let security = owner_security()?;
    let attributes = SECURITY_ATTRIBUTES {
        nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
        lpSecurityDescriptor: security.0,
        bInheritHandle: 0,
    };
    // SAFETY: the path and descriptor remain live for creation. CREATE_NEW
    // refuses collisions. SQLite must be able to reopen this file for writing.
    let handle = unsafe {
        CreateFileW(
            path.as_ptr(),
            GENERIC_WRITE,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            &attributes,
            CREATE_NEW,
            FILE_ATTRIBUTE_NORMAL,
            ptr::null_mut(),
        )
    };
    if handle == INVALID_HANDLE_VALUE {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: CreateFileW returned an owned file handle.
    Ok(unsafe { File::from_raw_handle(handle) })
}

#[cfg(test)]
pub(super) fn assert_owner_only(file: &File) {
    use windows_sys::Win32::{
        Security::{
            ACCESS_ALLOWED_ACE, ACE_HEADER,
            Authorization::{GetSecurityInfo, SE_FILE_OBJECT},
            DACL_SECURITY_INFORMATION, EqualSid, GetAce, GetSecurityDescriptorControl,
            OWNER_SECURITY_INFORMATION, SE_DACL_PROTECTED,
        },
        Storage::FileSystem::FILE_ALL_ACCESS,
        System::SystemServices::ACCESS_ALLOWED_ACE_TYPE,
    };

    let user = current_user().unwrap();
    let mut owner = ptr::null_mut();
    let mut acl = ptr::null_mut();
    let mut descriptor = ptr::null_mut();
    // SAFETY: all output pointers are writable. The returned descriptor
    // owns the file's owner SID and ACL for the rest of the assertions.
    unsafe {
        assert_eq!(
            GetSecurityInfo(
                file.as_raw_handle(),
                SE_FILE_OBJECT,
                OWNER_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION,
                &mut owner,
                ptr::null_mut(),
                &mut acl,
                ptr::null_mut(),
                &mut descriptor,
            ),
            0
        );
        let descriptor = LocalAllocation(descriptor);
        let mut control = 0;
        let mut revision = 0;
        assert_ne!(
            GetSecurityDescriptorControl(descriptor.0, &mut control, &mut revision),
            0
        );
        assert_ne!(control & SE_DACL_PROTECTED, 0);
        assert!(!owner.is_null());
        assert_ne!(EqualSid(owner, user.header.User.Sid), 0);
        assert!(!acl.is_null());
        assert_eq!((*acl).AceCount, 1);
        let mut ace = ptr::null_mut();
        assert_ne!(GetAce(acl, 0, &mut ace), 0);
        let header = &*ace.cast::<ACE_HEADER>();
        assert_eq!(u32::from(header.AceType), ACCESS_ALLOWED_ACE_TYPE);
        assert_eq!(header.AceFlags, 0);
        assert!(usize::from(header.AceSize) >= size_of::<ACCESS_ALLOWED_ACE>());
        let ace = &*ace.cast::<ACCESS_ALLOWED_ACE>();
        assert_eq!(ace.Mask, FILE_ALL_ACCESS);
        assert_ne!(
            EqualSid((&raw const ace.SidStart).cast_mut().cast(), owner),
            0
        );
    }
}
