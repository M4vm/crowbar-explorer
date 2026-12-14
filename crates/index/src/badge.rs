//! Project badges: what kind of project a folder holds, from the names of
//! the files and folders directly inside it (`Cargo.toml`, `package.json`,
//! `.git`). Names only: nothing is read from disk.

/// A kind of project. When a folder matches more than one, the greatest
/// wins: a game engine's project holds a Visual Studio solution and is
/// still a game project; a Rust crate under git is a Rust crate.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[repr(u8)]
pub enum Badge {
    Git = 1,
    VisualStudio,
    Cpp,
    Node,
    Python,
    Java,
    Go,
    DotNet,
    Rust,
    Unreal,
    Godot,
    Unity,
    Rojo,
}

impl Badge {
    /// Every badge, for tests and the app's legend.
    pub const ALL: [Badge; 13] = [
        Badge::Git,
        Badge::VisualStudio,
        Badge::Cpp,
        Badge::Node,
        Badge::Python,
        Badge::Java,
        Badge::Go,
        Badge::DotNet,
        Badge::Rust,
        Badge::Unreal,
        Badge::Godot,
        Badge::Unity,
        Badge::Rojo,
    ];

    /// The badge a name inside a folder points to, if any.
    pub fn of_name(name: &[u8]) -> Option<Badge> {
        // The longest marker is "default.project.json" (20 bytes); most names
        // are ruled out here without a copy.
        if name.len() > 20 || name.len() < 3 {
            return None;
        }
        let mut buf = [0u8; 20];
        let lower = &mut buf[..name.len()];
        lower.copy_from_slice(name);
        lower.make_ascii_lowercase();
        let lower: &[u8] = lower;
        let by_name = match lower {
            b".git" => Badge::Git,
            b"cmakelists.txt" | b"meson.build" => Badge::Cpp,
            b"package.json" => Badge::Node,
            b"pyproject.toml" | b"requirements.txt" | b"setup.py" | b"pipfile" => Badge::Python,
            b"pom.xml" | b"build.gradle" | b"build.gradle.kts" => Badge::Java,
            b"go.mod" => Badge::Go,
            b"cargo.toml" => Badge::Rust,
            b"project.godot" => Badge::Godot,
            b"projectsettings" => Badge::Unity,
            b"default.project.json" => Badge::Rojo,
            _ => {
                let ext = lower.rsplit(|&b| b == b'.').next()?;
                if ext.len() == lower.len() {
                    return None; // no dot
                }
                match ext {
                    b"sln" | b"slnx" => Badge::VisualStudio,
                    b"vcxproj" => Badge::Cpp,
                    b"csproj" | b"fsproj" | b"vbproj" => Badge::DotNet,
                    b"uproject" => Badge::Unreal,
                    _ => return None,
                }
            }
        };
        Some(by_name)
    }

    /// For the pipe: 0 is "no badge".
    pub fn to_u8(badge: Option<Badge>) -> u8 {
        badge.map_or(0, |b| b as u8)
    }

    pub fn from_u8(v: u8) -> Option<Badge> {
        Badge::ALL.into_iter().find(|&b| b as u8 == v)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn markers_are_found_whatever_their_case() {
        assert_eq!(Badge::of_name(b"Cargo.toml"), Some(Badge::Rust));
        assert_eq!(Badge::of_name(b"PACKAGE.JSON"), Some(Badge::Node));
        assert_eq!(Badge::of_name(b".git"), Some(Badge::Git));
        assert_eq!(Badge::of_name(b"Crowbar.sln"), Some(Badge::VisualStudio));
        assert_eq!(Badge::of_name(b"App.csproj"), Some(Badge::DotNet));
        assert_eq!(Badge::of_name(b"Shooter.uproject"), Some(Badge::Unreal));
        assert_eq!(Badge::of_name(b"ProjectSettings"), Some(Badge::Unity));
        assert_eq!(Badge::of_name(b"default.project.json"), Some(Badge::Rojo));
    }

    #[test]
    fn ordinary_names_have_no_badge() {
        for name in [
            &b"readme.md"[..],
            b"src",
            b"sln",
            b"a.json",
            b"Cargo.lock",
            b"a-very-long-file-name-indeed.txt",
            b"",
            "Ünïcödé".as_bytes(),
        ] {
            assert_eq!(Badge::of_name(name), None, "{name:?}");
        }
    }

    #[test]
    fn game_projects_win_over_their_solutions_and_crates_over_git() {
        assert!(Badge::Unity > Badge::DotNet);
        assert!(Badge::Unreal > Badge::Cpp);
        assert!(Badge::Rust > Badge::Git);
        assert!(Badge::Cpp > Badge::VisualStudio);
    }

    #[test]
    fn badges_cross_the_pipe() {
        assert_eq!(Badge::from_u8(Badge::to_u8(None)), None);
        for b in Badge::ALL {
            assert_eq!(Badge::from_u8(Badge::to_u8(Some(b))), Some(b));
        }
        assert_eq!(Badge::from_u8(200), None);
    }
}
