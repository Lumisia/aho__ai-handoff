//! Reapplying an inheritable ACL can walk the entire IPC tree. Inspect just
//! the object itself first. An unknown descriptor or a failed query always
//! falls back to the existing icacls repair, never to an assumed success.
use std::os::windows::ffi::OsStrExt;
use std::path::Path;
use std::ptr::{addr_of_mut, null_mut};
use windows_sys::Win32::{
    Foundation::{CloseHandle, LocalFree, ERROR_SUCCESS},
    Security::{
        Authorization::{GetNamedSecurityInfoW, SE_FILE_OBJECT},
        EqualSid, GetAce, GetSecurityDescriptorControl, GetTokenInformation, IsValidAcl,
        IsValidSid, IsWellKnownSid, TokenUser, WinAuthenticatedUserSid,
        WinBuiltinAdministratorsSid, WinBuiltinUsersSid, WinLocalSystemSid, WinWorldSid,
        ACCESS_ALLOWED_ACE, ACE_HEADER, ACL, CONTAINER_INHERIT_ACE, DACL_SECURITY_INFORMATION,
        INHERITED_ACE, OBJECT_INHERIT_ACE, PSID, SE_DACL_PROTECTED, TOKEN_QUERY,
    },
    Storage::FileSystem::FILE_ALL_ACCESS,
    System::{
        SystemServices::{ACCESS_ALLOWED_ACE_TYPE, SE_TOKEN_USER},
        Threading::{GetCurrentProcess, OpenProcessToken},
    },
};

#[derive(Clone, Copy, PartialEq)]
pub(super) enum Policy {
    PrivateDir,
    PrivateFile,
    InheritedDir,
}

pub(super) fn matches(path: &Path, policy: Policy) -> bool {
    let mut name: Vec<_> = path.as_os_str().encode_wide().collect();
    if name.contains(&0) {
        return false;
    }
    name.push(0);
    let mut descriptor = null_mut();
    let mut acl = null_mut();
    let mut control = 0;
    let mut revision = 0;
    // SAFETY: the name is NUL-terminated. The ACL is borrowed from the
    // returned security descriptor and used only before LocalFree.
    unsafe {
        if GetNamedSecurityInfoW(
            name.as_ptr(),
            SE_FILE_OBJECT,
            DACL_SECURITY_INFORMATION,
            null_mut(),
            null_mut(),
            &mut acl,
            null_mut(),
            &mut descriptor,
        ) != ERROR_SUCCESS
        {
            return false;
        }
        let ok = !acl.is_null()
            && IsValidAcl(acl) != 0
            && GetSecurityDescriptorControl(descriptor, &mut control, &mut revision) != 0
            && (control & SE_DACL_PROTECTED != 0) == (policy != Policy::InheritedDir)
            && grants_match(acl, policy);
        LocalFree(descriptor);
        ok
    }
}

// SAFETY: acl must be a live, validated ACL returned by Windows.
unsafe fn grants_match(acl: *const ACL, policy: Policy) -> bool {
    let mut token = null_mut();
    if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) == 0 {
        return false;
    }
    // SE_TOKEN_USER holds both TOKEN_USER and the maximum-size SID it
    // points to. Keep it in place until all SID comparisons are done.
    let mut user = SE_TOKEN_USER::default();
    let mut len = 0;
    let read = GetTokenInformation(
        token,
        TokenUser,
        addr_of_mut!(user).cast(),
        size_of::<SE_TOKEN_USER>() as u32,
        &mut len,
    );
    CloseHandle(token);
    if read == 0 {
        return false;
    }

    let dir_flags = CONTAINER_INHERIT_ACE | OBJECT_INHERIT_ACE;
    let flags = match policy {
        Policy::PrivateDir => dir_flags,
        Policy::PrivateFile => 0,
        Policy::InheritedDir => dir_flags | INHERITED_ACE,
    };
    let (mut owner, mut system, mut admins) = (false, false, false);
    for index in 0..u32::from((*acl).AceCount) {
        let mut entry = null_mut();
        if GetAce(acl, index, &mut entry) == 0 {
            return false;
        }
        let header = *entry.cast::<ACE_HEADER>();
        if u32::from(header.AceType) != ACCESS_ALLOWED_ACE_TYPE {
            return false;
        }
        let inherited = u32::from(header.AceFlags) & INHERITED_ACE != 0;
        if inherited && policy != Policy::InheritedDir {
            return false;
        }
        // SidStart is the first DWORD of a variable-length SID. Check the
        // 8-byte SID header and its subauthority count before using Win32.
        let size = usize::from(header.AceSize);
        let prefix = std::mem::offset_of!(ACCESS_ALLOWED_ACE, SidStart) + 8;
        if size < prefix {
            return false;
        }
        let ace = entry.cast::<ACCESS_ALLOWED_ACE>();
        let sid: PSID = addr_of_mut!((*ace).SidStart).cast();
        if size < prefix + 4 * usize::from(*sid.cast::<u8>().add(1)) || IsValidSid(sid) == 0 {
            return false;
        }
        // Mirror /remove:g, retaining explicit grants such as the Codex
        // sandbox SID. Names from icacls output depend on the OS language.
        if IsWellKnownSid(sid, WinWorldSid) != 0
            || IsWellKnownSid(sid, WinAuthenticatedUserSid) != 0
            || IsWellKnownSid(sid, WinBuiltinUsersSid) != 0
        {
            return false;
        }
        if u32::from(header.AceFlags) == flags && (*ace).Mask == FILE_ALL_ACCESS {
            owner |= EqualSid(sid, user.Anonymous1.User.Sid) != 0;
            system |= IsWellKnownSid(sid, WinLocalSystemSid) != 0;
            admins |= IsWellKnownSid(sid, WinBuiltinAdministratorsSid) != 0;
        }
    }
    owner && system && admins
}

#[cfg(test)]
mod tests {
    use super::{matches, Policy};
    use crate::process::no_window_command;
    use crate::secure_fs::{ensure_inherited_subdir, ensure_private_dir};

    #[test]
    fn ipc_allows_extra_sandbox_grants_but_repairs_drift() {
        let tmp = tempfile::tempdir().unwrap();
        let ipc = tmp.path().join("ipc");
        let requests = ipc.join("requests");
        ensure_private_dir(&ipc).unwrap();
        let grant = |ace: &str| {
            no_window_command("icacls")
                .arg(&ipc)
                .args(["/grant:r", ace])
                .output()
                .unwrap()
                .status
                .success()
        };
        // A sandboxed test process can lack WRITE_DAC. Only skip if the
        // initial private ACL itself could not be staged.
        if !matches(&ipc, Policy::PrivateDir) {
            eprintln!("cannot stage a private ACL with this Windows token");
            return;
        }
        // Restricted Code is a well-known SID, independent of local accounts.
        assert!(grant("*S-1-5-12:(OI)(CI)R"));
        ensure_inherited_subdir(&requests).unwrap();
        assert!(matches(&ipc, Policy::PrivateDir));
        assert!(matches(&requests, Policy::InheritedDir));
        assert!(!matches(&requests, Policy::PrivateDir));

        // Admins still have full control, but the grant no longer propagates.
        assert!(no_window_command("icacls")
            .arg(&ipc)
            .args(["/remove:g", "*S-1-5-32-544"])
            .output()
            .unwrap()
            .status
            .success());
        assert!(grant("*S-1-5-32-544:F"));
        assert!(!matches(&ipc, Policy::PrivateDir));
        ensure_private_dir(&ipc).unwrap();
        assert!(matches(&ipc, Policy::PrivateDir));

        // A protected DACL alone does not rule out broad explicit grants.
        for sid in ["S-1-1-0", "S-1-5-11", "S-1-5-32-545"] {
            assert!(grant(&format!("*{sid}:(OI)(CI)R")));
            assert!(!matches(&ipc, Policy::PrivateDir), "{sid}");
            ensure_private_dir(&ipc).unwrap();
            assert!(matches(&ipc, Policy::PrivateDir), "{sid}");
        }
    }
}
