//! The choices that outlive a session.
//!
//! Kept in `%LOCALAPPDATA%\finnCrop\settings.txt` as `key=value` lines, one per
//! setting, so a later version can add a line without disturbing the ones
//! already in the file. A file that is missing, unreadable, or written by a
//! newer version is not an error: the lines this version understands are used
//! and everything else falls back to the defaults.

use std::path::PathBuf;

/// Everything remembered between runs. Everything else in the window belongs
/// to the file that is open, and starts fresh with the next one.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Settings {
    /// The *Sound* switch. Off starts the next run silent; what is saved is
    /// never affected either way.
    pub sound_on: bool,
    /// Whether the start of a run asks GitHub for a newer release. On, because
    /// a program nobody is told about is a program that is never updated.
    pub update_on: bool,
    /// How many saves have finished, counting the first as one. The Save dialog
    /// puts the count after the name from the second one on (`a_cut_2.mp4`), so
    /// each save has its own suggested name whether or not the folder is
    /// looked at, and the count carries on after a restart.
    pub export_count: u32,
}

impl Default for Settings {
    fn default() -> Self {
        // On, because a video that is played should sound like one.
        Self { sound_on: true, update_on: true, export_count: 1 }
    }
}

impl Settings {
    /// What this machine has, or the defaults when nothing is saved yet.
    pub fn load() -> Self {
        let Some(path) = path() else {
            return Self::default();
        };
        match std::fs::read_to_string(path) {
            Ok(text) => Self::parse(&text),
            Err(_) => Self::default(),
        }
    }

    /// Writes them back. Failing to save must not get in the way of using the
    /// program - a read-only profile is no reason to refuse to play a video -
    /// so errors are dropped here.
    pub fn save(&self) {
        let Some(path) = path() else { return };
        if let Some(dir) = path.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        let _ = std::fs::write(path, self.text());
    }

    fn text(&self) -> String {
        format!(
            "sound={}\nupdate={}\nexports={}\n",
            if self.sound_on { "on" } else { "off" },
            if self.update_on { "on" } else { "off" },
            self.export_count.max(1)
        )
    }

    /// Reads what [`Settings::text`] writes, ignoring comments, blank lines,
    /// and keys this version does not know.
    fn parse(text: &str) -> Self {
        let mut s = Self::default();
        for line in text.lines() {
            let line = line.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let Some((key, value)) = line.split_once('=') else {
                continue;
            };
            let on = !matches!(value.trim(), "off" | "false" | "0");
            match key.trim() {
                "sound" => s.sound_on = on,
                "update" => s.update_on = on,
                "exports" => {
                    if let Ok(n) = value.trim().parse::<u32>() {
                        s.export_count = n.max(1);
                    }
                }
                _ => {}
            }
        }
        s
    }
}

/// `%LOCALAPPDATA%\finnCrop\settings.txt`, in the folder the unpacked FFmpeg
/// already lives under.
fn path() -> Option<PathBuf> {
    std::env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .filter(|p| p.is_dir())
        .map(|p| p.join("finnCrop").join("settings.txt"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_sound_switch_survives_a_round_trip() {
        for sound_on in [true, false] {
            let s = Settings { sound_on, ..Settings::default() };
            assert_eq!(Settings::parse(&s.text()), s, "sound_on {sound_on}");
        }
    }

    #[test]
    fn the_update_switch_survives_a_round_trip() {
        for update_on in [true, false] {
            let s = Settings { update_on, ..Settings::default() };
            assert_eq!(Settings::parse(&s.text()), s, "update_on {update_on}");
        }
        // One switch is written and read without disturbing the other.
        let s = Settings { sound_on: false, update_on: false, ..Settings::default() };
        assert_eq!(Settings::parse(&s.text()), s);
    }

    #[test]
    fn the_export_count_survives_a_round_trip() {
        for n in [1u32, 2, 17] {
            let s = Settings { export_count: n, ..Settings::default() };
            assert_eq!(Settings::parse(&s.text()), s, "export_count {n}");
        }
        // A file from before the count existed starts at the first export, and
        // a bad line leaves it there without breaking the other settings.
        assert_eq!(Settings::parse("sound=off\nupdate=off\n").export_count, 1);
        assert_eq!(Settings::parse("sound=off\nexports=oops\nupdate=off\n").export_count, 1);
        assert_eq!(Settings::parse("exports=0\n").export_count, 1);
        assert_eq!(Settings::parse("exports=7\n").export_count, 7);
    }

    #[test]
    fn a_missing_or_odd_file_falls_back_to_the_defaults() {
        assert!(Settings::default().sound_on, "a fresh install plays sound");
        assert!(Settings::default().update_on, "a fresh install checks for updates");
        assert_eq!(Settings::parse(""), Settings::default());
        // Junk, a comment, and a key from a newer version: none of them is an
        // error, and none of them changes what this version understands.
        assert_eq!(Settings::parse("nonsense\nfuture=1\n"), Settings::default());
        assert_eq!(Settings::parse("# sound=off\n"), Settings::default());
        assert!(!Settings::parse("sound = false\n").sound_on);
        assert!(!Settings::parse("sound=0\n").sound_on);
        assert!(Settings::parse("sound=on\n").sound_on);
        assert!(!Settings::parse("update=off\n").update_on);
        assert!(!Settings::parse("update=0\n").update_on);
        // A file written before the check existed has no `update` line, and
        // gains the default rather than turning the check off.
        assert!(Settings::parse("sound=off\n").update_on);
    }
}
