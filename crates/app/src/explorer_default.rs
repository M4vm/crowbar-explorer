//! Open folders in Crowbar: Win+E, and folders and drives opened by a
//! double-click or by another program, start Crowbar instead of File
//! Explorer. Opt-in, per user (HKCU), no administrator.
//!
//! Three keys under `HKCU\Software\Classes` (tested by hand first,
//! docs/PLAN.md, v1.8 step 2):
//! - `Directory\shell` and `Drive\shell`: a `crowbar` verb, made the default.
//!   These keys also hold other programs' verbs (VS Code, WizTree), so the
//!   way back removes only our verb and the default value while it names it,
//!   never the `shell` key.
//! - `CLSID\{52205fd8-...}\shell\opennewwindow\command`: what Win+E runs, with
//!   an empty `DelegateExecute` so the command is used.
//!
//! `Folder` is left alone: it also covers virtual folders (Recycle Bin, This
//! PC, Control Panel) that Crowbar cannot show.
//!
//! The logic works on a [`Hive`], so tests use one in memory; the registry
//! itself is [`Registry`] (Windows only). Registry calls are short but are
//! still I/O: callers run them on a thread of their own.

// The registry is Windows only; the logic builds everywhere so its tests
// also run on Linux, where nothing calls it.
#![cfg_attr(not(windows), allow(dead_code))]

use std::ffi::{OsStr, OsString};
use std::io;
use std::path::Path;

/// Our verb's name under `Directory\shell` and `Drive\shell`.
pub const VERB: &str = "crowbar";
/// The verb's name in the right-click menu (the default verb shows bold).
const LABEL: &str = "Open in Crowbar Explorer";
/// The shell folder Win+E opens: its `opennewwindow` verb is what runs.
const WIN_E: &str = r"CLSID\{52205fd8-5dfb-447d-801a-d0b52f2e83e1}";
const WIN_E_VERB: &str = r"CLSID\{52205fd8-5dfb-447d-801a-d0b52f2e83e1}\shell\opennewwindow";
const WIN_E_COMMAND: &str =
    r"CLSID\{52205fd8-5dfb-447d-801a-d0b52f2e83e1}\shell\opennewwindow\command";

/// Registry access, keys relative to the classes root. A missing key or
/// value reads as `None`, and removing one that is not there is no error.
pub trait Hive {
    /// A string value; `name` `None` is the key's default value.
    fn get(&self, key: &str, name: Option<&str>) -> io::Result<Option<OsString>>;
    /// Sets a string value, making the key (and its parents) if needed.
    fn set(&mut self, key: &str, name: Option<&str>, data: &OsStr) -> io::Result<()>;
    fn delete_value(&mut self, key: &str, name: Option<&str>) -> io::Result<()>;
    /// Removes the key with all its values and subkeys.
    fn delete_tree(&mut self, key: &str) -> io::Result<()>;
    /// Removes the key if it has neither values nor subkeys.
    fn delete_if_empty(&mut self, key: &str) -> io::Result<()>;
}

/// One value the setting writes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Value {
    pub key: String,
    /// `None`: the key's default value.
    pub name: Option<&'static str>,
    pub data: OsString,
}

/// Whether folders open in Crowbar.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Status {
    /// Nothing of ours in the registry.
    Off,
    /// Every key in place, pointing at this exe.
    On,
    /// Every key in place, pointing at another Crowbar (moved, or an old
    /// copy): `Fix` points them here.
    Elsewhere(OsString),
    /// Some keys there, some not, or changed since.
    Partial,
}

/// Everything turning it on writes, in order: each verb before the default
/// that names it, so there is never a default without its verb.
pub fn values(exe: &Path) -> Vec<Value> {
    let quoted = quoted(&plain(exe));
    let mut out = Vec::new();
    for (class, arg) in [
        // A folder path may hold spaces: quoted.
        ("Directory", r#" "%1""#),
        // A drive root comes as `C:\`; quoted, the backslash would escape
        // the quote (`C:"`). Drive roots never hold spaces.
        ("Drive", " %1"),
    ] {
        let verb = format!(r"{class}\shell\{VERB}");
        out.push(Value {
            key: verb.clone(),
            name: None,
            data: LABEL.into(),
        });
        let mut command = quoted.clone();
        command.push(arg);
        out.push(Value {
            key: format!(r"{verb}\command"),
            name: None,
            data: command,
        });
        out.push(Value {
            key: format!(r"{class}\shell"),
            name: None,
            data: VERB.into(),
        });
    }
    out.push(Value {
        key: WIN_E_COMMAND.into(),
        name: None,
        data: quoted,
    });
    out.push(Value {
        key: WIN_E_COMMAND.into(),
        name: Some("DelegateExecute"),
        data: OsString::new(),
    });
    out
}

/// Turns it on for `exe`.
pub fn enable(hive: &mut impl Hive, exe: &Path) -> io::Result<()> {
    for v in values(exe) {
        hive.set(&v.key, v.name, &v.data)?;
    }
    Ok(())
}

/// Turns it off, removing only what is ours: our verbs, the `shell`
/// defaults while they name them, and the Win+E verb while it starts a
/// Crowbar. Other programs' verbs and defaults stay.
pub fn disable(hive: &mut impl Hive) -> io::Result<()> {
    for class in ["Directory", "Drive"] {
        let shell = format!(r"{class}\shell");
        if hive.get(&shell, None)?.is_some_and(|d| d == VERB) {
            hive.delete_value(&shell, None)?;
        }
        hive.delete_tree(&format!(r"{shell}\{VERB}"))?;
    }
    if hive
        .get(WIN_E_COMMAND, None)?
        .is_some_and(|c| starts_crowbar(&c))
    {
        hive.delete_tree(WIN_E_VERB)?;
        hive.delete_if_empty(&format!(r"{WIN_E}\shell"))?;
        hive.delete_if_empty(WIN_E)?;
    }
    Ok(())
}

/// Where things stand for `exe`.
pub fn status(hive: &impl Hive, exe: &Path) -> io::Result<Status> {
    if matches(hive, &values(exe))? {
        return Ok(Status::On);
    }
    let command = hive.get(&format!(r"Directory\shell\{VERB}\command"), None)?;
    let other = command.as_deref().and_then(command_exe);
    if let Some(other) = other {
        if matches(hive, &values(Path::new(&other)))? {
            return Ok(Status::Elsewhere(other));
        }
    }
    let mut any = command.is_some();
    for class in ["Directory", "Drive"] {
        any |= hive
            .get(&format!(r"{class}\shell"), None)?
            .is_some_and(|d| d == VERB);
        any |= hive.get(&format!(r"{class}\shell\{VERB}"), None)?.is_some();
    }
    any |= hive
        .get(WIN_E_COMMAND, None)?
        .is_some_and(|c| starts_crowbar(&c));
    Ok(if any { Status::Partial } else { Status::Off })
}

/// Another program's default for folders or Win+E, which turning it on
/// would replace (and turning it off would not bring back): its verb or
/// command, to name in the question before.
pub fn taken_by(hive: &impl Hive) -> io::Result<Option<OsString>> {
    for class in ["Directory", "Drive"] {
        if let Some(d) = hive.get(&format!(r"{class}\shell"), None)? {
            // Empty, "open" and "explore" are Explorer's own.
            let own = d.is_empty()
                || d == VERB
                || d.eq_ignore_ascii_case("open")
                || d.eq_ignore_ascii_case("explore")
                || d.eq_ignore_ascii_case("none");
            if !own {
                return Ok(Some(d));
            }
        }
    }
    match hive.get(WIN_E_COMMAND, None)? {
        Some(c) if !c.is_empty() && !starts_crowbar(&c) => Ok(Some(c)),
        _ => Ok(None),
    }
}

fn matches(hive: &impl Hive, values: &[Value]) -> io::Result<bool> {
    for v in values {
        if hive.get(&v.key, v.name)?.as_deref() != Some(v.data.as_os_str()) {
            return Ok(false);
        }
    }
    Ok(true)
}

/// The program a command starts: its first word, quotes taken off.
fn command_exe(command: &OsStr) -> Option<OsString> {
    let text = command.to_str()?.trim_start();
    let exe = match text.strip_prefix('"') {
        Some(rest) => rest.split('"').next()?,
        None => text.split(' ').next()?,
    };
    (!exe.is_empty()).then(|| exe.into())
}

/// Whether a command starts a file named crowbar.exe (any copy).
/// The name is taken by hand: these are Windows paths, also in tests run
/// on Linux, where `Path` does not split at a backslash.
fn starts_crowbar(command: &OsStr) -> bool {
    command_exe(command).is_some_and(|exe| {
        exe.to_str()
            .and_then(|text| text.rsplit(['\\', '/']).next())
            .is_some_and(|name| name.eq_ignore_ascii_case("crowbar.exe"))
    })
}

/// `exe` without a `\\?\` prefix, which a shell command line does not take.
fn plain(exe: &Path) -> OsString {
    let Some(text) = exe.to_str() else {
        return exe.as_os_str().to_owned();
    };
    if let Some(rest) = text.strip_prefix(r"\\?\UNC\") {
        format!(r"\\{rest}").into()
    } else if let Some(rest) = text.strip_prefix(r"\\?\") {
        rest.into()
    } else {
        text.into()
    }
}

fn quoted(exe: &OsStr) -> OsString {
    let mut out = OsString::from("\"");
    out.push(exe);
    out.push("\"");
    out
}

/// Explorer's command line to show `folder`, or `item` selected in its
/// folder. A path is quoted only with spaces or commas in it, where Explorer
/// ends a word: it reads a quoted drive root (`"C:\"`) wrongly, and roots hold
/// neither.
pub fn explorer_args(folder: &Path, item: Option<&Path>) -> OsString {
    let path = |p: &Path| {
        let p = plain(p);
        if p.to_string_lossy().contains([' ', ',']) {
            quoted(&p)
        } else {
            p
        }
    };
    match item {
        Some(item) => {
            let mut a = OsString::from("/select,");
            a.push(path(item));
            a
        }
        None => path(folder),
    }
}

/// `%SystemRoot%\explorer.exe`: File Explorer itself, which never comes
/// back to Crowbar (only folders opened through the shell do).
#[cfg(windows)]
pub fn explorer_exe() -> std::path::PathBuf {
    std::env::var_os("SystemRoot")
        .or_else(|| std::env::var_os("windir"))
        .map_or_else(
            || "explorer.exe".into(),
            |w| std::path::PathBuf::from(w).join("explorer.exe"),
        )
}

/// Opens `folder` in File Explorer, `item` selected if given. Starts it
/// from a thread of its own; a failure has nowhere to go but is rare.
#[cfg(windows)]
pub fn show_in_file_explorer(folder: &Path, item: Option<&Path>) {
    open_explorer(explorer_args(folder, item));
}

/// Opens the Recycle Bin, which is no folder on a disk, in File Explorer.
#[cfg(windows)]
pub fn show_recycle_bin() {
    open_explorer("shell:RecycleBinFolder".into());
}

#[cfg(windows)]
fn open_explorer(args: OsString) {
    use std::os::windows::process::CommandExt;
    let _ = std::thread::Builder::new()
        .name("open-explorer".into())
        .spawn(move || {
            let _ = std::process::Command::new(explorer_exe())
                .raw_arg(args)
                .spawn();
        });
}

/// Turns it on for the running exe, in the registry, and tells the shell.
#[cfg(windows)]
pub fn turn_on() -> io::Result<()> {
    enable(&mut Registry::classes(), &std::env::current_exe()?)?;
    win::notify();
    Ok(())
}

/// Turns it off in the registry, and tells the shell.
#[cfg(windows)]
pub fn turn_off() -> io::Result<()> {
    disable(&mut Registry::classes())?;
    win::notify();
    Ok(())
}

/// Where things stand for the running exe.
#[cfg(windows)]
pub fn current() -> io::Result<Status> {
    status(&Registry::classes(), &std::env::current_exe()?)
}

/// `crowbar --set-explorer` / `--unset-explorer`: turns it on or off from a
/// command line (and the uninstaller), says what was done, and what stands.
/// Runs before any window, so the registry calls block nothing.
#[cfg(windows)]
pub fn run_flag(on: bool) -> anyhow::Result<()> {
    use anyhow::Context as _;
    let classes = Registry::classes();
    if on {
        let replaced = taken_by(&classes).context("cannot read the registry")?;
        turn_on().context("cannot write the registry")?;
        println!("Folders, drives and Win+E now open in Crowbar Explorer.");
        if let Some(other) = replaced {
            println!(
                "This replaces {}, which --unset-explorer does not bring back.",
                other.display()
            );
        }
        println!("Undo with: crowbar --unset-explorer");
    } else {
        turn_off().context("cannot write the registry")?;
        println!("Folders, drives and Win+E open in File Explorer again.");
    }
    let now = current().context("cannot read the registry")?;
    let expected = if on { Status::On } else { Status::Off };
    if now != expected {
        anyhow::bail!("the registry does not match afterwards: {}", describe(&now));
    }
    Ok(())
}

/// The status in words, for the command line.
pub fn describe(status: &Status) -> String {
    match status {
        Status::Off => "off: folders open in File Explorer".into(),
        Status::On => "on: folders open in this Crowbar".into(),
        Status::Elsewhere(exe) => format!("on, but for another copy: {}", exe.display()),
        Status::Partial => "half set up: some keys missing or changed".into(),
    }
}

#[cfg(not(windows))]
pub fn run_flag(_on: bool) -> anyhow::Result<()> {
    anyhow::bail!("--set-explorer and --unset-explorer are Windows only")
}

#[cfg(windows)]
pub use win::Registry;

#[cfg(windows)]
mod win {
    use super::Hive;
    use std::ffi::{OsStr, OsString};
    use std::io;
    use std::os::windows::ffi::{OsStrExt, OsStringExt};
    use windows::core::PCWSTR;
    use windows::Win32::Foundation::{ERROR_FILE_NOT_FOUND, ERROR_SUCCESS, WIN32_ERROR};
    use windows::Win32::System::Registry::{
        RegCloseKey, RegCreateKeyExW, RegDeleteKeyW, RegDeleteTreeW, RegDeleteValueW, RegGetValueW,
        RegOpenKeyExW, RegQueryInfoKeyW, RegSetValueExW, HKEY, HKEY_CURRENT_USER, KEY_READ,
        KEY_SET_VALUE, KEY_WRITE, REG_OPTION_NON_VOLATILE, REG_SZ, RRF_RT_REG_SZ,
    };
    use windows::Win32::UI::Shell::{SHChangeNotify, SHCNE_ASSOCCHANGED, SHCNF_IDLIST};

    /// Keys under `HKEY_CURRENT_USER\<root>`.
    pub struct Registry {
        root: String,
    }

    impl Registry {
        /// `HKCU\Software\Classes`, which Windows merges over the machine's.
        pub fn classes() -> Self {
            Self::under(r"Software\Classes")
        }

        /// Another root under HKCU (tests use a scratch one).
        pub fn under(root: &str) -> Self {
            Self { root: root.into() }
        }

        /// Whether `key` is there.
        #[cfg(test)]
        pub fn has_key(&self, key: &str) -> io::Result<bool> {
            Ok(open(&self.path(key), KEY_READ)?.is_some())
        }

        fn path(&self, key: &str) -> Vec<u16> {
            wide(OsStr::new(&format!(r"{}\{key}", self.root)))
        }
    }

    /// A NUL-terminated UTF-16 copy.
    fn wide(s: &OsStr) -> Vec<u16> {
        s.encode_wide().chain(Some(0)).collect()
    }

    fn name(name: Option<&str>) -> Option<Vec<u16>> {
        name.map(|n| wide(OsStr::new(n)))
    }

    fn ptr(w: &Option<Vec<u16>>) -> PCWSTR {
        w.as_ref().map_or(PCWSTR::null(), |w| PCWSTR(w.as_ptr()))
    }

    fn check(e: WIN32_ERROR) -> io::Result<()> {
        if e == ERROR_SUCCESS {
            Ok(())
        } else {
            Err(io::Error::from_raw_os_error(e.0 as i32))
        }
    }

    /// Not there is fine: the caller wanted it gone or absent.
    fn check_missing_ok(e: WIN32_ERROR) -> io::Result<()> {
        if e == ERROR_FILE_NOT_FOUND {
            Ok(())
        } else {
            check(e)
        }
    }

    /// An open key, closed when dropped.
    struct Key(HKEY);

    impl Drop for Key {
        fn drop(&mut self) {
            // SAFETY: the handle came from RegOpenKeyExW/RegCreateKeyExW and
            // is closed once, here.
            let _ = unsafe { RegCloseKey(self.0) };
        }
    }

    /// Opens `path` under HKCU; `None` if it is not there.
    fn open(
        path: &[u16],
        access: windows::Win32::System::Registry::REG_SAM_FLAGS,
    ) -> io::Result<Option<Key>> {
        let mut key = HKEY::default();
        // SAFETY: `path` is NUL-terminated and outlives the call; `key` is a
        // valid out pointer.
        let e = unsafe {
            RegOpenKeyExW(
                HKEY_CURRENT_USER,
                PCWSTR(path.as_ptr()),
                None,
                access,
                &mut key,
            )
        };
        if e == ERROR_FILE_NOT_FOUND {
            return Ok(None);
        }
        check(e)?;
        Ok(Some(Key(key)))
    }

    impl Hive for Registry {
        fn get(&self, key: &str, value: Option<&str>) -> io::Result<Option<OsString>> {
            let path = self.path(key);
            let value = name(value);
            let mut bytes = 0u32;
            // SAFETY: NUL-terminated strings that outlive the call; asks only
            // for the size.
            let e = unsafe {
                RegGetValueW(
                    HKEY_CURRENT_USER,
                    PCWSTR(path.as_ptr()),
                    ptr(&value),
                    RRF_RT_REG_SZ,
                    None,
                    None,
                    Some(&mut bytes),
                )
            };
            if e == ERROR_FILE_NOT_FOUND {
                return Ok(None);
            }
            check(e)?;
            let mut buf = vec![0u16; (bytes as usize).div_ceil(2).max(1)];
            let mut size = (buf.len() * 2) as u32;
            // SAFETY: `buf` holds `size` bytes; the strings are as above.
            let e = unsafe {
                RegGetValueW(
                    HKEY_CURRENT_USER,
                    PCWSTR(path.as_ptr()),
                    ptr(&value),
                    RRF_RT_REG_SZ,
                    None,
                    Some(buf.as_mut_ptr().cast()),
                    Some(&mut size),
                )
            };
            if e == ERROR_FILE_NOT_FOUND {
                return Ok(None);
            }
            check(e)?;
            let len = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
            Ok(Some(OsString::from_wide(&buf[..len])))
        }

        fn set(&mut self, key: &str, value: Option<&str>, data: &OsStr) -> io::Result<()> {
            let path = self.path(key);
            let mut handle = HKEY::default();
            // SAFETY: `path` is NUL-terminated; `handle` is a valid out
            // pointer, closed by `Key`.
            check(unsafe {
                RegCreateKeyExW(
                    HKEY_CURRENT_USER,
                    PCWSTR(path.as_ptr()),
                    None,
                    PCWSTR::null(),
                    REG_OPTION_NON_VOLATILE,
                    KEY_WRITE,
                    None,
                    &mut handle,
                    None,
                )
            })?;
            let key = Key(handle);
            let value = name(value);
            let data = wide(data);
            // SAFETY: REG_SZ data as bytes, NUL included, borrowed for the call.
            let bytes =
                unsafe { std::slice::from_raw_parts(data.as_ptr().cast::<u8>(), data.len() * 2) };
            // SAFETY: an open key and NUL-terminated name.
            check(unsafe { RegSetValueExW(key.0, ptr(&value), None, REG_SZ, Some(bytes)) })
        }

        fn delete_value(&mut self, key: &str, value: Option<&str>) -> io::Result<()> {
            let Some(key) = open(&self.path(key), KEY_SET_VALUE)? else {
                return Ok(());
            };
            let value = name(value);
            // SAFETY: an open key; the name is NUL-terminated or null (the
            // default value).
            check_missing_ok(unsafe { RegDeleteValueW(key.0, ptr(&value)) })
        }

        fn delete_tree(&mut self, key: &str) -> io::Result<()> {
            let path = self.path(key);
            // SAFETY: a NUL-terminated subkey of HKCU; deletes it and below.
            check_missing_ok(unsafe { RegDeleteTreeW(HKEY_CURRENT_USER, PCWSTR(path.as_ptr())) })
        }

        fn delete_if_empty(&mut self, key: &str) -> io::Result<()> {
            let path = self.path(key);
            let Some(open) = open(&path, KEY_READ)? else {
                return Ok(());
            };
            let (mut subkeys, mut values) = (0u32, 0u32);
            // SAFETY: an open key; only the two counts are asked for.
            check(unsafe {
                RegQueryInfoKeyW(
                    open.0,
                    None,
                    None,
                    None,
                    Some(&mut subkeys),
                    None,
                    None,
                    Some(&mut values),
                    None,
                    None,
                    None,
                    None,
                )
            })?;
            drop(open);
            if subkeys > 0 || values > 0 {
                return Ok(());
            }
            // SAFETY: a NUL-terminated subkey of HKCU, without subkeys.
            check_missing_ok(unsafe { RegDeleteKeyW(HKEY_CURRENT_USER, PCWSTR(path.as_ptr())) })
        }
    }

    /// Tells Explorer that file associations changed.
    pub fn notify() {
        // SAFETY: no item pointers with SHCNE_ASSOCCHANGED.
        unsafe { SHChangeNotify(SHCNE_ASSOCCHANGED, SHCNF_IDLIST, None, None) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    /// A registry in memory. Keys are case-insensitive, as Windows'.
    #[derive(Default, Debug)]
    struct Fake {
        /// Key (lower case) to its values; a key with no values is still there.
        keys: BTreeMap<String, BTreeMap<Option<String>, OsString>>,
    }

    impl Fake {
        fn norm(key: &str) -> String {
            key.to_ascii_lowercase()
        }

        fn has_key(&self, key: &str) -> bool {
            self.keys.contains_key(&Self::norm(key))
        }

        fn children(&self, key: &str) -> usize {
            let prefix = format!(r"{}\", Self::norm(key));
            self.keys.keys().filter(|k| k.starts_with(&prefix)).count()
        }
    }

    impl Hive for Fake {
        fn get(&self, key: &str, name: Option<&str>) -> io::Result<Option<OsString>> {
            Ok(self
                .keys
                .get(&Self::norm(key))
                .and_then(|v| v.get(&name.map(str::to_ascii_lowercase)))
                .cloned())
        }

        fn set(&mut self, key: &str, name: Option<&str>, data: &OsStr) -> io::Result<()> {
            let key = Self::norm(key);
            let mut at = String::new();
            for part in key.split('\\') {
                if !at.is_empty() {
                    at.push('\\');
                }
                at.push_str(part);
                self.keys.entry(at.clone()).or_default();
            }
            self.keys
                .entry(key)
                .or_default()
                .insert(name.map(str::to_ascii_lowercase), data.to_owned());
            Ok(())
        }

        fn delete_value(&mut self, key: &str, name: Option<&str>) -> io::Result<()> {
            if let Some(v) = self.keys.get_mut(&Self::norm(key)) {
                v.remove(&name.map(str::to_ascii_lowercase));
            }
            Ok(())
        }

        fn delete_tree(&mut self, key: &str) -> io::Result<()> {
            let key = Self::norm(key);
            let prefix = format!(r"{key}\");
            self.keys
                .retain(|k, _| *k != key && !k.starts_with(&prefix));
            Ok(())
        }

        fn delete_if_empty(&mut self, key: &str) -> io::Result<()> {
            let empty = self
                .keys
                .get(&Self::norm(key))
                .is_some_and(|v| v.is_empty())
                && self.children(key) == 0;
            if empty {
                self.keys.remove(&Self::norm(key));
            }
            Ok(())
        }
    }

    const EXE: &str = r"C:\Program Files\Crowbar Explorer\crowbar.exe";

    /// The keys as found on a real machine: other programs' verbs, and the
    /// CLSID key every machine has.
    fn with_others() -> Fake {
        let mut f = Fake::default();
        f.keys.insert("clsid".into(), BTreeMap::new());
        let vscode = OsString::from(r#""C:\Code.exe" "%V""#);
        for class in ["Directory", "Drive"] {
            f.set(
                &format!(r"{class}\shell\VSCode"),
                None,
                OsStr::new("Open w&ith Code"),
            )
            .unwrap();
            f.set(&format!(r"{class}\shell\VSCode\command"), None, &vscode)
                .unwrap();
        }
        f
    }

    fn get(f: &Fake, key: &str) -> Option<String> {
        f.get(key, None)
            .unwrap()
            .map(|s| s.to_string_lossy().into_owned())
    }

    #[test]
    fn values_quote_folders_but_not_drive_roots() {
        let v = values(Path::new(EXE));
        let find = |key: &str| {
            v.iter()
                .find(|v| v.key == key && v.name.is_none())
                .map(|v| v.data.to_string_lossy().into_owned())
        };
        assert_eq!(
            find(r"Directory\shell\crowbar\command").as_deref(),
            Some(r#""C:\Program Files\Crowbar Explorer\crowbar.exe" "%1""#)
        );
        assert_eq!(
            find(r"Drive\shell\crowbar\command").as_deref(),
            Some(r#""C:\Program Files\Crowbar Explorer\crowbar.exe" %1"#)
        );
        assert_eq!(
            find(WIN_E_COMMAND).as_deref(),
            Some(r#""C:\Program Files\Crowbar Explorer\crowbar.exe""#)
        );
        let delegate = v
            .iter()
            .find(|v| v.name == Some("DelegateExecute"))
            .unwrap();
        assert!(delegate.data.is_empty(), "an empty DelegateExecute");
        // Each verb is written before the default that names it.
        let verb = v
            .iter()
            .position(|v| v.key == r"Directory\shell\crowbar\command");
        let default = v.iter().position(|v| v.key == r"Directory\shell");
        assert!(verb < default);
    }

    #[test]
    fn a_long_path_prefix_is_taken_off() {
        assert_eq!(
            plain(Path::new(r"\\?\C:\a\crowbar.exe")),
            OsString::from(r"C:\a\crowbar.exe")
        );
        assert_eq!(
            plain(Path::new(r"\\?\UNC\server\share\crowbar.exe")),
            OsString::from(r"\\server\share\crowbar.exe")
        );
        assert_eq!(plain(Path::new(EXE)), OsString::from(EXE));
    }

    #[test]
    fn on_then_off_leaves_the_keys_as_they_were() {
        let mut f = with_others();
        let before = format!("{f:?}");
        assert_eq!(status(&f, Path::new(EXE)).unwrap(), Status::Off);
        enable(&mut f, Path::new(EXE)).unwrap();
        assert_eq!(status(&f, Path::new(EXE)).unwrap(), Status::On);
        assert_eq!(get(&f, r"Directory\shell").as_deref(), Some("crowbar"));
        disable(&mut f).unwrap();
        assert_eq!(status(&f, Path::new(EXE)).unwrap(), Status::Off);
        assert_eq!(format!("{f:?}"), before, "other verbs kept, ours gone");
        assert!(f.has_key(r"Directory\shell"), "the shell key stays");
        assert!(!f.has_key(WIN_E), "the Win+E key was not there before");
    }

    #[test]
    fn off_keeps_another_programs_defaults() {
        let mut f = with_others();
        f.set(r"Directory\shell", None, OsStr::new("openinfiles"))
            .unwrap();
        f.set(WIN_E_COMMAND, None, OsStr::new(r#""C:\Files\Files.exe""#))
            .unwrap();
        f.set(
            r"CLSID\{52205fd8-5dfb-447d-801a-d0b52f2e83e1}\InprocServer32",
            None,
            OsStr::new("x.dll"),
        )
        .unwrap();
        disable(&mut f).unwrap();
        assert_eq!(get(&f, r"Directory\shell").as_deref(), Some("openinfiles"));
        assert_eq!(
            get(&f, WIN_E_COMMAND).as_deref(),
            Some(r#""C:\Files\Files.exe""#)
        );
        assert_eq!(
            taken_by(&f)
                .unwrap()
                .map(|s| s.to_string_lossy().into_owned())
                .as_deref(),
            Some("openinfiles")
        );
    }

    #[test]
    fn off_keeps_a_win_e_key_that_holds_more() {
        let mut f = Fake::default();
        f.set(
            r"CLSID\{52205fd8-5dfb-447d-801a-d0b52f2e83e1}\InprocServer32",
            None,
            OsStr::new("x.dll"),
        )
        .unwrap();
        enable(&mut f, Path::new(EXE)).unwrap();
        disable(&mut f).unwrap();
        assert!(!f.has_key(WIN_E_VERB));
        assert!(
            !f.has_key(&format!(r"{WIN_E}\shell")),
            "emptied, so removed"
        );
        assert!(f.has_key(WIN_E), "still holds InprocServer32");
    }

    #[test]
    fn another_copy_is_elsewhere_and_a_half_setup_is_partial() {
        let mut f = Fake::default();
        let old = r"D:\old\crowbar.exe";
        enable(&mut f, Path::new(old)).unwrap();
        assert_eq!(
            status(&f, Path::new(EXE)).unwrap(),
            Status::Elsewhere(old.into())
        );
        f.delete_tree(WIN_E_VERB).unwrap();
        assert_eq!(status(&f, Path::new(EXE)).unwrap(), Status::Partial);
        // Turning it off cleans up a half setup too.
        disable(&mut f).unwrap();
        assert_eq!(status(&f, Path::new(EXE)).unwrap(), Status::Off);
        let mut g = Fake::default();
        g.set(r"Drive\shell", None, OsStr::new("crowbar")).unwrap();
        assert_eq!(status(&g, Path::new(EXE)).unwrap(), Status::Partial);
    }

    #[test]
    fn explorers_own_defaults_are_not_taken() {
        let mut f = with_others();
        assert_eq!(taken_by(&f).unwrap(), None);
        f.set(r"Drive\shell", None, OsStr::new("open")).unwrap();
        assert_eq!(taken_by(&f).unwrap(), None);
        enable(&mut f, Path::new(EXE)).unwrap();
        assert_eq!(taken_by(&f).unwrap(), None, "ours is not another's");
    }

    #[test]
    fn explorer_gets_paths_quoted_only_with_spaces_or_commas() {
        let args = |f: &str, i: Option<&str>| {
            explorer_args(Path::new(f), i.map(Path::new))
                .to_string_lossy()
                .into_owned()
        };
        assert_eq!(args(r"C:\", None), r"C:\");
        assert_eq!(args(r"C:\Program Files", None), r#""C:\Program Files""#);
        assert_eq!(args(r"\\?\D:\x", None), r"D:\x");
        assert_eq!(
            args(r"C:\a b", Some(r"C:\a b\c.txt")),
            r#"/select,"C:\a b\c.txt""#
        );
        assert_eq!(
            args(r"C:\Windows", Some(r"C:\Windows\win.ini")),
            r"/select,C:\Windows\win.ini"
        );
        assert_eq!(args(r"C:\a,b", None), r#""C:\a,b""#);
        assert_eq!(
            args(r"C:\a", Some(r"C:\a\b,c.txt")),
            r#"/select,"C:\a\b,c.txt""#
        );
    }

    #[test]
    fn command_exe_reads_quoted_and_bare_commands() {
        assert_eq!(
            command_exe(OsStr::new(r#""C:\a b\crowbar.exe" "%1""#)),
            Some(r"C:\a b\crowbar.exe".into())
        );
        assert_eq!(
            command_exe(OsStr::new(r"C:\x\crowbar.exe %1")),
            Some(r"C:\x\crowbar.exe".into())
        );
        assert_eq!(command_exe(OsStr::new("")), None);
        assert!(starts_crowbar(OsStr::new(r#""D:\CROWBAR.EXE""#)));
        assert!(!starts_crowbar(OsStr::new(r#""C:\Files\Files.exe""#)));
    }

    /// The real registry, under a scratch root in HKCU (never the real
    /// classes). `cargo test -p crowbar-app -- --ignored real_registry`
    #[cfg(windows)]
    #[test]
    #[ignore = "writes to HKCU (a scratch key, removed after)"]
    fn real_registry_on_then_off() {
        let root = format!(
            r"Software\Crowbar Explorer\test-classes-{}",
            std::process::id()
        );
        let mut r = Registry::under(&root);
        r.set(
            r"Directory\shell\VSCode\command",
            None,
            OsStr::new("code.exe"),
        )
        .unwrap();
        assert_eq!(status(&r, Path::new(EXE)).unwrap(), Status::Off);
        enable(&mut r, Path::new(EXE)).unwrap();
        assert_eq!(status(&r, Path::new(EXE)).unwrap(), Status::On);
        assert_eq!(
            r.get(WIN_E_COMMAND, Some("DelegateExecute")).unwrap(),
            Some(OsString::new())
        );
        disable(&mut r).unwrap();
        assert_eq!(status(&r, Path::new(EXE)).unwrap(), Status::Off);
        assert_eq!(
            r.get(r"Directory\shell", None).unwrap(),
            None,
            "the default is gone"
        );
        assert_eq!(
            r.get(r"Directory\shell\VSCode\command", None).unwrap(),
            Some("code.exe".into()),
            "another verb stays"
        );
        assert_eq!(r.get(WIN_E_VERB, None).unwrap(), None);
        // The CLSID key was ours alone: removed whole.
        assert!(!r.has_key(WIN_E).unwrap());
        assert!(
            r.has_key(r"Directory\shell").unwrap(),
            "the shell key stays"
        );
        let mut parent = Registry::under("Software");
        parent
            .delete_tree(&format!(
                r"Crowbar Explorer\test-classes-{}",
                std::process::id()
            ))
            .unwrap();
        parent.delete_if_empty("Crowbar Explorer").unwrap();
    }
}
