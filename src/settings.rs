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
///
/// The format and the quality step are deliberately not here: they follow the
/// file that is opened (a GIF is no format for a sound, an MP4 is no format for
/// a picture), and each open resets them when they do not apply.
#[derive(Clone, Copy, PartialEq, Debug)]
pub struct Settings {
    /// Whether the start of a run asks GitHub for a newer release. On, because
    /// a program nobody is told about is a program that is never updated.
    pub update_on: bool,
    /// How many saves have finished, counting the first as one. The Save dialog
    /// puts the count after the name from the second one on (`a_cut_2.mp4`), so
    /// each save has its own suggested name whether or not the folder is
    /// looked at, and the count carries on after a restart.
    pub export_count: u32,
    /// The file's own sound level, in percent (0..=200).
    pub volume: f32,
    pub keep_metadata: bool,
    pub keep_audio: bool,
    /// Draw the preview as whole pixels rather than smoothed.
    pub disable_smoothing: bool,
    /// The music row: crossfade between added files, its length, the fades at
    /// the ends (and whether each is on), looping a short bed, and the bed's
    /// level in the mix.
    pub crossfade: bool,
    pub fade_in: f64,
    pub fade_out: f64,
    pub fade_in_on: bool,
    pub fade_out_on: bool,
    pub crossfade_secs: f64,
    pub loop_music: bool,
    /// The video loops until the added audio has played once.
    pub loop_video: bool,
    pub music_volume: f32,
    /// A picture's clip follows the added audio's length.
    pub follow_audio: bool,
    /// Encode with the GPU (HEVC) when the Format row says so.
    pub gpu: bool,
    /// The output height when the picture is made smaller, 0 for the source's
    /// own size. Only ever lowers.
    pub out_height: u32,
}

impl Default for Settings {
    fn default() -> Self {
        // On, because a video that is played should sound like one.
        Self {
            update_on: true,
            export_count: 1,
            volume: 100.0,
            keep_metadata: true,
            keep_audio: true,
            disable_smoothing: true,
            crossfade: false,
            fade_in: 0.0,
            fade_out: 0.0,
            fade_in_on: true,
            fade_out_on: true,
            crossfade_secs: 1.0,
            loop_music: false,
            loop_video: false,
            music_volume: 100.0,
            follow_audio: false,
            gpu: false,
            out_height: 0,
        }
    }
}

/// A number as the file writes it: plain decimal, no trailing zeros.
fn num(x: f64) -> String {
    let mut s = format!("{x:.3}");
    if s.contains('.') {
        s = s.trim_end_matches('0').trim_end_matches('.').to_string();
    }
    if s == "-0" {
        "0".to_string()
    } else {
        s
    }
}

fn on_off(b: bool) -> &'static str {
    if b {
        "on"
    } else {
        "off"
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
            "update={}\nexports={}\nvolume={}\nkeep_metadata={}\nkeep_audio={}\nsmoothing={}\ncrossfade={}\nfade_in={}\nfade_out={}\nfade_in_on={}\nfade_out_on={}\nxfade_secs={}\nloop={}\nloop_video={}\nmusic_volume={}\nfollow_audio={}\ngpu={}\nout_height={}\n",
            on_off(self.update_on),
            self.export_count.max(1),
            num(self.volume as f64),
            on_off(self.keep_metadata),
            on_off(self.keep_audio),
            on_off(self.disable_smoothing),
            on_off(self.crossfade),
            num(self.fade_in),
            num(self.fade_out),
            on_off(self.fade_in_on),
            on_off(self.fade_out_on),
            num(self.crossfade_secs),
            on_off(self.loop_music),
            on_off(self.loop_video),
            num(self.music_volume as f64),
            on_off(self.follow_audio),
            on_off(self.gpu),
            self.out_height,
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
            let value = value.trim();
            let on = !matches!(value, "off" | "false" | "0");
            let number = |fallback: f64| value.parse::<f64>().unwrap_or(fallback);
            match key.trim() {
                "update" => s.update_on = on,
                "exports" => {
                    if let Ok(n) = value.parse::<u32>() {
                        s.export_count = n.max(1);
                    }
                }
                "volume" => s.volume = number(s.volume as f64).clamp(0.0, 200.0) as f32,
                "keep_metadata" => s.keep_metadata = on,
                "keep_audio" => s.keep_audio = on,
                "smoothing" => s.disable_smoothing = on,
                "crossfade" => s.crossfade = on,
                "fade_in" => s.fade_in = number(s.fade_in).max(0.0),
                "fade_out" => s.fade_out = number(s.fade_out).max(0.0),
                "fade_in_on" => s.fade_in_on = on,
                "fade_out_on" => s.fade_out_on = on,
                "xfade_secs" => s.crossfade_secs = number(s.crossfade_secs).clamp(0.0, 60.0),
                "loop" => s.loop_music = on,
                "loop_video" => s.loop_video = on,
                "music_volume" => s.music_volume = number(s.music_volume as f64).clamp(0.0, 200.0) as f32,
                "follow_audio" => s.follow_audio = on,
                "gpu" => s.gpu = on,
                "out_height" => {
                    if let Ok(h) = value.parse::<u32>() {
                        s.out_height = h;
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
    fn the_update_switch_survives_a_round_trip() {
        for update_on in [true, false] {
            let s = Settings { update_on, ..Settings::default() };
            assert_eq!(Settings::parse(&s.text()), s, "update_on {update_on}");
        }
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

    /// Every control in the window's rows comes back as it was left.
    #[test]
    fn the_window_controls_survive_a_round_trip() {
        let s = Settings {
            volume: 137.0,
            keep_metadata: false,
            keep_audio: false,
            disable_smoothing: false,
            crossfade: true,
            fade_in: 1.5,
            fade_out: 2.25,
            fade_in_on: false,
            fade_out_on: true,
            crossfade_secs: 0.5,
            loop_music: true,
            loop_video: true,
            music_volume: 30.0,
            follow_audio: true,
            gpu: true,
            out_height: 480,
            ..Settings::default()
        };
        assert_eq!(Settings::parse(&s.text()), s);
        // Written and read again unchanged: no trailing zeros in the file.
        assert!(s.text().contains("volume=137\n"), "{}", s.text());
        assert!(s.text().contains("fade_in=1.5\n"), "{}", s.text());
    }

    #[test]
    fn a_missing_or_odd_file_falls_back_to_the_defaults() {
        assert!(Settings::default().update_on, "a fresh install checks for updates");
        assert_eq!(Settings::parse(""), Settings::default());
        // Junk, a comment, and a key from a newer version: none of them is an
        // error, and none of them changes what this version understands.
        assert_eq!(Settings::parse("nonsense\nfuture=1\n"), Settings::default());
        assert_eq!(Settings::parse("# sound=off\n"), Settings::default());
        // A key this version no longer has is simply ignored.
        assert_eq!(Settings::parse("sound=off\napply_volume=on\n"), Settings::default());
        assert!(!Settings::parse("update=off\n").update_on);
        assert!(!Settings::parse("update=0\n").update_on);
        // A file written before the check existed has no `update` line, and
        // gains the default rather than turning the check off.
        assert!(Settings::parse("sound=off\n").update_on);
        // A number that is not one keeps its default; one out of range is
        // pulled back into it.
        assert_eq!(Settings::parse("volume=loud\n").volume, 100.0);
        assert_eq!(Settings::parse("volume=900\n").volume, 200.0);
        assert_eq!(Settings::parse("music_volume=-5\n").music_volume, 0.0);
        assert_eq!(Settings::parse("fade_in=-2\n").fade_in, 0.0);
        assert_eq!(Settings::parse("xfade_secs=999\n").crossfade_secs, 60.0);
    }
}
