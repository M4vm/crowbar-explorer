//! Installing and removing the service (from an elevated prompt).
//!
//! - The exe is copied to `Program Files\Crowbar Explorer\` and runs from
//!   there: only administrators can replace it. Never from `target\`.
//! - Its data (index, log) lives in `ProgramData\Crowbar Explorer\`, made with
//!   a DACL for SYSTEM and Administrators only. A folder of that name made
//!   earlier by someone else (or a link) is removed first, so the service
//!   never writes where another user can point it.
//! - The service runs as LocalSystem, starts with Windows, keeps only
//!   `SeChangeNotifyPrivilege`, and is restarted when it fails.

use anyhow::{bail, Context, Result};
use crowbar_index::pipe::sid_string;
use std::ffi::{c_void, OsString};
use std::os::windows::ffi::OsStringExt;
use std::os::windows::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use windows::core::{GUID, HSTRING, PCWSTR, PWSTR};
use windows::Win32::Foundation::{LocalFree, ERROR_ACCESS_DENIED, HLOCAL};
use windows::Win32::Security::Authorization::{
    ConvertStringSecurityDescriptorToSecurityDescriptorW, GetNamedSecurityInfoW, SDDL_REVISION_1,
    SE_FILE_OBJECT,
};
use windows::Win32::Security::{
    OWNER_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR, PSID, SECURITY_ATTRIBUTES,
};
use windows::Win32::Storage::FileSystem::{
    CreateDirectoryW, MoveFileExW, DELETE, MOVEFILE_DELAY_UNTIL_REBOOT,
};
use windows::Win32::System::Com::CoTaskMemFree;
use windows::Win32::System::Services::{
    ChangeServiceConfig2W, ChangeServiceConfigW, CloseServiceHandle, ControlService,
    CreateServiceW, DeleteService, OpenSCManagerW, OpenServiceW, QueryServiceStatus, StartServiceW,
    SC_ACTION, SC_ACTION_RESTART, SC_HANDLE, SC_MANAGER_CONNECT, SC_MANAGER_CREATE_SERVICE,
    SERVICE_AUTO_START, SERVICE_CHANGE_CONFIG, SERVICE_CONFIG_DESCRIPTION,
    SERVICE_CONFIG_FAILURE_ACTIONS, SERVICE_CONFIG_FAILURE_ACTIONS_FLAG,
    SERVICE_CONFIG_REQUIRED_PRIVILEGES_INFO, SERVICE_CONTROL_STOP, SERVICE_DESCRIPTIONW,
    SERVICE_ERROR_NORMAL, SERVICE_FAILURE_ACTIONSW, SERVICE_FAILURE_ACTIONS_FLAG,
    SERVICE_QUERY_STATUS, SERVICE_REQUIRED_PRIVILEGES_INFOW, SERVICE_RUNNING, SERVICE_START,
    SERVICE_STATUS, SERVICE_STOP, SERVICE_STOPPED, SERVICE_WIN32_OWN_PROCESS,
};
use windows::Win32::UI::Shell::{
    FOLDERID_ProgramData, FOLDERID_ProgramFiles, SHGetKnownFolderPath, KF_FLAG_DEFAULT,
};

pub const SERVICE_NAME: &str = "CrowbarIndex";
const DISPLAY_NAME: &str = "Crowbar Explorer index";
const DESCRIPTION: &str = "Keeps a file-name index of the local NTFS drives for Crowbar \
    Explorer's search. Search results can include names, sizes and dates in folders you cannot \
    open.";
const EXE: &str = "crowbar-helper.exe";
/// Owner Administrators; SYSTEM and Administrators full control, inherited;
/// nothing inherited from ProgramData (which lets every user create files).
const DIR_SDDL: &str = "O:BAD:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)";
const ERROR_SERVICE_DOES_NOT_EXIST: i32 = 1060;
const ERROR_SERVICE_NOT_ACTIVE: i32 = 1062;

/// A folder's place as Windows has it for this machine. Not from the
/// environment: the user can set that for a process that is then elevated.
fn known_dir(id: &GUID) -> Result<PathBuf> {
    // SAFETY: `id` is a live GUID; no token means this process's own user.
    let text = unsafe { SHGetKnownFolderPath(id, KF_FLAG_DEFAULT, None) }
        .context("finding the program and data folders")?;
    // SAFETY: a NUL-terminated string from the call above.
    let path = PathBuf::from(OsString::from_wide(unsafe { text.as_wide() }));
    // SAFETY: allocated by the call for us; freed once, not used after.
    unsafe { CoTaskMemFree(Some(text.0 as *const c_void)) };
    Ok(path)
}

/// `C:\Program Files\Crowbar Explorer`
pub fn program_dir() -> Result<PathBuf> {
    Ok(known_dir(&FOLDERID_ProgramFiles)?.join("Crowbar Explorer"))
}

/// `C:\ProgramData\Crowbar Explorer`
pub fn data_dir() -> Result<PathBuf> {
    Ok(known_dir(&FOLDERID_ProgramData)?.join("Crowbar Explorer"))
}

pub fn index_dir() -> Result<PathBuf> {
    Ok(data_dir()?.join("index"))
}

pub fn install(user: &str) -> Result<()> {
    let scm = Sc::manager(SC_MANAGER_CONNECT | SC_MANAGER_CREATE_SERVICE)?;
    let access = SERVICE_QUERY_STATUS | SERVICE_STOP | SERVICE_START | SERVICE_CHANGE_CONFIG;
    let existing = scm.service(access)?;
    if let Some(service) = &existing {
        println!("Stopping the installed helper…");
        service.stop_and_wait(Duration::from_secs(60))?;
    }
    let exe = copy_exe()?;
    println!("Copied to {}", exe.display());
    let data = data_dir()?;
    secure_dir(&data)?;
    println!(
        "Data folder {} (SYSTEM and Administrators only)",
        data.display()
    );
    let exe = exe
        .to_str()
        .context("the Program Files path is not Unicode")?;
    let command = HSTRING::from(format!("\"{exe}\" service --user {user}"));
    let display = HSTRING::from(DISPLAY_NAME);
    let service = match existing {
        Some(service) => {
            // SAFETY: the handle is live; the strings are NUL-terminated and
            // outlive the call; null arguments mean "no change".
            unsafe {
                ChangeServiceConfigW(
                    service.0,
                    SERVICE_WIN32_OWN_PROCESS,
                    SERVICE_AUTO_START,
                    SERVICE_ERROR_NORMAL,
                    &command,
                    PCWSTR::null(),
                    None,
                    PCWSTR::null(),
                    PCWSTR::null(),
                    PCWSTR::null(),
                    &display,
                )
            }
            .context("updating the service")?;
            service
        }
        None => {
            // SAFETY: the manager handle is live; the strings are
            // NUL-terminated and outlive the call; a null account is LocalSystem.
            let handle = unsafe {
                CreateServiceW(
                    scm.0,
                    &HSTRING::from(SERVICE_NAME),
                    &display,
                    access,
                    SERVICE_WIN32_OWN_PROCESS,
                    SERVICE_AUTO_START,
                    SERVICE_ERROR_NORMAL,
                    &command,
                    PCWSTR::null(),
                    None,
                    PCWSTR::null(),
                    PCWSTR::null(),
                    PCWSTR::null(),
                )
            }
            .context("creating the service")?;
            Sc(handle)
        }
    };
    service.configure()?;
    // SAFETY: the handle is live; no arguments.
    unsafe { StartServiceW(service.0, None) }.context("starting the service")?;
    service.wait_running(Duration::from_secs(30))?;
    println!("Service {SERVICE_NAME} is running for {user}. Check it with: crowbar-helper status");
    Ok(())
}

/// Removes the service, its data and its exe. With `keep_exe` this exe itself
/// is left to the caller: the uninstaller deletes it once we have ended.
pub fn uninstall(keep_exe: bool) -> Result<()> {
    let scm = Sc::manager(SC_MANAGER_CONNECT)?;
    match scm.service(SERVICE_STOP | SERVICE_QUERY_STATUS | DELETE.0)? {
        Some(service) => {
            service.stop_and_wait(Duration::from_secs(60))?;
            // SAFETY: the handle is live and was opened with DELETE.
            unsafe { DeleteService(service.0) }.context("removing the service")?;
            println!("Removed the service {SERVICE_NAME}");
        }
        None => println!("No service {SERVICE_NAME} installed"),
    }
    let data = data_dir()?;
    match std::fs::symlink_metadata(&data) {
        Ok(m) if is_link(&m) => {
            std::fs::remove_dir(&data).or_else(|_| std::fs::remove_file(&data))?
        }
        Ok(_) => std::fs::remove_dir_all(&data)
            .with_context(|| format!("removing {}", data.display()))?,
        Err(_) => {}
    }
    println!("Removed {}", data.display());
    let exe = program_dir()?.join(EXE);
    if exe.exists() {
        if !is_current_exe(&exe) {
            std::fs::remove_file(&exe).with_context(|| format!("removing {}", exe.display()))?;
            println!("Removed {}", exe.display());
        } else if !keep_exe {
            remove_at_restart(&exe)?;
            println!(
                "{} is running now; it is removed at the next restart",
                exe.display()
            );
        }
    }
    let _ = std::fs::remove_dir(program_dir()?); // only if nothing else is there
    Ok(())
}

/// Deletes the running exe at the next restart. It gets a name of its own
/// first: an exe installed under the old name before then must stay.
fn remove_at_restart(exe: &Path) -> Result<()> {
    let old = exe.with_file_name(format!("{EXE}.{}.old", std::process::id()));
    std::fs::rename(exe, &old).with_context(|| format!("renaming {}", exe.display()))?;
    let wide = HSTRING::from(old.as_os_str());
    // SAFETY: the path is NUL-terminated; a null target means delete.
    unsafe { MoveFileExW(&wide, PCWSTR::null(), MOVEFILE_DELAY_UNTIL_REBOOT) }
        .context("scheduling the helper's removal")?;
    // Then the folder; Windows leaves it if something is in it by then.
    let wide = HSTRING::from(program_dir()?.as_os_str());
    // SAFETY: as above.
    let _ = unsafe { MoveFileExW(&wide, PCWSTR::null(), MOVEFILE_DELAY_UNTIL_REBOOT) };
    Ok(())
}

/// Copies this exe into Program Files (unless it already runs from there).
fn copy_exe() -> Result<PathBuf> {
    let dir = program_dir()?;
    let target = dir.join(EXE);
    if is_current_exe(&target) {
        return Ok(target);
    }
    let me = std::env::current_exe().context("finding this exe")?;
    std::fs::create_dir_all(&dir).with_context(|| format!("creating {}", dir.display()))?;
    let new = dir.join(format!("{EXE}.new"));
    std::fs::copy(&me, &new).with_context(|| format!("copying to {}", new.display()))?;
    std::fs::rename(&new, &target).with_context(|| format!("replacing {}", target.display()))?;
    Ok(target)
}

fn is_current_exe(path: &Path) -> bool {
    let canon = |p: &Path| std::fs::canonicalize(p).ok();
    std::env::current_exe()
        .ok()
        .and_then(|me| canon(&me))
        .is_some_and(|me| canon(path) == Some(me))
}

fn is_link(m: &std::fs::Metadata) -> bool {
    const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
    m.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
}

/// Makes `path` a folder only SYSTEM and Administrators can change: keeps one
/// an earlier install made, replaces anything else.
fn secure_dir(path: &Path) -> Result<()> {
    match std::fs::symlink_metadata(path) {
        Ok(m) if is_link(&m) || !m.is_dir() => {
            // Remove the link itself, never what it points to.
            std::fs::remove_dir(path)
                .or_else(|_| std::fs::remove_file(path))
                .with_context(|| format!("removing the link {}", path.display()))?;
        }
        Ok(_) => {
            let owner = owner_of(path)?;
            if owner == "S-1-5-18" || owner == "S-1-5-32-544" {
                return Ok(());
            }
            println!("{} was made by {owner}; replacing it", path.display());
            std::fs::remove_dir_all(path)
                .with_context(|| format!("removing {}", path.display()))?;
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(e).with_context(|| format!("checking {}", path.display())),
    }
    let sd = Descriptor::from_sddl(DIR_SDDL)?;
    let attributes = SECURITY_ATTRIBUTES {
        nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
        lpSecurityDescriptor: sd.0 .0,
        bInheritHandle: false.into(),
    };
    let wide = HSTRING::from(path.as_os_str());
    // SAFETY: the path is NUL-terminated; `attributes` and the descriptor it
    // points to outlive the call. Fails if the folder appeared meanwhile.
    unsafe { CreateDirectoryW(&wide, Some(&attributes)) }.with_context(|| {
        format!(
            "creating {} (run install again if it reappeared)",
            path.display()
        )
    })
}

/// The string SID of the owner of a file or folder.
fn owner_of(path: &Path) -> Result<String> {
    let wide = HSTRING::from(path.as_os_str());
    let mut owner = PSID::default();
    let mut sd = PSECURITY_DESCRIPTOR::default();
    // SAFETY: the path is NUL-terminated; on success `owner` points into `sd`,
    // freed below after the SID is copied out.
    let err = unsafe {
        GetNamedSecurityInfoW(
            &wide,
            SE_FILE_OBJECT,
            OWNER_SECURITY_INFORMATION,
            Some(&mut owner),
            None,
            None,
            None,
            &mut sd,
        )
    };
    if err.0 != 0 {
        bail!("reading the owner of {}: error {}", path.display(), err.0);
    }
    let sid = sid_string(owner);
    // SAFETY: `sd` was allocated by GetNamedSecurityInfoW for the caller.
    unsafe { LocalFree(Some(HLOCAL(sd.0))) };
    Ok(sid?)
}

/// A service manager or service handle, closed on drop.
struct Sc(SC_HANDLE);

impl Drop for Sc {
    fn drop(&mut self) {
        // SAFETY: the handle came from OpenSCManagerW/OpenServiceW/CreateServiceW
        // and is closed once.
        let _ = unsafe { CloseServiceHandle(self.0) };
    }
}

impl Sc {
    fn manager(access: u32) -> Result<Self> {
        // SAFETY: local machine, default database.
        match unsafe { OpenSCManagerW(PCWSTR::null(), PCWSTR::null(), access) } {
            Ok(h) => Ok(Self(h)),
            Err(e) if e.code() == ERROR_ACCESS_DENIED.to_hresult() => {
                bail!("this needs an administrator prompt (right-click the terminal, Run as administrator)")
            }
            Err(e) => Err(e).context("opening the service manager"),
        }
    }

    /// Our service, or `None` if it is not installed.
    fn service(&self, access: u32) -> Result<Option<Self>> {
        // SAFETY: the manager handle is live; the name is NUL-terminated.
        match unsafe { OpenServiceW(self.0, &HSTRING::from(SERVICE_NAME), access) } {
            Ok(h) => Ok(Some(Self(h))),
            Err(e) if e.code().0 as u32 == 0x8007_0000 | ERROR_SERVICE_DOES_NOT_EXIST as u32 => {
                Ok(None)
            }
            Err(e) => Err(e).context("opening the service"),
        }
    }

    fn status(&self) -> Result<SERVICE_STATUS> {
        let mut status = SERVICE_STATUS::default();
        // SAFETY: the handle is live; `status` is written within its size.
        unsafe { QueryServiceStatus(self.0, &mut status) }.context("reading the service state")?;
        Ok(status)
    }

    fn stop_and_wait(&self, timeout: Duration) -> Result<()> {
        if self.status()?.dwCurrentState == SERVICE_STOPPED {
            return Ok(());
        }
        let mut status = SERVICE_STATUS::default();
        // SAFETY: the handle is live and was opened with SERVICE_STOP.
        if let Err(e) = unsafe { ControlService(self.0, SERVICE_CONTROL_STOP, &mut status) } {
            if e.code().0 as u32 != 0x8007_0000 | ERROR_SERVICE_NOT_ACTIVE as u32 {
                return Err(e).context("stopping the service");
            }
        }
        let deadline = Instant::now() + timeout;
        while self.status()?.dwCurrentState != SERVICE_STOPPED {
            if Instant::now() > deadline {
                bail!("the service did not stop within {} s", timeout.as_secs());
            }
            std::thread::sleep(Duration::from_millis(200));
        }
        Ok(())
    }

    fn wait_running(&self, timeout: Duration) -> Result<()> {
        let deadline = Instant::now() + timeout;
        loop {
            let status = self.status()?;
            if status.dwCurrentState == SERVICE_RUNNING {
                return Ok(());
            }
            if status.dwCurrentState == SERVICE_STOPPED {
                bail!(
                    "the service stopped at once (code {}); see {}",
                    status.dwServiceSpecificExitCode.max(status.dwWin32ExitCode),
                    data_dir()?.join("helper.log").display()
                );
            }
            if Instant::now() > deadline {
                bail!("the service did not start within {} s", timeout.as_secs());
            }
            std::thread::sleep(Duration::from_millis(200));
        }
    }

    /// Description, the one privilege it keeps, and restarts when it fails.
    fn configure(&self) -> Result<()> {
        let mut description: Vec<u16> = DESCRIPTION.encode_utf16().chain([0]).collect();
        let info = SERVICE_DESCRIPTIONW {
            lpDescription: PWSTR(description.as_mut_ptr()),
        };
        // SAFETY: the handle is live; `info` and the string it points to
        // outlive the call.
        unsafe {
            ChangeServiceConfig2W(
                self.0,
                SERVICE_CONFIG_DESCRIPTION,
                Some(&info as *const _ as *const c_void),
            )
        }
        .context("setting the description")?;
        // A list of NUL-terminated names, ended by an empty one.
        let mut privileges: Vec<u16> = "SeChangeNotifyPrivilege"
            .encode_utf16()
            .chain([0, 0])
            .collect();
        let info = SERVICE_REQUIRED_PRIVILEGES_INFOW {
            pmszRequiredPrivileges: PWSTR(privileges.as_mut_ptr()),
        };
        // SAFETY: as above.
        unsafe {
            ChangeServiceConfig2W(
                self.0,
                SERVICE_CONFIG_REQUIRED_PRIVILEGES_INFO,
                Some(&info as *const _ as *const c_void),
            )
        }
        .context("limiting the privileges")?;
        let mut actions = [
            SC_ACTION {
                Type: SC_ACTION_RESTART,
                Delay: 10_000,
            },
            SC_ACTION {
                Type: SC_ACTION_RESTART,
                Delay: 60_000,
            },
            // This one repeats: a service that cannot run should not load its
            // index every minute.
            SC_ACTION {
                Type: SC_ACTION_RESTART,
                Delay: 600_000,
            },
        ];
        let info = SERVICE_FAILURE_ACTIONSW {
            dwResetPeriod: 24 * 60 * 60,
            lpRebootMsg: PWSTR::null(),
            lpCommand: PWSTR::null(),
            cActions: actions.len() as u32,
            lpsaActions: actions.as_mut_ptr(),
        };
        // SAFETY: as above; the handle was opened with SERVICE_START, which
        // restart actions need.
        unsafe {
            ChangeServiceConfig2W(
                self.0,
                SERVICE_CONFIG_FAILURE_ACTIONS,
                Some(&info as *const _ as *const c_void),
            )
        }
        .context("setting restart after a failure")?;
        // Without this, Windows restarts it only after a crash, not when it
        // ends with an error of its own.
        let info = SERVICE_FAILURE_ACTIONS_FLAG {
            fFailureActionsOnNonCrashFailures: true.into(),
        };
        // SAFETY: as above.
        unsafe {
            ChangeServiceConfig2W(
                self.0,
                SERVICE_CONFIG_FAILURE_ACTIONS_FLAG,
                Some(&info as *const _ as *const c_void),
            )
        }
        .context("setting restart after an error")?;
        Ok(())
    }
}

/// A security descriptor from an SDDL string, freed on drop.
struct Descriptor(PSECURITY_DESCRIPTOR);

impl Descriptor {
    fn from_sddl(sddl: &str) -> Result<Self> {
        let mut sd = PSECURITY_DESCRIPTOR::default();
        // SAFETY: the string is NUL-terminated; `sd` receives a LocalAlloc'd
        // descriptor that Drop frees.
        unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                &HSTRING::from(sddl),
                SDDL_REVISION_1,
                &mut sd,
                None,
            )
        }
        .context("building the folder's security descriptor")?;
        Ok(Self(sd))
    }
}

impl Drop for Descriptor {
    fn drop(&mut self) {
        // SAFETY: allocated by ConvertStringSecurityDescriptorToSecurityDescriptorW
        // and freed once.
        unsafe { LocalFree(Some(HLOCAL(self.0 .0))) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn folders_and_descriptor() {
        assert!(program_dir()
            .unwrap()
            .ends_with(r"Program Files\Crowbar Explorer"));
        assert!(data_dir()
            .unwrap()
            .ends_with(r"ProgramData\Crowbar Explorer"));
        assert!(index_dir().unwrap().starts_with(data_dir().unwrap()));
        assert!(Descriptor::from_sddl(DIR_SDDL).is_ok());
    }

    #[test]
    fn owners_are_read() {
        let dir = std::env::temp_dir();
        let owner = owner_of(&dir).unwrap();
        assert!(owner.starts_with("S-1-5-"), "{owner}");
    }
}
