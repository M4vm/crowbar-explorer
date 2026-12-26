//! Where links lead (Linux; on Windows a listing says it by itself): one to
//! a folder is shown and opened as a folder.
//!
//! Only looking tells, and a network share that hangs would hold up the
//! listing. So a link is followed one step at a time, and what is on a share
//! is asked on another thread, which is not waited for long.

use std::ffi::{OsStr, OsString};
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

/// How long the shares that links lead to get to answer, all together.
const PATIENCE: Duration = Duration::from_secs(1);

/// The most links in a row that are followed, as the kernel does.
const MAX_LINKS: usize = 40;

/// Shares that did not answer in time, until they do: not asked meanwhile.
static SILENT: Mutex<Vec<PathBuf>> = Mutex::new(Vec::new());

/// What a link leads to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Leads {
    Folder,
    /// To a file, or nowhere.
    Elsewhere,
    /// To something on the network share mounted at `share`: see [`ask`].
    Share {
        share: PathBuf,
        path: PathBuf,
    },
}

/// Finds out where the links of one folder lead.
pub(crate) struct Links {
    /// The folder, with the links in its own path resolved.
    dir: PathBuf,
    /// Where network shares are mounted.
    shares: Vec<PathBuf>,
}

impl Links {
    /// Asks the disk (or share) that `dir` is on.
    pub fn of(dir: &Path) -> Links {
        Links {
            dir: std::fs::canonicalize(dir).unwrap_or_else(|_| dir.to_path_buf()),
            #[cfg(target_os = "linux")]
            shares: crate::mounts::share_points(),
            #[cfg(not(target_os = "linux"))]
            shares: Vec::new(),
        }
    }

    /// [`of`](Self::of) `dir`, a path without links, as if `shares` were ones.
    #[cfg(all(test, target_os = "linux"))]
    pub fn with_shares(dir: &Path, shares: Vec<PathBuf>) -> Links {
        let dir = dir.to_path_buf();
        Links { dir, shares }
    }

    /// The names in the folder that network shares are mounted at.
    pub fn shares_here(&self) -> Vec<OsString> {
        let here = self.shares.iter().filter(|s| s.parent() == Some(&self.dir));
        here.filter_map(|s| Some(s.file_name()?.to_owned()))
            .collect()
    }

    /// Whether the folder is on a disk of this computer. Asks no disk.
    #[cfg(target_os = "linux")]
    pub fn on_local_disk(&self) -> bool {
        crate::mounts::is_local(&self.dir)
    }

    /// What the link `name` in the folder leads to. Asks no share but the one
    /// the folder is on.
    pub fn look(&self, name: &OsStr) -> Leads {
        let on = |s: &&PathBuf| self.dir.starts_with(s);
        let own = self
            .shares
            .iter()
            .filter(on)
            .max_by_key(|s| s.as_os_str().len());
        let mut at = self.dir.clone();
        // The rest of the way, last part first.
        let mut left = vec![name.to_owned()];
        let mut links = 0;
        while let Some(part) = left.pop() {
            if part == ".." {
                at.pop();
                continue;
            }
            at.push(part);
            let share = self.shares.iter().find(|s| **s == at);
            if let Some(share) = share.filter(|s| Some(*s) != own) {
                if left.is_empty() {
                    return Leads::Folder; // or nothing could be mounted there
                }
                at.extend(left.into_iter().rev());
                let share = share.clone();
                return Leads::Share { share, path: at };
            }
            // The first is known to be a link.
            if links > 0 {
                match std::fs::symlink_metadata(&at) {
                    Ok(m) if m.is_dir() => continue,
                    Ok(m) if m.is_symlink() => {}
                    _ => return Leads::Elsewhere,
                }
            }
            links += 1;
            let target = std::fs::read_link(&at);
            let Some(target) = target.ok().filter(|_| links <= MAX_LINKS) else {
                return Leads::Elsewhere;
            };
            at.pop();
            if target.is_absolute() {
                at = PathBuf::from("/");
            }
            left.extend(target.components().rev().filter_map(|c| match c {
                Component::Normal(name) => Some(name.to_owned()),
                Component::ParentDir => Some("..".into()),
                _ => None,
            }));
        }
        Leads::Folder
    }
}

/// Whether the link `link` leads to a folder. Blocks, but not for long: off
/// the UI thread. False for what a share does not say in time.
pub fn leads_to_folder(link: &Path) -> bool {
    let (Some(dir), Some(name)) = (link.parent(), link.file_name()) else {
        return false;
    };
    match Links::of(dir).look(name) {
        Leads::Folder => true,
        Leads::Elsewhere => false,
        Leads::Share { share, path } => ask(&[(share, path)]) == [true],
    }
}

/// Whether each `(share, path)` is a folder: false for what its share does
/// not say in time. A share that did not is not asked again until it has
/// answered, so it costs that time once.
pub(crate) fn ask(paths: &[(PathBuf, PathBuf)]) -> Vec<bool> {
    ask_with(paths, PATIENCE, Arc::new(Path::is_dir))
}

/// [`ask`], with another way to tell.
fn ask_with(
    paths: &[(PathBuf, PathBuf)],
    patience: Duration,
    is_dir: Arc<dyn Fn(&Path) -> bool + Send + Sync>,
) -> Vec<bool> {
    let silent = || SILENT.lock().unwrap_or_else(PoisonError::into_inner);
    let mut shares: Vec<&PathBuf> = paths.iter().map(|(share, _)| share).collect();
    shares.sort();
    shares.dedup();
    let mut found: Vec<Option<bool>> = vec![None; paths.len()];
    let (send, answers) = crossbeam_channel::unbounded();
    shares.retain(|&share| {
        if silent().contains(share) {
            return false;
        }
        let of =
            |(i, (s, path)): (usize, &(PathBuf, PathBuf))| (s == share).then(|| (i, path.clone()));
        let asked: Vec<(usize, PathBuf)> = paths.iter().enumerate().filter_map(of).collect();
        let (send, share, is_dir) = (send.clone(), share.clone(), Arc::clone(&is_dir));
        // A thread a share: one that hangs holds up no other.
        let started = std::thread::Builder::new()
            .name("crowbar-links".into())
            .spawn(move || {
                for (i, path) in asked {
                    let _ = send.send((i, is_dir(&path)));
                }
                silent().retain(|s| *s != share);
            });
        started.is_ok()
    });
    // Ends once every thread is done, too.
    drop(send);
    let until = Instant::now() + patience;
    while let Ok((i, dir)) = answers.recv_deadline(until) {
        found[i] = Some(dir);
    }
    // While this is held, a thread that is not done cannot take its share
    // off the list: it does so after it is put there.
    let mut silent = silent();
    for (i, dir) in answers.try_iter() {
        found[i] = Some(dir);
    }
    for (_, (share, _)) in found.iter().zip(paths).filter(|(f, _)| f.is_none()) {
        if shares.contains(&share) && !silent.contains(share) {
            silent.push(share.clone());
        }
    }
    found.into_iter().map(|f| f == Some(true)).collect()
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("crowbar-links-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::canonicalize(dir).unwrap()
    }

    /// Links into a share are told apart without looking at it.
    #[test]
    fn a_share_is_not_looked_at() {
        let dir = temp_dir("share");
        let (nas, here) = (dir.join("nas"), dir.join("here"));
        std::fs::create_dir_all(nas.join("photos")).unwrap();
        std::fs::create_dir(&here).unwrap();
        symlink(&nas, here.join("top")).unwrap();
        symlink("top/photos/../x", here.join("inside")).unwrap();
        symlink("../nas/../here", here.join("past")).unwrap();
        symlink("photos", nas.join("own")).unwrap();
        let of = |folder: &Path| Links {
            dir: folder.to_path_buf(),
            shares: vec![nas.clone()],
        };
        let links = of(&here);
        assert_eq!(links.look("top".as_ref()), Leads::Folder);
        let on_it = |path| Leads::Share {
            share: nas.clone(),
            path,
        };
        assert_eq!(
            links.look("inside".as_ref()),
            on_it(nas.join("photos/../x"))
        );
        assert_eq!(links.look("past".as_ref()), on_it(nas.join("../here")));
        assert_eq!(of(&dir).shares_here(), [OsString::from("nas")]);
        // The share a folder is on answered already.
        assert_eq!(of(&nas).look("own".as_ref()), Leads::Folder);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// One share never answers: the other's links are told, and it is asked
    /// again only once it has answered.
    #[test]
    fn a_share_that_hangs_is_asked_once() {
        let pair = |share: &str, path: &str| {
            let share = PathBuf::from(share);
            (share.clone(), share.join(path))
        };
        let (wake, asleep) = crossbeam_channel::bounded::<()>(0);
        let (tell, asked) = crossbeam_channel::unbounded();
        let is_dir = Arc::new(move |path: &Path| {
            let _ = tell.send(path.to_path_buf());
            if path.starts_with("/test/dead") {
                let _ = asleep.recv(); // until `wake` is dropped
            }
            !path.ends_with("file")
        });
        let long = Duration::from_secs(60);
        let live = [pair("/test/live", "a"), pair("/test/live", "file")];
        assert_eq!(ask_with(&live, long, is_dir.clone()), [true, false]);

        let dead = [pair("/test/dead", "a")];
        let short = Duration::from_millis(20);
        assert_eq!(ask_with(&dead, short, is_dir.clone()), [false]);
        let both = [live[0].clone(), dead[0].clone()];
        // It is not waited for, however long the patience.
        assert_eq!(ask_with(&both, long, is_dir.clone()), [true, false]);
        drop(wake);
        let start = Instant::now();
        while SILENT.lock().unwrap().contains(&dead[0].0) {
            assert!(start.elapsed() < long);
            std::thread::sleep(Duration::from_millis(5));
        }
        let of_dead = asked.try_iter().filter(|p| *p == dead[0].1);
        assert_eq!(of_dead.count(), 1);
        assert_eq!(ask_with(&dead, long, is_dir), [true]);
    }
}
