//! FFmpeg / ffprobe integration. No GUI types in here.

use std::ffi::OsString;
use std::io::{BufRead, BufReader, Read};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

pub type Res<T> = Result<T, String>;
pub const CANCELLED: &str = "Cancelled";

/// How long a single picture becomes when it is opened: half a second, which
/// is what "turn this image into a clip" almost always means.
pub const STILL_SECONDS: f64 = 0.5;

/// Extensions read as one picture rather than as a movie. A file with one of
/// these and no duration is opened as a still; anything else that reports no
/// duration is refused, because a broken video should say so rather than
/// quietly turn into a half-second clip of nothing.
pub const IMAGE_EXTS: &[&str] = &["png", "jpg", "jpeg", "bmp", "webp", "tif", "tiff", "avif", "gif"];

#[derive(Clone, Debug)]
pub struct Bins {
    pub ffmpeg: PathBuf,
    pub ffprobe: PathBuf,
}

fn bin_names() -> (&'static str, &'static str) {
    if cfg!(windows) {
        ("ffmpeg.exe", "ffprobe.exe")
    } else {
        ("ffmpeg", "ffprobe")
    }
}

/// Where the two programs come from, in order of preference:
///
///   1. the copies packed into this executable (unpacked on first use),
///   2. files sitting next to the executable,
///   3. ffmpeg and ffprobe on PATH.
pub fn find_bins() -> Res<Bins> {
    let (n1, n2) = bin_names();
    let mut why: Vec<String> = Vec::new();

    match crate::bundled::bins() {
        Ok(bins) => return Ok(bins),
        Err(e) => why.push(e),
    }

    let exe_dir = std::env::current_exe().ok().and_then(|p| p.parent().map(|d| d.to_path_buf()));
    let find = |name: &str| -> Option<PathBuf> {
        if let Some(d) = &exe_dir {
            let p = d.join(name);
            if p.is_file() {
                return Some(p);
            }
        }
        let paths = std::env::var_os("PATH")?;
        std::env::split_paths(&paths).map(|d| d.join(name)).find(|p| p.is_file())
    };
    match (find(n1), find(n2)) {
        (Some(ffmpeg), Some(ffprobe)) => Ok(Bins { ffmpeg, ffprobe }),
        _ => {
            why.push(format!("Also no {n1} and {n2} next to this program or on PATH."));
            Err(why.join("\n\n"))
        }
    }
}

/// A command for one of the packed programs, with no console window behind it.
pub(crate) fn command(bin: &Path) -> Command {
    #[allow(unused_mut)]
    let mut c = Command::new(bin);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        c.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    }
    c
}

#[derive(Clone, Debug)]
pub struct VideoInfo {
    pub path: PathBuf,
    /// Size as displayed (rotation already applied).
    pub width: u32,
    pub height: u32,
    pub duration: f64,
    #[allow(dead_code)]
    pub fps: f64,
    pub v_codec: String,
    pub a_codec: Option<String>,
    pub ext: String,
    /// True for a picture. Its duration is `STILL_SECONDS` and it is looped
    /// rather than decoded, so a frame exists at every position on the
    /// timeline and any length of it can be written.
    pub still: bool,
}

fn parse_f64(v: &serde_json::Value) -> Option<f64> {
    match v {
        serde_json::Value::String(s) => s.trim().parse::<f64>().ok(),
        serde_json::Value::Number(n) => n.as_f64(),
        _ => None,
    }
}

fn parse_rate(s: &str) -> Option<f64> {
    let mut it = s.split('/');
    let a: f64 = it.next()?.trim().parse().ok()?;
    let b: f64 = it.next().map(|x| x.trim().parse().ok()).unwrap_or(Some(1.0))?;
    if b == 0.0 {
        None
    } else {
        Some(a / b)
    }
}

pub fn probe(bins: &Bins, path: &Path) -> Res<VideoInfo> {
    let out = command(&bins.ffprobe)
        .args(["-v", "error", "-print_format", "json", "-show_format", "-show_streams"])
        .arg(path)
        .stdin(Stdio::null())
        .output()
        .map_err(|e| format!("Failed to run ffprobe: {e}"))?;
    if !out.status.success() {
        return Err(format!(
            "ffprobe could not read this file:\n{}",
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).map_err(|e| e.to_string())?;
    let streams = v["streams"].as_array().ok_or("No streams found in this file")?;
    let vs = streams
        .iter()
        .find(|s| s["codec_type"] == "video" && s["disposition"]["attached_pic"].as_i64().unwrap_or(0) == 0)
        .ok_or("This file has no video stream")?;
    let mut width = vs["width"].as_u64().ok_or("Video has no width")? as u32;
    let mut height = vs["height"].as_u64().ok_or("Video has no height")? as u32;

    // Rotation: display matrix side data (new) or "rotate" tag (old).
    let mut rot: Option<f64> = vs["tags"]["rotate"].as_str().and_then(|s| s.parse().ok());
    if let Some(list) = vs["side_data_list"].as_array() {
        for sd in list {
            if let Some(r) = parse_f64(&sd["rotation"]) {
                rot = Some(r);
            }
        }
    }
    if let Some(r) = rot {
        let r = (r.abs().round() as i64) % 360;
        if r == 90 || r == 270 {
            std::mem::swap(&mut width, &mut height);
        }
    }

    let duration = parse_f64(&vs["duration"])
        .filter(|d| *d > 0.0)
        .or_else(|| parse_f64(&v["format"]["duration"]))
        .filter(|d| *d > 0.0);
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| e.to_ascii_lowercase())
        .filter(|e| !e.is_empty())
        .unwrap_or_else(|| "mkv".to_string());
    // A picture has no duration of its own, and a one-frame GIF has almost
    // none. Both are opened as a still: half a second of the picture, with no
    // sound. Any other file with no duration is left to fail with a message,
    // which is what a damaged video deserves.
    let still = match duration {
        None => IMAGE_EXTS.contains(&ext.as_str()),
        Some(d) => ext == "gif" && d <= 0.05,
    };
    let duration = if still {
        STILL_SECONDS
    } else {
        duration.ok_or("Could not determine the video duration")?
    };
    let fps = if still {
        30.0
    } else {
        vs["avg_frame_rate"]
            .as_str()
            .and_then(parse_rate)
            .filter(|f| *f > 0.0)
            .or_else(|| vs["r_frame_rate"].as_str().and_then(parse_rate))
            .filter(|f| *f > 0.0)
            .unwrap_or(30.0)
    };
    let v_codec = vs["codec_name"].as_str().unwrap_or("unknown").to_string();
    let a_codec = streams
        .iter()
        .find(|s| s["codec_type"] == "audio")
        .and_then(|s| s["codec_name"].as_str())
        .map(|s| s.to_string());

    Ok(VideoInfo { path: path.to_path_buf(), width, height, duration, fps, v_codec, a_codec, ext, still })
}

pub fn fmt_secs(t: f64) -> String {
    format!("{:.3}", t.max(0.0))
}

/// Size of the preview frame (keeps aspect, max 1280 on the long side).
pub fn preview_size(w: u32, h: u32) -> (usize, usize) {
    fit_size(w, h, 1280)
}

/// The same, with the long side capped at `max_side` instead of 1280. A
/// zoomed preview asks for more than 1280 so that one video pixel still has a
/// pixel of its own on screen; it never goes past the source's own size.
pub fn fit_size(w: u32, h: u32, max_side: u32) -> (usize, usize) {
    let m = w.max(h).max(1) as f64;
    let s = (max_side.max(1) as f64 / m).min(1.0);
    (((w as f64 * s).round() as usize).max(1), ((h as f64 * s).round() as usize).max(1))
}

/// One RGBA frame at time `t`, already scaled to `pw` x `ph`. FFmpeg
/// auto-rotates, so it matches `VideoInfo` size.
///
/// `still` loops the single picture, which is what puts it at any `t` rather
/// than only at the start.
pub fn grab_frame(bins: &Bins, path: &Path, t: f64, still: bool, pw: usize, ph: usize) -> Res<(usize, usize, Vec<u8>)> {
    let mut cmd = command(&bins.ffmpeg);
    cmd.args(["-v", "error", "-ss"]).arg(fmt_secs(t));
    if still {
        cmd.args(["-loop", "1"]);
    }
    let out = cmd
        .arg("-i")
        .arg(path)
        .args(["-frames:v", "1", "-an", "-sn", "-vf"])
        .arg(format!("scale={pw}:{ph}"))
        .args(["-pix_fmt", "rgba", "-f", "rawvideo", "-"])
        .stdin(Stdio::null())
        .output()
        .map_err(|e| format!("Failed to run ffmpeg: {e}"))?;
    let need = pw * ph * 4;
    if out.stdout.len() < need {
        return Err("Could not read a frame at this position".to_string());
    }
    let mut data = out.stdout;
    data.truncate(need);
    Ok((pw, ph, data))
}

/// Real-time playback of a slice of the video, picture only. The sound is a
/// second, separate decoder (`audio::Sound`), so a machine with no working
/// sound device still gets its preview.
///
/// One ffmpeg process decodes `from`..`until` and writes raw RGBA frames to a
/// pipe as fast as it can; the reader thread hands them on one per frame of the
/// video's own rate, timed from the first one to arrive. A thread keeps only the
/// newest frame, so the window never waits on the decoder: frames that arrive
/// while the UI is busy are dropped, which is what playback should do anyway.
///
/// The counter of decoded frames is what tells the app where the picture is.
/// Counting *shown* frames instead would let the playhead fall behind the
/// picture whenever a frame is dropped, and playback would then run past the
/// end of the trim.
pub struct Player {
    frame: Arc<Mutex<Option<(usize, usize, Vec<u8>)>>>,
    decoded: Arc<AtomicU64>,
    cancel: Arc<AtomicBool>,
    done: Arc<AtomicBool>,
    child: Arc<Mutex<Option<std::process::Child>>>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Player {
    /// Starts decoding at `from` seconds and stops at `until`. `on_frame` is
    /// called after every frame (and once at the end) so the app can repaint.
    pub fn start(
        bins: &Bins,
        path: &Path,
        from: f64,
        until: f64,
        w: u32,
        h: u32,
        fps: f64,
        crop: Option<(u32, u32, u32, u32)>,
        on_frame: Arc<dyn Fn() + Send + Sync>,
    ) -> Res<Self> {
        // A crop is cut out by the decoder itself, so what arrives is the
        // selection at its own resolution rather than a small piece of the
        // whole frame blown up to fill the window.
        let (cw, ch) = crop.map(|(w, h, _, _)| (w, h)).unwrap_or((w, h));
        let (pw, ph) = preview_size(cw, ch);
        let vf = match crop {
            Some((cw, ch, cx, cy)) => format!("crop={cw}:{ch}:{cx}:{cy},scale={pw}:{ph}"),
            None => format!("scale={pw}:{ph}"),
        };
        // Deliberately no -re. It paces against the moment ffmpeg started, so a
        // slow seek - which has to decode forward from the keyframe before the
        // start point - leaves the first second of the clip overdue, and ffmpeg
        // then flushes it out at up to twice the speed. That is the stutter at
        // the top of playback on a file with long groups of pictures.
        //
        // Decoding is left unthrottled and the reader below hands frames on at
        // the video's own rate, measured from the first frame that arrives: the
        // wait for that frame stays (it is the seek), but the speed after it is
        // right from the start.
        let mut child = command(&bins.ffmpeg)
            .args(["-hide_banner", "-loglevel", "error", "-ss"])
            .arg(fmt_secs(from))
            .arg("-i")
            .arg(path)
            .args(["-t"])
            .arg(fmt_secs((until - from).max(0.05)))
            .args(["-an", "-sn", "-vf"])
            .arg(vf)
            .args(["-pix_fmt", "rgba", "-f", "rawvideo", "-"])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|e| format!("Could not start playback: {e}"))?;
        let stdout = child.stdout.take().ok_or("ffmpeg gave no picture to read")?;

        let frame = Arc::new(Mutex::new(None));
        let decoded = Arc::new(AtomicU64::new(0));
        let cancel = Arc::new(AtomicBool::new(false));
        let done = Arc::new(AtomicBool::new(false));

        let thread = {
            let (frame, decoded, cancel, done) =
                (frame.clone(), decoded.clone(), cancel.clone(), done.clone());
            std::thread::spawn(move || {
                let need = pw * ph * 4;
                let mut buf = vec![0u8; need];
                let mut reader = BufReader::with_capacity(need, stdout);
                // One frame every 1/fps, counted from the first one to arrive.
                let step = if fps.is_finite() && fps > 1.0 && fps < 1000.0 { 1.0 / fps } else { 1.0 / 30.0 };
                let mut base: Option<std::time::Instant> = None;
                let mut shown: u64 = 0;
                while !cancel.load(Ordering::Relaxed) {
                    if reader.read_exact(&mut buf).is_err() {
                        break; // end of the slice, or ffmpeg was killed
                    }
                    let t0 = *base.get_or_insert_with(std::time::Instant::now);
                    let due = t0 + std::time::Duration::from_secs_f64(step * shown as f64);
                    if let Some(wait) = due.checked_duration_since(std::time::Instant::now()) {
                        std::thread::sleep(wait);
                    }
                    shown += 1;
                    decoded.store(shown, Ordering::Relaxed);
                    if let Ok(mut slot) = frame.lock() {
                        *slot = Some((pw, ph, buf.clone()));
                    }
                    on_frame();
                }
                done.store(true, Ordering::Relaxed);
                on_frame();
            })
        };

        Ok(Self {
            frame,
            decoded,
            cancel,
            done,
            child: Arc::new(Mutex::new(Some(child))),
            thread: Some(thread),
        })
    }

    /// The newest frame, if one has arrived since the last call.
    pub fn take_frame(&self) -> Option<(usize, usize, Vec<u8>)> {
        self.frame.lock().ok().and_then(|mut slot| slot.take())
    }

    /// How many frames have been decoded since playback started. The last one
    /// is the one on screen, so this is the playhead in frames.
    pub fn decoded(&self) -> u64 {
        self.decoded.load(Ordering::Relaxed)
    }

    /// True once the decoder has reached the end of the slice.
    pub fn finished(&self) -> bool {
        self.done.load(Ordering::Relaxed)
    }

    /// Stops decoding. Safe to call more than once; also runs on drop.
    ///
    /// The decoder has to be killed before the reader thread is joined: that
    /// thread is blocked on the pipe, and only a dead ffmpeg closes it.
    pub fn stop(&mut self) {
        self.cancel.store(true, Ordering::Relaxed);
        if let Ok(mut slot) = self.child.lock() {
            if let Some(mut c) = slot.take() {
                let _ = c.kill();
                let _ = c.wait();
            }
        }
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

impl Drop for Player {
    fn drop(&mut self) {
        self.stop();
    }
}

/// Times (seconds) of all video keyframes. Reads packet headers only, so it is fast.
pub fn keyframes(bins: &Bins, path: &Path) -> Res<Vec<f64>> {
    let out = command(&bins.ffprobe)
        .args(["-v", "error", "-select_streams", "v:0", "-show_entries", "packet=pts_time,flags", "-of", "csv=p=0"])
        .arg(path)
        .stdin(Stdio::null())
        .output()
        .map_err(|e| format!("Failed to run ffprobe: {e}"))?;
    if !out.status.success() {
        return Err("Could not list keyframes".to_string());
    }
    let mut v: Vec<f64> = String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter_map(|line| {
            let mut t = None;
            let mut key = false;
            for part in line.split(',') {
                if part.contains('K') {
                    key = true;
                } else if let Ok(x) = part.trim().parse::<f64>() {
                    t = Some(x);
                }
            }
            if key {
                t
            } else {
                None
            }
        })
        .collect();
    v.sort_by(|a, b| a.partial_cmp(b).unwrap());
    v.dedup_by(|a, b| (*a - *b).abs() < 1e-6);
    Ok(v)
}

/// Is stream copy into this container likely to work? Returns a message if not.
/// Audio that the container allows but common players on Windows do not:
/// Opus and Vorbis inside .mp4/.mov. Copying them yields a file that finnCrop
/// plays and the system player may open to a still frame, so the audio is
/// converted to AAC instead.
pub fn audio_needs_aac(info: &VideoInfo, out_ext: &str) -> bool {
    let mov_family = matches!(out_ext, "mp4" | "m4v" | "mov");
    mov_family && matches!(info.a_codec.as_deref(), Some("opus") | Some("vorbis"))
}

/// Container for "extract audio, same as source". The source codec decides:
/// a copy into a container that cannot hold it would have to be re-encoded,
/// and that is no longer the same sound.
pub fn audio_ext(codec: &str) -> &'static str {
    match codec {
        "aac" | "alac" => "m4a",
        "mp3" => "mp3",
        "opus" => "opus",
        "vorbis" => "ogg",
        "flac" => "flac",
        "ac3" => "ac3",
        "eac3" => "eac3",
        c if c.starts_with("pcm_") => "wav",
        // Matroska audio carries everything else untouched.
        _ => "mka",
    }
}

pub fn copy_compat(info: &VideoInfo, out_ext: &str) -> Option<String> {
    let mov_family = matches!(out_ext, "mp4" | "m4v" | "mov");
    if mov_family {
        let v_ok = matches!(
            info.v_codec.as_str(),
            "h264" | "hevc" | "mpeg4" | "av1" | "vp9" | "mjpeg" | "mpeg2video"
        ) || (out_ext == "mov" && info.v_codec == "prores");
        let a_ok = match &info.a_codec {
            None => true,
            // Opus and Vorbis are not copied, they are converted to AAC (see
            // `audio_needs_aac`), so they belong here: a file that only needs
            // its audio converted is one this can still produce.
            Some(a) => {
                matches!(a.as_str(), "aac" | "mp3" | "mp2" | "ac3" | "eac3" | "alac" | "flac" | "opus" | "vorbis")
                    || (out_ext == "mov" && a.starts_with("pcm"))
            }
        };
        if !v_ok || !a_ok {
            return Some(format!(
                "Can't copy {}{} into .{out_ext} without re-encoding. Choose MKV or \"Same as source\".",
                info.v_codec,
                info.a_codec.as_ref().map(|a| format!("/{a}")).unwrap_or_default()
            ));
        }
    } else if out_ext == "webm" {
        let v_ok = matches!(info.v_codec.as_str(), "vp8" | "vp9" | "av1");
        let a_ok = info.a_codec.as_deref().map(|a| matches!(a, "vorbis" | "opus")).unwrap_or(true);
        if !v_ok || !a_ok {
            return Some("These codecs can't be copied into WebM. Choose MKV.".to_string());
        }
    }
    None
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Mode {
    /// Re-encode the picture, with an optional crop; the audio is copied.
    ///
    /// Every cut goes through here. A stream copy can only begin on a keyframe,
    /// so it cannot start where the trim says unless the trim happens to land
    /// on one; re-encoding can, and cutting where it was asked matters more
    /// than the time a copy would save.
    Video,
    /// Streams copied without seeking. Only for stripping metadata when the
    /// picture is otherwise untouched: no cut, no crop, so there is nothing to
    /// seek to and nothing that can land in the wrong place.
    Remux,
    /// Animated GIF: palette built in one pass, encoded in a second.
    Gif,
    /// The sound only: the picture is dropped. With `Job::audio_kbps` set it is
    /// re-encoded to MP3; otherwise it is stream-copied into whichever
    /// container its codec calls for (see `audio_ext`). `Job::volume` forces a
    /// re-encode into that container with `audio_encoder`.
    Audio,
}

/// Geometry and frame rate for a GIF export. GIF has no audio and no 24-bit
/// colour, so the file size is decided by these three numbers rather than by a
/// bitrate.
#[derive(Clone, Copy, Debug)]
pub struct GifOpts {
    pub fps: u32,
    pub width: u32,
    pub height: u32,
    /// Palette entries, 2..=256.
    pub colors: u16,
}

impl Default for GifOpts {
    fn default() -> Self {
        Self { fps: 15, width: 640, height: 360, colors: 256 }
    }
}

#[derive(Clone, Debug)]
pub struct Job {
    pub input: PathBuf,
    pub output: PathBuf,
    pub mode: Mode,
    pub start: f64,
    pub dur: f64,
    /// (w, h, x, y) in video pixels.
    pub crop: Option<(u32, u32, u32, u32)>,
    /// The input is a single picture: it is looped at 30 fps, so `-t` can cut
    /// any length out of it.
    pub still: bool,
    pub keep_metadata: bool,
    pub crf: u32,
    /// Re-encode audio to AAC instead of copying (used as a fallback).
    pub audio_aac: bool,
    /// False drops the audio track entirely.
    pub keep_audio: bool,
    /// Set for `Mode::Gif`.
    pub gif: Option<GifOpts>,
    /// Set for `Mode::Audio`: `Some(kbps)` encodes MP3 at that bitrate, `None`
    /// copies the source stream as it is. Ignored in every other mode.
    pub audio_kbps: Option<u32>,
    /// A gain to apply to the sound (`-af volume`). Asking for one forces the
    /// audio to be re-encoded, since a copied stream cannot be filtered.
    pub volume: Option<f64>,
}

macro_rules! push_args {
    ($v:ident; $($x:expr),* $(,)?) => { $( $v.push(OsString::from($x)); )* };
}

/// The gain as ffmpeg reads it: a plain decimal with no trailing zeros, so the
/// arguments say `volume=1.5` rather than `volume=1.500`.
fn gain_text(gain: f64) -> String {
    let mut s = format!("{gain:.3}");
    if s.contains('.') {
        let n = s.trim_end_matches('0').trim_end_matches('.').len();
        s.truncate(n);
    }
    s
}

/// The encoder a re-encoded audio export uses, chosen by the container its
/// extension names. A copy cannot be turned down, so the sound has to be
/// decoded and encoded again, into something the container actually holds.
pub fn audio_encoder(ext: &str) -> &'static str {
    match ext {
        "mp3" => "libmp3lame",
        "opus" => "libopus",
        "ogg" => "libvorbis",
        "flac" => "flac",
        "wav" => "pcm_s16le",
        "ac3" => "ac3",
        "eac3" => "eac3",
        // .m4a and .mka both take AAC, and it is the safe answer elsewhere.
        _ => "aac",
    }
}

/// FLAC and PCM have no bitrate to set, and asking for one makes ffmpeg fail.
fn encoder_takes_bitrate(enc: &str) -> bool {
    !matches!(enc, "flac" | "pcm_s16le")
}

pub fn build_args(job: &Job) -> Vec<OsString> {
    let mut a: Vec<OsString> = Vec::new();
    let ext = job.output.extension().and_then(|e| e.to_str()).unwrap_or("").to_ascii_lowercase();
    // m4a is the MP4 container under another name, so it takes the same flags.
    let mov_family = matches!(ext.as_str(), "mp4" | "m4v" | "mov" | "m4a");

    push_args!(a; "-hide_banner", "-loglevel", "error", "-y", "-ss", fmt_secs(job.start));
    // A picture is one frame at 0 s, so it is looped into a stream before the
    // trim can mean anything.
    if job.still {
        push_args!(a; "-loop", "1", "-framerate", "30");
    }
    push_args!(a; "-i", job.input.clone());
    push_args!(a; "-t", fmt_secs(job.dur));
    if job.mode != Mode::Audio {
        push_args!(a; "-map", "0:v:0");
        if job.keep_audio {
            push_args!(a; "-map", "0:a?");
        }
    }

    match job.mode {
        Mode::Remux => {
            push_args!(a; "-c", "copy");
            if !job.keep_audio {
                push_args!(a; "-an");
            } else if let Some(gain) = job.volume {
                push_args!(a; "-af", format!("volume={}", gain_text(gain)), "-c:a", "aac", "-b:a", "192k");
            } else if job.audio_aac {
                push_args!(a; "-c:a", "aac", "-b:a", "192k");
            }
            push_args!(a; "-avoid_negative_ts", "make_zero");
        }
        Mode::Gif => unreachable!("GIF exports are built by gif_args()"),
        Mode::Video => {
            // One -vf wins over the last one, so the crop and the still's
            // 4:2:0 padding are decided together.
            let mut chain = String::new();
            if let Some((w, h, x, y)) = job.crop {
                chain.push_str(&format!("crop={w}:{h}:{x}:{y}"));
            }
            if job.still {
                // x264 in yuv420p refuses an odd width or height, and a photo
                // is not required to be even. Cropping already lands on even
                // numbers; an uncropped picture has nothing to snap it.
                if !chain.is_empty() {
                    chain.push(',');
                }
                chain.push_str("scale=trunc(iw/2)*2:trunc(ih/2)*2");
            }
            if !chain.is_empty() {
                push_args!(a; "-vf", chain);
            }
            push_args!(a; "-c:v", "libx264", "-crf", job.crf.to_string(), "-preset", "fast", "-pix_fmt", "yuv420p");
            if !job.keep_audio {
                push_args!(a; "-an");
            } else if let Some(gain) = job.volume {
                push_args!(a; "-af", format!("volume={}", gain_text(gain)), "-c:a", "aac", "-b:a", "192k");
            } else if job.audio_aac {
                push_args!(a; "-c:a", "aac", "-b:a", "192k");
            } else {
                push_args!(a; "-c:a", "copy");
            }
        }
        Mode::Audio => {
            push_args!(a; "-map", "0:a:0", "-vn", "-sn", "-dn");
            match (job.volume, job.audio_kbps) {
                (None, Some(kbps)) => {
                    push_args!(a; "-c:a", "libmp3lame", "-b:a", format!("{kbps}k"));
                }
                (None, None) => {
                    push_args!(a; "-c:a", "copy");
                }
                (Some(gain), kbps) => {
                    // The container decides the codec. The quality step is a
                    // bitrate only for the MP3 export; everything else gets
                    // the usual 192k when its encoder takes one at all.
                    let enc = audio_encoder(&ext);
                    push_args!(a; "-af", format!("volume={}", gain_text(gain)), "-c:a", enc);
                    if encoder_takes_bitrate(enc) {
                        push_args!(a; "-b:a", format!("{}k", kbps.unwrap_or(192)));
                    }
                }
            }
            // A copied stream keeps the timestamps it was cut at; the export
            // should begin at zero like a re-encoded one does.
            push_args!(a; "-avoid_negative_ts", "make_zero");
        }
    }

    if job.mode == Mode::Audio {
        if job.keep_metadata {
            push_args!(a; "-map_metadata", "0");
            if mov_family {
                push_args!(a; "-movflags", "+faststart+use_metadata_tags");
            }
        } else {
            push_args!(a; "-map_metadata", "-1", "-map_metadata:s:a", "-1");
            push_args!(a; "-fflags", "+bitexact", "-flags:a", "+bitexact");
            if mov_family {
                push_args!(a; "-movflags", "+faststart");
            }
        }
    } else if job.keep_metadata {
        push_args!(a; "-map_metadata", "0", "-map_chapters", "0");
        if mov_family {
            push_args!(a; "-movflags", "+faststart+use_metadata_tags");
        }
    } else {
        push_args!(a; "-map_metadata", "-1", "-map_chapters", "-1");
        push_args!(a; "-map_metadata:s:v", "-1", "-map_metadata:s:a", "-1");
        push_args!(a; "-fflags", "+bitexact", "-flags:v", "+bitexact", "-flags:a", "+bitexact");
        if job.mode == Mode::Video {
            // FFmpeg 6 still writes an "encoder" stream tag; a blank value suppresses it.
            // Also drop the x264 settings SEI so the bitstream doesn't carry encoder info.
            push_args!(a; "-metadata:s:v:0", "encoder= ", "-bsf:v", "filter_units=remove_types=6");
        }
        if mov_family {
            push_args!(a; "-movflags", "+faststart");
        }
    }

    push_args!(a; "-progress", "pipe:1", "-nostats", job.output.clone());
    a
}

/// The two ffmpeg commands a GIF needs: one to build the palette from the
/// trimmed, cropped and scaled picture, one to encode with it.
///
/// The common one-liner (`split` → `palettegen` and `paletteuse` in a single
/// graph) has to hold every frame in memory until the palette is complete, which
/// on a long clip is gigabytes. Two passes decode twice but keep memory flat,
/// and the palette is built from the whole clip instead of its first second.
pub fn gif_args(job: &Job, palette: &Path) -> (Vec<OsString>, Vec<OsString>) {
    let g = job.gif.unwrap_or_default();
    let mut crop = String::new();
    if let Some((w, h, x, y)) = job.crop {
        crop.push_str(&format!("crop={w}:{h}:{x}:{y},"));
    }
    // fps first: fewer frames means less work and a smaller palette pass.
    let chain = format!("{crop}fps={},scale={}:{}:flags=lanczos,", g.fps, g.width, g.height);
    // A picture has only one frame, so every frame of the clip carries the same
    // colours and the palette is the picture's own. The fps filter is left out
    // of the palette pass for that reason, and not only to save work: given a
    // single input frame it can drop it, and fps=10 then writes no palette at
    // all, which leaves pass 2 with nothing to read.
    let palette_chain = if job.still {
        format!("{crop}scale={}:{}:flags=lanczos,", g.width, g.height)
    } else {
        chain.clone()
    };

    let mut pass1: Vec<OsString> = Vec::new();
    push_args!(pass1; "-hide_banner", "-loglevel", "error", "-y");
    // The palette pass reads the picture once and builds the palette from it.
    // It must not loop: palettegen only writes its frame when the input ends,
    // and a looped still never ends.
    if !job.still {
        push_args!(pass1; "-ss", fmt_secs(job.start));
    }
    push_args!(pass1; "-i", job.input.clone());
    push_args!(pass1; "-t", fmt_secs(job.dur), "-an", "-vf");
    push_args!(pass1; format!("{palette_chain}palettegen=max_colors={}:stats_mode=diff", g.colors));
    push_args!(pass1; "-frames:v", "1", "-progress", "pipe:1", "-nostats", palette.to_path_buf());

    let mut pass2: Vec<OsString> = Vec::new();
    push_args!(pass2; "-hide_banner", "-loglevel", "error", "-y");
    if job.still {
        // This is the pass that needs more than one frame, so the picture is
        // looped here. A still starts at 0; there is nothing to seek to.
        push_args!(pass2; "-loop", "1", "-framerate", "30");
    } else {
        push_args!(pass2; "-ss", fmt_secs(job.start));
    }
    push_args!(pass2; "-i", job.input.clone(), "-i", palette.to_path_buf());
    push_args!(pass2; "-t", fmt_secs(job.dur), "-an", "-lavfi");
    push_args!(pass2; format!("{chain}paletteuse=dither=bayer:bayer_scale=5:diff_mode=rectangle"));
    // -loop 0: an animated GIF that repeats forever.
    push_args!(pass2; "-loop", "0", "-progress", "pipe:1", "-nostats", job.output.clone());
    (pass1, pass2)
}

fn tail(s: &str) -> String {
    let lines: Vec<&str> = s.lines().filter(|l| !l.trim().is_empty()).collect();
    let n = lines.len().saturating_sub(6);
    let t = lines[n..].join("\n");
    if t.is_empty() {
        "ffmpeg failed (no details)".to_string()
    } else {
        t
    }
}

/// Runs one ffmpeg command and reports its `out_time` as a fraction of `dur`.
fn run_ffmpeg(bins: &Bins, args: Vec<OsString>, dur: f64, cancel: &AtomicBool, on_progress: &dyn Fn(f32)) -> Res<()> {
    let mut child = command(&bins.ffmpeg)
        .args(&args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("Failed to start ffmpeg: {e}"))?;

    let mut stderr = child.stderr.take().unwrap();
    let errbuf = Arc::new(Mutex::new(String::new()));
    let eb = errbuf.clone();
    let reader = std::thread::spawn(move || {
        let mut s = String::new();
        let _ = stderr.read_to_string(&mut s);
        *eb.lock().unwrap() = s;
    });

    let stdout = child.stdout.take().unwrap();
    for line in BufReader::new(stdout).lines() {
        let Ok(line) = line else { break };
        if cancel.load(Ordering::Relaxed) {
            break;
        }
        if let Some(v) = line.strip_prefix("out_time_us=").or_else(|| line.strip_prefix("out_time_ms=")) {
            if let Ok(us) = v.trim().parse::<i64>() {
                on_progress((((us as f64) / 1e6) / dur.max(0.001)).clamp(0.0, 1.0) as f32);
            }
        }
    }
    if cancel.load(Ordering::Relaxed) {
        let _ = child.kill();
        let _ = child.wait();
        let _ = reader.join();
        return Err(CANCELLED.to_string());
    }
    let status = child.wait().map_err(|e| e.to_string())?;
    let _ = reader.join();
    if !status.success() {
        let e = errbuf.lock().unwrap().clone();
        return Err(tail(&e));
    }
    on_progress(1.0);
    Ok(())
}

fn run_export(bins: &Bins, job: &Job, cancel: &AtomicBool, on_progress: &dyn Fn(f32)) -> Res<()> {
    match run_ffmpeg(bins, build_args(job), job.dur, cancel, on_progress) {
        Ok(()) => Ok(()),
        Err(e) => {
            // A cancelled or failed encode leaves a half-written file behind.
            let _ = std::fs::remove_file(&job.output);
            Err(e)
        }
    }
}

/// GIF in two passes: the palette takes the first 35 % of the progress bar, the
/// encode the rest.
///
/// The palette is written beside the output as `<name>.gif.palette.png` and
/// removed again: the output folder is the one place we know is writable, and
/// the name makes it obvious what the file is if the program is killed before
/// it can clean up.
fn run_gif(bins: &Bins, job: &Job, cancel: &AtomicBool, on_progress: &dyn Fn(f32)) -> Res<()> {
    let name = job
        .output
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_else(|| "out.gif".to_string());
    let palette = job.output.with_file_name(format!("{name}.palette.png"));
    let (pass1, pass2) = gif_args(job, &palette);

    let result = match run_ffmpeg(bins, pass1, job.dur, cancel, &|f| on_progress(f * 0.35)) {
        Ok(()) => run_ffmpeg(bins, pass2, job.dur, cancel, &|f| on_progress(0.35 + f * 0.65)),
        Err(e) => Err(e),
    };

    let _ = std::fs::remove_file(&palette);
    if result.is_err() {
        let _ = std::fs::remove_file(&job.output);
    }
    result
}

/// Run the export. If a re-encode fails (often audio codec vs container), retry once with AAC audio.
pub fn export(bins: &Bins, job: &Job, cancel: &AtomicBool, on_progress: &dyn Fn(f32)) -> Res<()> {
    if job.mode == Mode::Gif {
        return run_gif(bins, job, cancel, on_progress);
    }
    match run_export(bins, job, cancel, on_progress) {
        Err(e) if e != CANCELLED && job.mode == Mode::Video && !job.audio_aac => {
            let mut j2 = job.clone();
            j2.audio_aac = true;
            run_export(bins, &j2, cancel, on_progress)
        }
        r => r,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicBool;

    fn bins() -> Bins {
        find_bins().expect("ffmpeg/ffprobe needed for tests")
    }

    fn tmp(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join("vc_tests");
        std::fs::create_dir_all(&d).unwrap();
        d.join(name)
    }

    /// 12 s, 640x360 @30fps, keyframe every 2 s, AAC audio, with identifying metadata.
    ///
    /// Built once per test process and shared: tests run in parallel, and two of
    /// them writing the same file at the same time leaves the loser reading a
    /// half-written MP4.
    fn make_video() -> PathBuf {
        static SRC: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();
        SRC.get_or_init(|| {
            let p = tmp("src.mp4");
            let b = bins();
            let st = Command::new(&b.ffmpeg)
                .args(["-v", "error", "-y", "-f", "lavfi", "-i", "testsrc2=size=640x360:rate=30", "-f", "lavfi", "-i", "sine=frequency=440"])
                .args(["-t", "12", "-c:v", "libx264", "-g", "60", "-keyint_min", "60", "-sc_threshold", "0", "-pix_fmt", "yuv420p", "-c:a", "aac"])
                .args(["-metadata", "title=SecretTitle", "-metadata", "comment=SecretComment", "-metadata", "location=+12.3456+065.4321/"])
                .args(["-metadata:s:v:0", "title=StreamSecret", "-metadata:s:v:0", "creation_time=2019-03-04T05:06:07Z"])
                .args(["-movflags", "+use_metadata_tags"])
                .arg(&p)
                .status()
                .unwrap();
            assert!(st.success());
            p
        })
        .clone()
    }

    /// One 640x360 picture, and one whose width and height are odd, because
    /// x264 in yuv420p refuses an odd size and photos are not required to be
    /// even.
    ///
    /// testsrc2 rounds an odd size down, so the odd picture is drawn a pixel
    /// larger and scaled back to the size the test looks for.
    fn make_still(odd: bool) -> PathBuf {
        let name = if odd { "still_odd.png" } else { "still.png" };
        let p = tmp(name);
        let (draw, out) = if odd { ("642x362", "641:361") } else { ("640x360", "640:360") };
        let b = bins();
        let st = Command::new(&b.ffmpeg)
            .args(["-v", "error", "-y", "-f", "lavfi", "-i"])
            .arg(format!("testsrc2=size={draw}:rate=30"))
            .args(["-vf"])
            .arg(format!("scale={out}"))
            .args(["-frames:v", "1"])
            .arg(&p)
            .status()
            .unwrap();
        assert!(st.success());
        p
    }

    fn dump(b: &Bins, p: &Path) -> String {
        let o = Command::new(&b.ffprobe)
            .args(["-v", "error", "-show_format", "-show_streams", "-of", "default"])
            .arg(p)
            .output()
            .unwrap();
        String::from_utf8_lossy(&o.stdout).to_string()
    }

    fn joined(args: &[OsString]) -> String {
        args.iter().map(|a| a.to_string_lossy().to_string()).collect::<Vec<_>>().join(" ")
    }

    fn job(input: &Path, out: &Path, mode: Mode, start: f64, dur: f64, crop: Option<(u32, u32, u32, u32)>, keep: bool) -> Job {
        Job {
            input: input.to_path_buf(),
            output: out.to_path_buf(),
            mode,
            start,
            dur,
            crop,
            still: false,
            keep_metadata: keep,
            crf: 23,
            audio_aac: false,
            keep_audio: true,
            gif: None,
            audio_kbps: None,
            volume: None,
        }
    }

    /// The scratch palette a GIF export leaves beside its output, if cleanup failed.
    fn palette_for(out: &Path) -> PathBuf {
        let name = out.file_name().unwrap().to_string_lossy();
        out.with_file_name(format!("{name}.palette.png"))
    }

    #[test]
    fn gif_export_has_the_asked_size_rate_and_no_audio() {
        let b = bins();
        let src = make_video();
        let out = tmp("clip.gif");
        let _ = std::fs::remove_file(&out);
        let c = AtomicBool::new(false);
        let mut j = job(&src, &out, Mode::Gif, 3.0, 2.0, Some((400, 300, 100, 50)), true);
        j.gif = Some(GifOpts { fps: 12, width: 320, height: 180, colors: 128 });

        let seen = Mutex::new((0.0f32, 0u32));
        export(&b, &j, &c, &|p| {
            let mut s = seen.lock().unwrap();
            s.0 = p;
            s.1 += 1;
        })
        .unwrap();
        let (last, calls) = *seen.lock().unwrap();
        assert_eq!(last, 1.0);
        assert!(calls > 1, "progress was reported {calls} time(s)");

        let info = probe(&b, &out).unwrap();
        assert_eq!(info.v_codec, "gif");
        assert_eq!((info.width, info.height), (320, 180));
        assert!(info.a_codec.is_none(), "a GIF has no audio: {:?}", info.a_codec);
        assert!((info.duration - 2.0).abs() < 0.2, "duration {}", info.duration);
        assert!((info.fps - 12.0).abs() < 0.6, "fps {}", info.fps);
        assert!(std::fs::metadata(&out).unwrap().len() > 1000, "the GIF is suspiciously small");
        assert!(!palette_for(&out).exists(), "the palette scratch file was left behind");
    }

    #[test]
    fn cancelled_gif_leaves_nothing_behind() {
        let b = bins();
        let src = make_video();
        let out = tmp("cancelled.gif");
        let _ = std::fs::remove_file(&out);
        let mut j = job(&src, &out, Mode::Gif, 0.0, 10.0, None, true);
        j.gif = Some(GifOpts { fps: 24, width: 640, height: 360, colors: 256 });

        let c = AtomicBool::new(true);
        assert_eq!(export(&b, &j, &c, &|_| {}).unwrap_err(), CANCELLED);
        assert!(!out.exists(), "a cancelled GIF left a partial file behind");
        assert!(!palette_for(&out).exists(), "a cancelled GIF left its palette behind");
    }

    #[test]
    fn probe_frame_keyframes() {
        let b = bins();
        let src = make_video();
        let info = probe(&b, &src).unwrap();
        assert_eq!((info.width, info.height), (640, 360));
        assert!((info.duration - 12.0).abs() < 0.2, "{}", info.duration);
        assert_eq!(info.v_codec, "h264");
        assert_eq!(info.a_codec.as_deref(), Some("aac"));
        let (pw, ph) = preview_size(info.width, info.height);
        let (w, h, data) = grab_frame(&b, &src, 3.0, false, pw, ph).unwrap();
        assert_eq!((w, h), (640, 360));
        assert_eq!(data.len(), 640 * 360 * 4);
        assert!(data.iter().any(|&x| x != 0));
        let kf = keyframes(&b, &src).unwrap();
        assert!(kf.len() >= 6 && kf[0].abs() < 0.01 && (kf[1] - 2.0).abs() < 0.05, "{kf:?}");
    }

    #[test]
    fn a_picture_opens_as_half_a_second_and_has_a_frame_anywhere() {
        let b = bins();
        let src = make_still(false);
        let info = probe(&b, &src).unwrap();
        assert!(info.still, "a PNG is a picture, not a 25 fps movie");
        assert_eq!(info.duration, STILL_SECONDS);
        assert_eq!((info.width, info.height), (640, 360));
        assert!(info.a_codec.is_none());

        // Looped, the one frame is at every position on the timeline.
        let (w, h, data) = grab_frame(&b, &src, 0.3, true, 64, 36).unwrap();
        assert_eq!((w, h), (64, 36));
        assert_eq!(data.len(), 64 * 36 * 4);
    }

    #[test]
    fn a_picture_is_written_as_a_half_second_video() {
        let b = bins();
        let src = make_still(false);
        let out = tmp("still.mp4");
        let _ = std::fs::remove_file(&out);
        let mut j = job(&src, &out, Mode::Video, 0.0, STILL_SECONDS, None, true);
        j.still = true;
        export(&b, &j, &AtomicBool::new(false), &|_| {}).unwrap();

        let d = dump(&b, &out);
        assert!(d.contains("duration=0.5"), "{d}");
        assert!(d.contains("width=640") && d.contains("height=360"), "{d}");
    }

    #[test]
    fn an_odd_sized_picture_is_padded_to_even_for_x264() {
        let b = bins();
        let src = make_still(true);
        let info = probe(&b, &src).unwrap();
        assert_eq!((info.width, info.height), (641, 361));

        let out = tmp("still_odd.mp4");
        let _ = std::fs::remove_file(&out);
        let mut j = job(&src, &out, Mode::Video, 0.0, STILL_SECONDS, None, true);
        j.still = true;
        export(&b, &j, &AtomicBool::new(false), &|_| {}).unwrap();

        let d = dump(&b, &out);
        assert!(d.contains("width=640") && d.contains("height=360"), "one pixel is dropped, not added: {d}");
    }

    /// The palette pass must read the picture once and the encode pass must
    /// loop it. Looping the palette pass hangs: palettegen waits for an input
    /// that never ends.
    #[test]
    fn a_picture_becomes_a_gif() {
        let b = bins();
        let src = make_still(false);
        let out = tmp("still.gif");
        let _ = std::fs::remove_file(&out);
        let mut j = job(&src, &out, Mode::Gif, 0.0, STILL_SECONDS, None, true);
        j.still = true;
        j.gif = Some(GifOpts { fps: 10, width: 160, height: 90, colors: 32 });
        export(&b, &j, &AtomicBool::new(false), &|_| {}).unwrap();

        let d = dump(&b, &out);
        assert!(d.contains("width=160") && d.contains("height=90"), "{d}");
        assert!(std::fs::metadata(&out).unwrap().len() > 200, "the GIF is suspiciously small");
        assert!(!palette_for(&out).exists(), "the palette scratch file was left behind");
    }

    /// Playback has to run at the video's speed from its first frame, not race
    /// through the head to catch up with a slow seek.
    #[test]
    fn playback_starts_at_the_video_rate() {
        let b = bins();
        let src = make_video(); // 30 fps
        let mut p = Player::start(&b, &src, 0.0, 6.0, 640, 360, 30.0, None, Arc::new(|| {})).unwrap();

        let n = 30; // one second of video
        let start = std::time::Instant::now();
        let mut seen = 0;
        while seen < n && start.elapsed() < std::time::Duration::from_secs(20) {
            if p.take_frame().is_some() {
                seen += 1;
            }
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
        let took = start.elapsed().as_secs_f64();
        p.stop();

        assert!(seen >= n, "only {seen} frames arrived");
        assert!(
            took > 0.75,
            "{n} frames of a 30 fps clip arrived in {took:.2} s - the head is being flushed at speed"
        );
        assert!(took < 3.0, "{n} frames took {took:.2} s - playback is too slow");
    }

    #[test]
    fn player_delivers_frames() {
        let b = bins();
        let src = make_video();
        let mut p = Player::start(&b, &src, 2.0, 4.0, 640, 360, 30.0, None, Arc::new(|| {})).unwrap();

        let wait = std::time::Duration::from_secs(15);
        let mut first = None;
        let end = std::time::Instant::now() + wait;
        while first.is_none() && std::time::Instant::now() < end {
            if let Some(f) = p.take_frame() {
                first = Some(f);
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        let (w, h, data) = first.expect("no frame arrived from the player");
        assert_eq!((w, h), (640, 360));
        assert_eq!(data.len(), w * h * 4);
        assert!(data.iter().any(|&x| x != 0), "the frame is entirely black");

        // A second frame shows the stream keeps running past the first one.
        let mut second = false;
        let end = std::time::Instant::now() + wait;
        while !second && std::time::Instant::now() < end {
            if p.take_frame().is_some() {
                second = true;
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        assert!(second, "playback stopped after a single frame");
        p.stop();
    }

    /// Playing a cropped clip has to show the crop and nothing else, at the
    /// crop's own size rather than a window onto the whole frame.
    #[test]
    fn player_shows_only_the_crop() {
        let b = bins();
        let src = make_video();
        let crop = Some((320, 180, 100u32, 50u32));
        let mut p = Player::start(&b, &src, 1.0, 2.0, 640, 360, 30.0, crop, Arc::new(|| {})).unwrap();

        let end = std::time::Instant::now() + std::time::Duration::from_secs(15);
        let mut first = None;
        while first.is_none() && std::time::Instant::now() < end {
            if let Some(f) = p.take_frame() {
                first = Some(f);
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        let (w, h, data) = first.expect("no frame arrived from the cropped player");
        p.stop();
        assert_eq!((w, h), (320, 180), "the player did not cut out the crop");
        assert_eq!(data.len(), w * h * 4);
        assert!(data.iter().any(|&x| x != 0), "the cropped frame is entirely black");
    }

    #[test]
    fn a_cut_is_exactly_the_range_that_was_asked_for() {
        let b = bins();
        let src = make_video();
        let out = tmp("cut.mp4");
        let c = AtomicBool::new(false);
        // 4.0 to 9.0 on a file whose keyframes sit every 2 s: the start is
        // nowhere near one, and the cut must still be exactly five seconds.
        export(&b, &job(&src, &out, Mode::Video, 4.0, 5.0, None, true), &c, &|_| {}).unwrap();
        let info = probe(&b, &out).unwrap();
        assert!((info.duration - 5.0).abs() < 0.15, "dur {}", info.duration);
        assert_eq!(info.v_codec, "h264");
        assert_eq!((info.width, info.height), (640, 360));
        let d = dump(&b, &out);
        assert!(d.contains("SecretTitle"), "metadata should be kept:\n{d}");
    }

    #[test]
    fn metadata_off_strips_tags() {
        let b = bins();
        let src = make_video();
        let c = AtomicBool::new(false);
        for (name, mode, crop) in [
            ("strip_copy.mp4", Mode::Remux, None),
            ("strip_crop.mp4", Mode::Video, Some((320u32, 180u32, 10u32, 10u32))),
            ("strip_copy.mkv", Mode::Remux, None),
        ] {
            let out = tmp(name);
            export(&b, &job(&src, &out, mode, 0.0, 12.0, crop, false), &c, &|_| {}).unwrap();
            let d = dump(&b, &out);
            let tags: String = d.lines().filter(|l| l.to_ascii_lowercase().starts_with("tag:")).collect::<Vec<_>>().join("\n");
            for needle in ["secrettitle", "secretcomment", "12.3456", "streamsecret", "2019-03-04", "lavf5", "lavf6", "lavf7", "lavc", "libx264"] {
                assert!(!tags.to_ascii_lowercase().contains(needle), "{name}: found {needle} in tags:\n{tags}");
            }
            if mode == Mode::Video {
                let bytes = std::fs::read(&out).unwrap();
                assert!(!bytes.windows(11).any(|w| w == b"x264 - core"), "{name}: x264 SEI still present");
            }
        }
    }

    #[test]
    fn crop_reencodes_to_exact_size_and_keeps_audio() {
        let b = bins();
        let src = make_video();
        let out = tmp("crop.mp4");
        let c = AtomicBool::new(false);
        export(&b, &job(&src, &out, Mode::Video, 1.0, 4.0, Some((320, 180, 100, 50)), true), &c, &|_| {}).unwrap();
        let info = probe(&b, &out).unwrap();
        assert_eq!((info.width, info.height), (320, 180));
        assert!((info.duration - 4.0).abs() < 0.2, "dur {}", info.duration);
        assert_eq!(info.a_codec.as_deref(), Some("aac"));
    }

    /// A cut into Matroska must start both streams at zero.
    ///
    /// When the audio is stream-copied, ffmpeg keeps the input timestamps on
    /// the re-encoded video: the picture starts where the cut began while the
    /// sound starts at zero, and the two are a trim-length apart. The app
    /// therefore re-encodes the audio for MKV, and this is the test that keeps
    /// that decision honest.
    #[test]
    fn an_mkv_cut_keeps_picture_and_sound_together() {
        let b = bins();
        let src = make_video(); // h264 + aac, mp4
        let out = tmp("together.mkv");
        let mut j = job(&src, &out, Mode::Video, 1.0, 2.0, None, true);
        j.audio_aac = true;
        let c = AtomicBool::new(false);
        export(&b, &j, &c, &|_| {}).unwrap();

        let o = Command::new(&b.ffprobe)
            .args(["-v", "error", "-show_entries", "stream=codec_type,start_time", "-of", "csv=p=0"])
            .arg(&out)
            .output()
            .unwrap();
        let text = String::from_utf8_lossy(&o.stdout).to_string();
        let starts: Vec<f64> = text
            .lines()
            .filter_map(|l| l.split(',').nth(1))
            .filter_map(|s| s.parse::<f64>().ok())
            .collect();
        assert_eq!(starts.len(), 2, "{text}");
        for s in &starts {
            assert!(s.abs() < 0.05, "a stream starts at {s} s, not at the cut: {text}");
        }
        let info = probe(&b, &out).unwrap();
        assert!((info.duration - 2.0).abs() < 0.2, "dur {}", info.duration);
    }

    #[test]
    fn dropping_the_audio_writes_a_silent_file() {
        let b = bins();
        let src = make_video(); // has an AAC track
        let c = AtomicBool::new(false);

        // A cut without the sound.
        let cut = tmp("silent_cut.mp4");
        let mut j = job(&src, &cut, Mode::Video, 1.0, 2.0, None, true);
        j.keep_audio = false;
        export(&b, &j, &c, &|_| {}).unwrap();
        let info = probe(&b, &cut).unwrap();
        assert!(info.a_codec.is_none(), "the cut still has audio: {:?}", info.a_codec);
        assert!((info.duration - 2.0).abs() < 0.2, "dur {}", info.duration);

        // And a metadata-only remux without it, where the picture is copied.
        let remux = tmp("silent_remux.mkv");
        let mut j = job(&src, &remux, Mode::Remux, 0.0, 12.0, None, true);
        j.keep_audio = false;
        export(&b, &j, &c, &|_| {}).unwrap();
        let info = probe(&b, &remux).unwrap();
        assert!(info.a_codec.is_none(), "the remux still has audio: {:?}", info.a_codec);
        assert_eq!(info.v_codec, "h264", "the picture should have been copied, not re-encoded");
    }

    #[test]
    fn audio_ext_follows_the_codec() {
        assert_eq!(audio_ext("aac"), "m4a");
        assert_eq!(audio_ext("alac"), "m4a");
        assert_eq!(audio_ext("mp3"), "mp3");
        assert_eq!(audio_ext("opus"), "opus");
        assert_eq!(audio_ext("vorbis"), "ogg");
        assert_eq!(audio_ext("flac"), "flac");
        assert_eq!(audio_ext("ac3"), "ac3");
        assert_eq!(audio_ext("pcm_s16le"), "wav");
        // Nothing else has a container of its own, and Matroska audio takes it.
        assert_eq!(audio_ext("dts"), "mka");
        assert_eq!(audio_ext("wmav2"), "mka");
    }

    /// "Extract audio, same as source" must really copy: the packets in the
    /// file are the source's own, which a hash of the stream proves. A
    /// re-encode would look identical in a codec listing.
    #[test]
    fn extracted_audio_is_a_copy_of_the_source() {
        let b = bins();
        let src = make_video();
        let out = tmp("sound.m4a");
        let c = AtomicBool::new(false);
        export(&b, &job(&src, &out, Mode::Audio, 0.0, 12.0, None, true), &c, &|_| {}).unwrap();

        let d = dump(&b, &out);
        assert!(d.contains("codec_name=aac"), "{d}");
        assert!(d.contains("codec_type=audio"), "{d}");
        assert!(!d.contains("codec_type=video"), "an audio export still has a picture:\n{d}");

        let hash = |p: &Path| {
            let o = Command::new(&b.ffmpeg)
                .args(["-v", "error", "-i"])
                .arg(p)
                .args(["-map", "0:a:0", "-c", "copy", "-f", "md5", "-"])
                .output()
                .unwrap();
            String::from_utf8_lossy(&o.stdout).trim().to_string()
        };
        assert_eq!(hash(&src), hash(&out), "the sound was re-encoded, not copied");
    }

    /// A codec with a container of its own goes into that container, not into
    /// Matroska by default: FLAC becomes .flac, and it is still a copy.
    #[test]
    fn flac_audio_goes_into_a_flac_file() {
        let b = bins();
        let src = tmp("src_flac.mkv");
        let st = Command::new(&b.ffmpeg)
            .args(["-v", "error", "-y", "-f", "lavfi", "-i", "testsrc2=size=320x180:rate=30"])
            .args(["-f", "lavfi", "-i", "sine=frequency=440"])
            .args(["-t", "3", "-c:v", "libx264", "-c:a", "flac"])
            .arg(&src)
            .status()
            .unwrap();
        assert!(st.success());
        let info = probe(&b, &src).unwrap();
        assert_eq!(info.a_codec.as_deref(), Some("flac"));
        assert_eq!(audio_ext("flac"), "flac");

        let out = tmp("sound.flac");
        let c = AtomicBool::new(false);
        export(&b, &job(&src, &out, Mode::Audio, 0.0, 3.0, None, true), &c, &|_| {}).unwrap();
        let d = dump(&b, &out);
        assert!(d.contains("codec_name=flac"), "{d}");
        assert!(!d.contains("codec_type=video"), "{d}");
    }

    /// MP3 is the one audio export that re-encodes, and the quality step is
    /// its bitrate: the same cut at 320k and 128k must not come out the same
    /// size.
    #[test]
    fn mp3_export_re_encodes_at_the_chosen_bitrate() {
        let b = bins();
        let src = make_video();
        let c = AtomicBool::new(false);
        let mut sizes = Vec::new();
        for (name, kbps) in [("sound_320.mp3", 320u32), ("sound_128.mp3", 128u32)] {
            let out = tmp(name);
            let mut j = job(&src, &out, Mode::Audio, 1.0, 3.0, None, true);
            j.audio_kbps = Some(kbps);
            export(&b, &j, &c, &|_| {}).unwrap();

            let d = dump(&b, &out);
            assert!(d.contains("codec_name=mp3"), "{d}");
            assert!(!d.contains("codec_type=video"), "{d}");
            let o = Command::new(&b.ffprobe)
                .args(["-v", "error", "-show_entries", "format=duration", "-of", "csv=p=0"])
                .arg(&out)
                .output()
                .unwrap();
            let dur: f64 = String::from_utf8_lossy(&o.stdout).trim().parse().unwrap();
            assert!((dur - 3.0).abs() < 0.2, "{name}: dur {dur}");
            sizes.push(std::fs::metadata(&out).unwrap().len());
        }
        assert!(sizes[0] > sizes[1] * 2, "320k and 128k came out {} and {} bytes", sizes[0], sizes[1]);
    }

    /// A volume cannot be applied to a copied stream, so asking for one moves
    /// the sound to an encoder and leaves the picture alone. The container an
    /// audio export names is what picks that encoder.
    #[test]
    fn a_volume_forces_the_audio_to_be_encoded() {
        let src = Path::new("in.mp4");

        let mut j = job(src, Path::new("out.mp4"), Mode::Remux, 0.0, 5.0, None, true);
        j.volume = Some(0.5);
        let a = joined(&build_args(&j));
        assert!(a.contains("-c copy"), "the picture should still be copied: {a}");
        assert!(a.contains("-c:a aac"), "{a}");
        assert!(a.contains("-af volume=0.5"), "{a}");
        assert!(a.contains("-b:a 192k"), "{a}");

        // FLAC is lossless, so there is no bitrate to ask for.
        let mut j = job(src, Path::new("sound.flac"), Mode::Audio, 0.0, 5.0, None, true);
        j.volume = Some(1.5);
        let a = joined(&build_args(&j));
        assert!(a.contains("-c:a flac"), "{a}");
        assert!(a.contains("-af volume=1.5"), "{a}");
        assert!(!a.contains("-b:a"), "FLAC has no bitrate: {a}");

        // MP3 keeps the quality step's bitrate.
        let mut j = job(src, Path::new("sound.mp3"), Mode::Audio, 0.0, 5.0, None, true);
        j.volume = Some(2.0);
        j.audio_kbps = Some(128);
        let a = joined(&build_args(&j));
        assert!(a.contains("-c:a libmp3lame"), "{a}");
        assert!(a.contains("-af volume=2"), "{a}");
        assert!(a.contains("-b:a 128k"), "{a}");
    }

    #[test]
    fn audio_export_encoder_follows_the_container() {
        assert_eq!(audio_encoder("m4a"), "aac");
        assert_eq!(audio_encoder("mka"), "aac");
        assert_eq!(audio_encoder("mp3"), "libmp3lame");
        assert_eq!(audio_encoder("opus"), "libopus");
        assert_eq!(audio_encoder("ogg"), "libvorbis");
        assert_eq!(audio_encoder("flac"), "flac");
        assert_eq!(audio_encoder("wav"), "pcm_s16le");
        assert_eq!(audio_encoder("ac3"), "ac3");
        assert_eq!(audio_encoder("eac3"), "eac3");
        assert!(encoder_takes_bitrate("aac"));
        assert!(encoder_takes_bitrate("libopus"));
        assert!(!encoder_takes_bitrate("flac"));
        assert!(!encoder_takes_bitrate("pcm_s16le"));
        // No exponent and no trailing zeros in what ffmpeg is handed.
        assert_eq!(gain_text(1.0), "1");
        assert_eq!(gain_text(0.5), "0.5");
        assert_eq!(gain_text(1.37), "1.37");
        assert_eq!(gain_text(0.0), "0");
        assert_eq!(gain_text(2.0), "2");
    }

    /// The volume is really in the file, not only in the arguments: the same
    /// tone exported at half and at double comes back about 12 dB apart.
    #[test]
    fn volume_scales_the_sound_in_the_export() {
        let b = bins();
        let src = tmp("quiet_tone.m4a");
        let st = Command::new(&b.ffmpeg)
            .args(["-v", "error", "-y", "-f", "lavfi", "-i", "aevalsrc=0.1*sin(2*PI*440*t):s=48000:d=2"])
            .args(["-c:a", "aac"])
            .arg(&src)
            .status()
            .unwrap();
        assert!(st.success());

        let c = AtomicBool::new(false);
        let mean = |name: &str, gain: f64| {
            let out = tmp(name);
            let mut j = job(&src, &out, Mode::Audio, 0.0, 2.0, None, true);
            j.volume = Some(gain);
            export(&b, &j, &c, &|_| {}).unwrap();
            let d = dump(&b, &out);
            assert!(d.contains("codec_name=aac"), "{d}");

            let o = Command::new(&b.ffmpeg)
                .args(["-v", "info", "-i"])
                .arg(&out)
                .args(["-af", "volumedetect", "-f", "null", "-"])
                .output()
                .unwrap();
            let text = String::from_utf8_lossy(&o.stderr).to_string();
            let line = text
                .lines()
                .find(|l| l.contains("mean_volume"))
                .unwrap_or_else(|| panic!("volumedetect said nothing useful:\n{text}"));
            line.split("mean_volume:")
                .nth(1)
                .unwrap()
                .trim()
                .trim_end_matches(" dB")
                .parse::<f64>()
                .unwrap()
        };

        let quiet = mean("vol_half.m4a", 0.5);
        let loud = mean("vol_double.m4a", 2.0);
        assert!(
            (loud - quiet - 12.04).abs() < 1.5,
            "half to double moved the mean by {:.2} dB ({quiet:.2} -> {loud:.2})",
            loud - quiet
        );
    }

    #[test]
    fn cancel_removes_partial_output() {
        let b = bins();
        let src = make_video();
        let out = tmp("cancel.mp4");
        let c = AtomicBool::new(true);
        let r = export(&b, &job(&src, &out, Mode::Video, 0.0, 12.0, Some((320, 180, 0, 0)), true), &c, &|_| {});
        assert_eq!(r.unwrap_err(), CANCELLED);
        assert!(!out.exists());
    }

    #[test]
    fn progress_reaches_one() {
        let b = bins();
        let src = make_video();
        let out = tmp("prog.mp4");
        let c = AtomicBool::new(false);
        let last = Mutex::new(0.0f32);
        export(&b, &job(&src, &out, Mode::Video, 0.0, 12.0, Some((320, 180, 0, 0)), true), &c, &|p| *last.lock().unwrap() = p).unwrap();
        assert!(*last.lock().unwrap() > 0.99);
    }

    #[test]
    fn copy_compat_rules() {
        let mut i = VideoInfo {
            path: PathBuf::from("a.avi"),
            width: 10,
            height: 10,
            duration: 1.0,
            fps: 30.0,
            v_codec: "msmpeg4v3".into(),
            a_codec: Some("mp3".into()),
            ext: "avi".into(),
            still: false,
        };
        assert!(copy_compat(&i, "mp4").is_some());
        assert!(copy_compat(&i, "mkv").is_none());
        i.v_codec = "h264".into();
        assert!(copy_compat(&i, "mp4").is_none());

        // AV1 with Opus is the pair that made a file look uncopyable: the video
        // is fine as it is, and the audio is converted to AAC, so nothing here
        // should stop the save.
        i.v_codec = "av1".into();
        i.a_codec = Some("opus".into());
        assert!(copy_compat(&i, "mp4").is_none(), "av1/opus into mp4 is handled");
        assert!(audio_needs_aac(&i, "mp4"), "and that is what handles it");
        assert!(!audio_needs_aac(&i, "mkv"), "MKV keeps Opus as it is");

        // Audio nothing can rescue still has to be refused.
        i.a_codec = Some("wmav2".into());
        assert!(copy_compat(&i, "mp4").is_some());
    }
}
