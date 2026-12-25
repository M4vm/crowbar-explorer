//! The account the helper is installed for.

use crowbar_index::pipe::sid_string;
use std::ffi::c_void;
use windows::core::{HSTRING, PCWSTR, PWSTR};
use windows::Win32::Security::{LookupAccountNameW, SidTypeUser, PSID, SID_NAME_USE};
use windows::Win32::System::RemoteDesktop::{
    WTSDomainName, WTSFreeMemory, WTSQuerySessionInformationW, WTSUserName, WTS_CURRENT_SESSION,
    WTS_INFO_CLASS,
};

/// The SID of the account signed in to this desktop. Not always the one this
/// process runs as: a standard user's elevation prompt asks for an
/// administrator's password, and then it is the administrator's. `None` when
/// nobody is signed in here (a service, a remote shell) or Windows cannot say.
pub fn signed_in_sid() -> Option<String> {
    let user = session_text(WTSUserName).filter(|u| !u.is_empty())?;
    let name = match session_text(WTSDomainName).filter(|d| !d.is_empty()) {
        Some(domain) => format!(r"{domain}\{user}"),
        None => user,
    };
    sid_of(&name)
}

fn session_text(what: WTS_INFO_CLASS) -> Option<String> {
    let mut text = PWSTR::null();
    let mut bytes = 0;
    // SAFETY: this machine and session; on success `text` receives a
    // NUL-terminated string that is freed below.
    unsafe { WTSQuerySessionInformationW(None, WTS_CURRENT_SESSION, what, &mut text, &mut bytes) }
        .ok()?;
    if text.is_null() {
        return None;
    }
    // SAFETY: NUL-terminated and not freed yet.
    let read = unsafe { text.to_string() }.ok();
    // SAFETY: allocated by the call above, freed once, not used after.
    unsafe { WTSFreeMemory(text.0 as *mut c_void) };
    read
}

/// The SID of the user account `name` (`DOMAIN\user`).
fn sid_of(name: &str) -> Option<String> {
    let name = HSTRING::from(name);
    // u32s, so that the SID in it is aligned. 68 bytes is the longest SID.
    let mut sid = [0u32; 17];
    let mut sid_len = size_of_val(&sid) as u32;
    let mut domain = [0u16; 256];
    let mut domain_len = domain.len() as u32;
    let mut kind = SID_NAME_USE::default();
    let psid = PSID(sid.as_mut_ptr().cast());
    // SAFETY: the name is NUL-terminated; both buffers are as long as said and
    // outlive the call.
    unsafe {
        LookupAccountNameW(
            PCWSTR::null(),
            &name,
            Some(psid),
            &mut sid_len,
            Some(PWSTR(domain.as_mut_ptr())),
            &mut domain_len,
            &mut kind,
        )
    }
    .ok()?;
    if kind != SidTypeUser {
        return None;
    }
    sid_string(psid).ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crowbar_index::pipe::{current_user_sid, is_sid};

    #[test]
    fn the_signed_in_account_is_a_user() {
        if let Some(sid) = signed_in_sid() {
            assert!(is_sid(&sid), "{sid}");
        }
        let me = format!(
            r"{}\{}",
            std::env::var("USERDOMAIN").unwrap(),
            std::env::var("USERNAME").unwrap()
        );
        assert_eq!(sid_of(&me), Some(current_user_sid().unwrap()));
        assert_eq!(sid_of("Administrators"), None, "a group");
        assert_eq!(sid_of("no such account here"), None);
    }
}
