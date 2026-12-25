//! `crowbar-helper`: the elevated index service behind Crowbar Explorer's
//! search, and a few commands to install, run and query it.
//!
//! ```text
//! crowbar-helper install [--user SID]     (admin) copy to Program Files, create and start the service
//!                                         for SID, or the account signed in to this desktop
//! crowbar-helper uninstall [--keep-exe]   (admin) stop and remove the service, its copy and its index;
//!                                         --keep-exe: but not the exe that runs this
//! crowbar-helper run [--user SID] [--index-dir DIR | --memory] [--drives C:,E:]
//!                                         (admin) the same work in this console; Ctrl+C stops
//! crowbar-helper status                   ask the running helper how its drives are doing
//! crowbar-helper search TEXT... [--in FOLDER] [--limit N]
//!                                         search through the running helper, timed
//! crowbar-helper service --user SID       (started by Windows, not by hand)
//! ```

#[cfg(windows)]
mod account;
#[cfg(windows)]
mod install;
#[cfg(windows)]
mod run;
#[cfg(windows)]
mod service;

#[cfg(windows)]
fn main() -> anyhow::Result<()> {
    imp::main()
}

#[cfg(not(windows))]
fn main() {
    eprintln!("crowbar-helper runs on Windows only.");
    std::process::exit(2);
}

#[cfg(windows)]
mod imp {
    use crate::run::{RunOptions, Where};
    use anyhow::{anyhow, bail, Context, Result};
    use crowbar_index::pipe::{current_user_sid, is_sid};
    use crowbar_index::proto::{Request, Response, Scope, VolumeState};
    use crowbar_index::remote::Client;
    use std::ffi::OsString;
    use std::os::windows::ffi::OsStringExt;
    use std::path::{Path, PathBuf};
    use std::time::{Duration, Instant};

    const USAGE: &str =
        "usage: crowbar-helper install [--user SID] | uninstall [--keep-exe] | run [--user SID] \
                         [--index-dir DIR | --memory] [--drives C:,E:] | status | search TEXT... \
                         [--in FOLDER] [--limit N] | recent [--limit N]";

    pub fn main() -> Result<()> {
        let args: Vec<String> = std::env::args().skip(1).collect();
        let Some((command, rest)) = args.split_first() else {
            bail!(USAGE);
        };
        match command.as_str() {
            "install" => crate::install::install(&install_user(rest)?),
            "uninstall" => crate::install::uninstall(rest.iter().any(|a| a == "--keep-exe")),
            "run" => run(rest),
            "service" => crate::service::dispatch(),
            "status" => status(),
            "search" => search(rest),
            "recent" => recent(rest),
            _ => bail!(USAGE),
        }
    }

    /// The value after `flag`, if given.
    fn value<'a>(args: &'a [String], flag: &str) -> Result<Option<&'a str>> {
        match args.iter().position(|a| a == flag) {
            None => Ok(None),
            Some(i) => args
                .get(i + 1)
                .map(|v| Some(v.as_str()))
                .ok_or_else(|| anyhow!("{flag} needs a value")),
        }
    }

    /// `--user SID`, or this account.
    fn user(args: &[String]) -> Result<String> {
        let sid = match value(args, "--user")? {
            Some(s) => s.to_owned(),
            None => current_user_sid().context("finding this account's SID")?,
        };
        if !is_sid(&sid) {
            bail!("not a SID: {sid}");
        }
        Ok(sid)
    }

    /// `--user SID`, or the account signed in here: with an administrator's
    /// password typed into the prompt, this process is that administrator's,
    /// and the service would refuse the person who installed it.
    fn install_user(args: &[String]) -> Result<String> {
        if value(args, "--user")?.is_none() {
            if let Some(sid) = crate::account::signed_in_sid() {
                return Ok(sid);
            }
        }
        user(args)
    }

    fn run(args: &[String]) -> Result<()> {
        let index = if args.iter().any(|a| a == "--memory") {
            Where::Memory
        } else if let Some(dir) = value(args, "--index-dir")? {
            Where::Dir(PathBuf::from(dir))
        } else {
            let local = std::env::var_os("LOCALAPPDATA").context("LOCALAPPDATA is not set")?;
            Where::Dir(PathBuf::from(local).join("Crowbar Explorer").join("index"))
        };
        let drives = value(args, "--drives")?.map(|d| {
            d.split(',')
                .map(|r| format!("{}\\", r.trim().trim_end_matches('\\')))
                .collect()
        });
        let options = RunOptions {
            user: user(args)?,
            index,
            drives,
        };
        let started = Instant::now();
        let log = move |line: &str| eprintln!("[{:7.1} s] {line}", started.elapsed().as_secs_f64());
        crate::run::console(&options, &log)
    }

    fn connect() -> Result<Client> {
        Client::connect(Duration::from_secs(2)).map_err(|e| anyhow!("{e}"))
    }

    fn status() -> Result<()> {
        let client = connect()?;
        client.send(&Request::Status)?;
        let Response::Status(volumes) = client.recv()? else {
            bail!("the helper answered something else");
        };
        for v in volumes {
            let state = match v.state {
                VolumeState::Loading => "loading",
                VolumeState::Ready => "ready",
                VolumeState::Rebuilding => "rebuilding",
                VolumeState::Stopped => "stopped",
            };
            println!(
                "{:<4} {state:<10} {:>10} items {:>8.1} MB   {}",
                v.root,
                v.records,
                v.memory as f64 / 1e6,
                v.detail
            );
        }
        Ok(())
    }

    /// Lists the files changed lately, newest first, and how long that took.
    fn recent(args: &[String]) -> Result<()> {
        let limit: u32 = value(args, "--limit")?.map_or(Ok(20), str::parse)?;
        let client = connect()?;
        let t = Instant::now();
        client.send(&Request::Recent { id: 1, limit })?;
        let items = loop {
            match client.recv()? {
                Response::Recent { items, .. } => break items,
                Response::Error { message, .. } => bail!(message),
                _ => {}
            }
        };
        let took = t.elapsed();
        for item in &items {
            println!("{}", String::from_utf8_lossy(&item.path));
        }
        println!(
            "{} changes in {:.2} ms",
            items.len(),
            took.as_secs_f64() * 1000.0
        );
        Ok(())
    }

    fn search(args: &[String]) -> Result<()> {
        let limit: u32 = value(args, "--limit")?.map_or(Ok(10_000), str::parse)?;
        let folder = value(args, "--in")?;
        let mut words = Vec::new();
        let mut skip = false;
        for a in args {
            if std::mem::take(&mut skip) {
                continue;
            }
            if a == "--in" || a == "--limit" {
                skip = true;
            } else {
                words.push(a.as_str());
            }
        }
        let text = words.join(" ");
        let scope = folder.map(scope_of).transpose()?;
        let t = Instant::now();
        let client = connect()?;
        let connected = t.elapsed();
        let t = Instant::now();
        client.send(&Request::Search {
            id: 1,
            text,
            filter: Default::default(),
            scope,
            limit,
        })?;
        let mut items = Vec::new();
        let mut first = None;
        let total = loop {
            match client.recv()? {
                Response::Hits {
                    total,
                    done,
                    items: batch,
                    ..
                } => {
                    first.get_or_insert(t.elapsed());
                    items.extend(batch);
                    if done {
                        break total;
                    }
                }
                Response::Error { message, .. } => bail!(message),
                _ => {}
            }
        };
        let all = t.elapsed();
        for item in items.iter().take(20) {
            let path = PathBuf::from(OsString::from_wide(&crowbar_index::to_utf16(&item.path)));
            println!("  {}", path.display());
        }
        if items.len() > 20 {
            println!("  … {} more sent", items.len() - 20);
        }
        let ms = |d: Duration| d.as_secs_f64() * 1e3;
        let detailed = items.iter().filter(|i| i.details.is_some()).count();
        println!(
            "{total} matches, {} sent, {detailed} with size and date; connect {:.1} ms, first results {:.1} ms, all {:.1} ms",
            items.len(),
            ms(connected),
            ms(first.unwrap_or(all)),
            ms(all)
        );
        Ok(())
    }

    /// The drive letter and file reference of `folder`, found with this
    /// account's own rights.
    fn scope_of(folder: &str) -> Result<Scope> {
        let path = std::path::absolute(Path::new(folder))?;
        let text = path.as_os_str().to_string_lossy(); // only to read the drive letter
        let text = text.strip_prefix(r"\\?\").unwrap_or(&text);
        let drive = match text.as_bytes() {
            [d, b':', ..] if d.is_ascii_alphabetic() => d.to_ascii_uppercase(),
            _ => bail!("{folder} is not on a drive letter"),
        };
        let frn =
            crowbar_index::file_reference(&path).with_context(|| format!("opening {folder}"))?;
        Ok(Scope { drive, frn })
    }
}
