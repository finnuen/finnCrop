//! FFmpeg / ffprobe integration. No GUI types in here.

use crate::music::MusicBed;
use std::ffi::OsString;
use std::io::{BufRead, BufReader, Read};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

pub type Res<T> = Result<T, String>;
pub const CANCELLED: &str = "Cancelled";

/// Pushes a run of arguments onto a vector as `OsString`s in one line.
macro_rules! push_args {
    ($v:ident; $($x:expr),* $(,)?) => { $( $v.push(OsString::from($x)); )* };
}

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

/// The hardware HEVC encoder that answered on this machine, if any.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct HwEncoder {
    pub name: &'static str,
    kind: HwKind,
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum HwKind {
    Nvenc,
    Qsv,
    Amf,
    Mf,
}

/// Tries each vendor's HEVC encoder once with a single tiny frame and keeps the
/// first that works - NVIDIA, then Intel, then AMD, then the generic Windows
/// one. Found once per run and never changes.
pub fn hw_encoder(bins: &Bins) -> Option<HwEncoder> {
    static FOUND: OnceLock<Option<HwEncoder>> = OnceLock::new();
    *FOUND.get_or_init(|| {
        for (name, kind) in [
            ("hevc_nvenc", HwKind::Nvenc),
            ("hevc_qsv", HwKind::Qsv),
            ("hevc_amf", HwKind::Amf),
            ("hevc_mf", HwKind::Mf),
        ] {
            let ok = command(&bins.ffmpeg)
                // Big enough for every vendor's encoder: HEVC wants at least a
                // couple of hundred pixels a side on some of them.
                .args(["-v", "error", "-f", "lavfi", "-i", "color=c=black:s=256x256:d=0.1"])
                .args(["-frames:v", "1", "-c:v", name, "-f", "null", "-"])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .map(|s| s.success())
                .unwrap_or(false);
            if ok {
                return Some(HwEncoder { name, kind });
            }
        }
        None
    })
}

impl HwEncoder {
    /// The encoder arguments for one quality step, in place of x264's
    /// `-c:v libx264 -crf N -preset fast`. Every vendor names its quality
    /// differently, and the numbers are not comparable between them.
    pub fn video_args(self, crf: u32) -> Vec<String> {
        let q = crf.to_string();
        match self.kind {
            HwKind::Nvenc => vec![
                "-c:v".into(),
                self.name.into(),
                "-preset".into(),
                "p5".into(),
                "-rc".into(),
                "vbr".into(),
                "-cq".into(),
                q,
                "-b:v".into(),
                "0".into(),
            ],
            HwKind::Qsv => vec!["-c:v".into(), self.name.into(), "-global_quality".into(), q],
            HwKind::Amf => vec![
                "-c:v".into(),
                self.name.into(),
                "-quality".into(),
                "quality".into(),
                "-rc".into(),
                "cqp".into(),
                "-qp_i".into(),
                q.clone(),
                "-qp_p".into(),
                q,
            ],
            HwKind::Mf => {
                vec!["-c:v".into(), self.name.into(), "-rate_control".into(), "quality".into()]
            }
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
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

impl VideoInfo {
    /// True when the file has a picture - a video or a picture file. False
    /// for a sound file opened on its own, which has zero size.
    pub fn has_video(&self) -> bool {
        self.width > 0 && self.height > 0
    }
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
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| e.to_ascii_lowercase())
        .filter(|e| !e.is_empty())
        .unwrap_or_else(|| "mkv".to_string());
    let a_codec = streams
        .iter()
        .find(|s| s["codec_type"] == "audio")
        .and_then(|s| s["codec_name"].as_str())
        .map(|s| s.to_string());
    let Some(vs) = streams
        .iter()
        .find(|s| s["codec_type"] == "video" && s["disposition"]["attached_pic"].as_i64().unwrap_or(0) == 0)
    else {
        // A sound file opened on its own: there is no picture to crop, but the
        // timeline, the trim, playback and the audio exports all mean the same
        // thing. Size zero says "no picture" to the rest of the program.
        let a_codec = a_codec.ok_or("This file has neither a picture nor a sound")?;
        let duration = parse_f64(&v["format"]["duration"])
            .filter(|d| *d > 0.0)
            .ok_or("Could not determine the length of this sound")?;
        return Ok(VideoInfo {
            path: path.to_path_buf(),
            width: 0,
            height: 0,
            duration,
            fps: 0.0,
            v_codec: String::new(),
            a_codec: Some(a_codec),
            ext,
            still: false,
        });
    };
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
    if width == 0 || height == 0 {
        // The stream is there but its size is not readable from the header
        // alone (an animated WebP, for one). One decoded frame knows it - and
        // without a size the picture would be taken for a sound.
        if let Some((w, h)) = decoded_size(bins, path) {
            width = w;
            height = h;
        }
    }

    let duration = parse_f64(&vs["duration"])
        .filter(|d| *d > 0.0)
        .or_else(|| parse_f64(&v["format"]["duration"]))
        .filter(|d| *d > 0.0);
    // A picture has no duration of its own, and a one-frame GIF has almost
    // none. Both are opened as a still: half a second of the picture, with no
    // sound. Any other file with no duration is left to fail with a message,
    // which is what a damaged video deserves.
    let still = match duration {
        None => IMAGE_EXTS.contains(&ext.as_str()),
        // Some picture demuxers still report one frame's worth - a JPEG says
        // 0.04 s - so an image extension with a blink of a duration is a
        // picture all the same, while an animated GIF runs for seconds and a
        // two-frame one is already past this.
        Some(d) => IMAGE_EXTS.contains(&ext.as_str()) && d <= 0.05,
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

    Ok(VideoInfo { path: path.to_path_buf(), width, height, duration, fps, v_codec, a_codec, ext, still })
}

/// The duration and codec of an audio file - or of a video's first sound
/// track - for the music bed. A file with no sound at all is refused.
pub fn probe_audio(bins: &Bins, path: &Path) -> Res<crate::music::MusicTrack> {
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
    let a = streams
        .iter()
        .find(|s| s["codec_type"] == "audio")
        .ok_or("This file has no sound")?;
    let duration = parse_f64(&a["duration"])
        .filter(|d| *d > 0.0)
        .or_else(|| parse_f64(&v["format"]["duration"]))
        .filter(|d| *d > 0.0)
        .ok_or("Could not determine the length of this sound")?;
    Ok(crate::music::MusicTrack {
        path: path.to_path_buf(),
        duration,
        codec: a["codec_name"].as_str().unwrap_or("unknown").to_string(),
        volume: 100.0,
    })
}

/// Whether a picture can actually be decoded: ffprobe can read a file's header
/// while ffmpeg has no whole frame to produce from it, and such a file would
/// break the timing later without saying why. One frame is decoded into
/// nothing, which is fast.
pub fn can_decode_picture(bins: &Bins, path: &Path) -> bool {
    command(&bins.ffmpeg)
        .args(["-v", "error", "-i"])
        .arg(path)
        .args(["-frames:v", "1", "-f", "null", "-"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

/// The picture's size, read from one decoded frame. Some streams do not carry
/// it where ffprobe can see it without a decoder (an animated WebP, for one),
/// so the frame is written as a PNG and its header read: 8 bytes of signature,
/// then IHDR with the width and height.
fn decoded_size(bins: &Bins, path: &Path) -> Option<(u32, u32)> {
    let out = command(&bins.ffmpeg)
        .args(["-v", "error", "-i"])
        .arg(path)
        .args(["-frames:v", "1", "-c:v", "png", "-f", "image2pipe", "-"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    let b = out.stdout;
    if b.len() < 24 || &b[12..16] != b"IHDR" {
        return None;
    }
    let w = u32::from_be_bytes([b[16], b[17], b[18], b[19]]);
    let h = u32::from_be_bytes([b[20], b[21], b[22], b[23]]);
    if w == 0 || h == 0 {
        None
    } else {
        Some((w, h))
    }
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
/// `still` reads the picture once with no seek: every moment of it is the
/// same frame.

/// Input options for a single picture: the image2 demuxer takes a frame rate,
/// and the GIF and WebP ones are movie containers of their own that reject it.
/// The frame is read once - the graph repeats it with [`STILL_LOOP`], which is
/// far cheaper than decoding a large picture again for every frame it is shown
/// for.
fn still_input_args(path: &Path) -> Vec<OsString> {
    let ext = path.extension().and_then(|e| e.to_str()).unwrap_or("").to_ascii_lowercase();
    if matches!(ext.as_str(), "gif" | "webp") {
        Vec::new()
    } else {
        vec![OsString::from("-framerate"), OsString::from("30")]
    }
}

/// Repeats one decoded picture for as long as the graph asks for it.
const STILL_LOOP: &str = "loop=loop=-1:size=1:start=0";

pub fn grab_frame(bins: &Bins, path: &Path, t: f64, still: bool, pw: usize, ph: usize) -> Res<(usize, usize, Vec<u8>)> {
    grab_frame_with(bins, path, t, still, pw, ph, &format!("scale={pw}:{ph}"))
}

/// One frame of a part of a merged video, fitted into the canvas the way the
/// export fits it: the same aspect is scaled into `pw`x`ph`, and a different
/// one is letterboxed with black bars instead of being stretched.
pub fn grab_frame_fitted(bins: &Bins, path: &Path, t: f64, still: bool, pw: usize, ph: usize) -> Res<(usize, usize, Vec<u8>)> {
    let vf = format!(
        "scale={pw}:{ph}:force_original_aspect_ratio=decrease,pad={pw}:{ph}:(ow-iw)/2:(oh-ih)/2:color=black"
    );
    grab_frame_with(bins, path, t, still, pw, ph, &vf)
}

fn grab_frame_with(bins: &Bins, path: &Path, t: f64, still: bool, pw: usize, ph: usize, vf: &str) -> Res<(usize, usize, Vec<u8>)> {
    let need = pw * ph * 4;
    let run = |decoder: Option<&str>| -> Res<Vec<u8>> {
        let mut cmd = command(&bins.ffmpeg);
        cmd.args(["-v", "error"]);
        if let Some(d) = decoder {
            cmd.args(["-c:v", d]);
        }
        if still {
            // Any moment of a picture is the same frame: no seek, one frame.
            cmd.args(still_input_args(path));
        } else {
            cmd.args(["-ss"]).arg(fmt_secs(t));
        }
        cmd.arg("-i")
            .arg(path)
            .args(["-frames:v", "1", "-an", "-sn", "-vf"])
            .arg(vf)
            .args(["-pix_fmt", "rgba", "-f", "rawvideo", "-"])
            .stdin(Stdio::null())
            .output()
            .map(|o| o.stdout)
            .map_err(|e| format!("Failed to run ffmpeg: {e}"))
    };
    let mut data = run(None)?;
    // ffmpeg's own WebP decoder refuses some variants that the reference one
    // reads; one retry covers both.
    let webp = path.extension().and_then(|e| e.to_str()).is_some_and(|e| e.eq_ignore_ascii_case("webp"));
    if data.len() < need && webp {
        data = run(Some("libwebp"))?;
    }
    if data.len() < need {
        return Err("Could not read a frame at this position".to_string());
    }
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
        let mut args: Vec<OsString> = Vec::new();
        push_args!(args; "-hide_banner", "-loglevel", "error", "-ss", fmt_secs(from));
        push_args!(args; "-i", path.to_path_buf());
        push_args!(args; "-t", fmt_secs((until - from).max(0.05)));
        push_args!(args; "-an", "-sn", "-vf", vf);
        push_args!(args; "-pix_fmt", "rgba", "-f", "rawvideo", "-");
        Self::spawn(bins, args, pw, ph, fps, on_frame)
    }

    /// The same for a merged timeline: only the slice of each part that lands
    /// between `from` and `until` is decoded, every part is fitted into the
    /// `w`x`h` frame, and one filter graph joins them before the crop and
    /// preview scale are applied. Nothing has to be merged to a file first.
    pub fn start_merged(
        bins: &Bins,
        parts: &[VideoInfo],
        from: f64,
        until: f64,
        w: u32,
        h: u32,
        fps: f64,
        crop: Option<(u32, u32, u32, u32)>,
        on_frame: Arc<dyn Fn() + Send + Sync>,
    ) -> Res<Self> {
        let (cw, ch) = crop.map(|(w, h, _, _)| (w, h)).unwrap_or((w, h));
        let (pw, ph) = preview_size(cw, ch);
        let MergedRange { inputs, mut graph, video, .. } = merged_range(parts, from, until, w, h, fps, true, false, 0.0, false)?;
        let video = video.ok_or("No picture to play.")?;
        let mut post = String::new();
        if let Some((cw, ch, cx, cy)) = crop {
            post.push_str(&format!("crop={cw}:{ch}:{cx}:{cy},"));
        }
        post.push_str(&format!("scale={pw}:{ph}"));
        graph.push_str(&format!("[{video}]{post}[out]"));
        let mut args: Vec<OsString> = Vec::new();
        push_args!(args; "-hide_banner", "-loglevel", "error");
        args.extend(inputs);
        push_args!(args; "-filter_complex", graph, "-map", "[out]");
        push_args!(args; "-pix_fmt", "rgba", "-f", "rawvideo", "-");
        Self::spawn(bins, args, pw, ph, fps, on_frame)
    }

    /// Starts one ffmpeg decoder and the thread that hands its frames over at
    /// the video's own rate.
    fn spawn(
        bins: &Bins,
        args: Vec<OsString>,
        pw: usize,
        ph: usize,
        fps: f64,
        on_frame: Arc<dyn Fn() + Send + Sync>,
    ) -> Res<Self> {
        let mut child = command(&bins.ffmpeg)
            .args(&args)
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

pub fn copy_compat(info: &VideoInfo, out_ext: &str, check_audio: bool) -> Option<String> {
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
        // With a music bed the sound is written again anyway, so only the
        // picture's compatibility matters.
        if !v_ok || (check_audio && !a_ok) {
            return Some(format!(
                "Can't copy {}{} into .{out_ext} without re-encoding. Choose MKV or \"Same as source\".",
                info.v_codec,
                info.a_codec.as_ref().map(|a| format!("/{a}")).unwrap_or_default()
            ));
        }
    } else if out_ext == "webm" {
        let v_ok = matches!(info.v_codec.as_str(), "vp8" | "vp9" | "av1");
        let a_ok = info.a_codec.as_deref().map(|a| matches!(a, "vorbis" | "opus")).unwrap_or(true);
        if !v_ok || (check_audio && !a_ok) {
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
    /// Set when the input is a merge of several files, in timeline order. The
    /// parts are read and joined inside ffmpeg, each fitted into the first
    /// one's frame; `input` is then unused and empty for a single file.
    pub parts: Vec<VideoInfo>,
    /// The source has a sound track. A copied stream can be mapped
    /// optimistically with `0:a?`, but a filter graph cannot: it has to know
    /// whether `[0:a:0]` exists before it writes the label.
    pub has_audio: bool,
    /// The source has a picture. A sound file does not, and then the fades are
    /// on the whole sound rather than on a bed under it.
    pub has_video: bool,
    /// Fades at the ends of a sound file, in seconds. Under a video they are
    /// the bed's (see `MusicBed`); with no picture they fade the whole mix.
    pub fade_in: f64,
    pub fade_out: f64,
    /// Extra audio laid under the video (the music bed). Set only when at
    /// least one file was added.
    pub music: Option<MusicBed>,
    /// Crossfade between the main files of an audio-only merge, in seconds.
    /// Zero when there is no merge, when it has a picture, or when added audio
    /// takes the crossfade for itself.
    pub main_crossfade: f64,
    /// The hardware HEVC encoder to encode with instead of x264, when the user
    /// asked for the GPU. `None` is software.
    pub hw: Option<HwEncoder>,
    /// The output size when the picture is made smaller than the crop, already
    /// even. `None` keeps the crop's size.
    pub scale_to: Option<(u32, u32)>,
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

pub fn build_args(job: &Job) -> Res<Vec<OsString>> {
    if job.parts.len() > 1 {
        return build_merged_args(job);
    }
    let ext = job.output.extension().and_then(|e| e.to_str()).unwrap_or("").to_ascii_lowercase();
    // m4a is the MP4 container under another name, so it takes the same flags.
    let mov_family = matches!(ext.as_str(), "mp4" | "m4v" | "mov" | "m4a");
    // A bed, or the fades of a sound file, are written by a filter graph; a
    // GIF has no sound to put in it.
    let needs_graph = music_of(job).is_some() || (!job.has_video && (job.fade_in > 0.0 || job.fade_out > 0.0));
    if needs_graph && job.mode != Mode::Gif {
        return build_sound_args(job, &ext, mov_family);
    }

    let mut a: Vec<OsString> = Vec::new();
    push_args!(a; "-hide_banner", "-loglevel", "error", "-y");
    // The GPU switch asks for hardware decoding too, when there is a picture
    // stream to decode (a still is one frame, not worth a device setup).
    if job.hw.is_some() && job.has_video && !job.still {
        push_args!(a; "-hwaccel", "auto");
    }
    push_args!(a; "-ss", fmt_secs(job.start));
    // A picture is one frame at 0 s, so it is looped into a stream before the
    // trim can mean anything.
    if job.still {
        a.extend(still_input_args(&job.input));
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
            let chain = video_chain(job);
            if !chain.is_empty() {
                push_args!(a; "-vf", chain);
            }
            push_video_encoder(&mut a, job);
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

    push_tail(&mut a, job, mov_family);
    push_args!(a; "-progress", "pipe:1", "-nostats", job.output.clone());
    Ok(a)
}

/// The picture encoder, in place of x264's line: the hardware HEVC encoder
/// when the job asked for the GPU, x264 otherwise.
fn push_video_encoder(a: &mut Vec<OsString>, job: &Job) {
    match job.hw {
        Some(h) => {
            for x in h.video_args(job.crf) {
                a.push(OsString::from(x));
            }
            push_args!(a; "-pix_fmt", "yuv420p");
        }
        None => {
            push_args!(a; "-c:v", "libx264", "-crf", job.crf.to_string(), "-preset", "fast", "-pix_fmt", "yuv420p");
        }
    }
}

/// The filter chain a `Mode::Video` export needs: the picture's rate for a
/// still, the crop, and the even-size padding x264 needs from a picture.
fn video_chain(job: &Job) -> String {
    let mut chain = String::new();
    if job.still {
        // The picture is read once and repeated here, then put at the rate the
        // app uses for it: a one-frame GIF runs at its own rate (25 fps here).
        chain.push_str(STILL_LOOP);
        chain.push_str(",fps=30");
    }
    if let Some((w, h, x, y)) = job.crop {
        if !chain.is_empty() {
            chain.push(',');
        }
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
    if let Some((w, h)) = job.scale_to {
        if !chain.is_empty() {
            chain.push(',');
        }
        chain.push_str(&format!("scale={w}:{h}:flags=lanczos"));
    }
    chain
}

/// The metadata and container flags every export ends with, before the
/// `-progress`/output pair.
fn push_tail(a: &mut Vec<OsString>, job: &Job, mov_family: bool) {
    // HEVC in MP4 or MOV needs the hvc1 tag, or players do not see it.
    if job.hw.is_some() && mov_family {
        push_args!(a; "-tag:v", "hvc1");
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
}

/// The bed, when one was added.
fn music_of(job: &Job) -> Option<&MusicBed> {
    job.music.as_ref().filter(|m| !m.is_empty())
}

/// The arguments for an export of a merged timeline. Nothing was joined on
/// disk first: each part is read only for the slice that falls inside the
/// trim, fitted into the first part's frame, and joined by one filter graph
/// alongside the crop and the encode. That is why the save of a merge takes
/// as long as one encode of the range rather than a merge plus an encode.
fn build_merged_args(job: &Job) -> Res<Vec<OsString>> {
    let ext = job.output.extension().and_then(|e| e.to_str()).unwrap_or("").to_ascii_lowercase();
    let mov_family = matches!(ext.as_str(), "mp4" | "m4v" | "mov" | "m4a");
    let canvas = combined_info(&job.parts);
    let from = job.start;
    let until = job.start + job.dur;
    let music = music_of(job);
    let mut a: Vec<OsString> = Vec::new();

    if job.mode == Mode::Audio {
        let MergedRange { mut inputs, mut graph, audio, count, .. } =
            merged_range(&job.parts, from, until, 0, 0, 30.0, false, true, job.main_crossfade, job.hw.is_some())?;
        // A sound file's fades are on the whole of it when there is no added
        // audio; with one, the fades are that audio's (see `audio_with_music`).
        let mut audio = audio_with_music(&mut graph, &mut inputs, audio, music, job.dur, count, job.volume)
            .ok_or("This video has no audio track to extract.")?;
        if !canvas.has_video() && music.is_none() && (job.fade_in > 0.0 || job.fade_out > 0.0) {
            let e = crate::music::fade_expr(job.fade_in, job.fade_out, job.dur, 0.0, 1.0);
            graph.push_str(&format!("[{audio}]volume='{e}':eval=frame[afade];"));
            audio = "afade".to_string();
        }
        push_args!(a; "-hide_banner", "-loglevel", "error", "-y");
        a.extend(inputs);
        push_args!(a; "-filter_complex", graph, "-map", format!("[{audio}]"));
        push_args!(a; "-vn", "-sn", "-dn");
        // The sound comes out of the filter graph, so it cannot be copied; the
        // container picks the encoder, as it does for a single file's re-encode.
        let enc = match job.audio_kbps {
            Some(_) => "libmp3lame",
            None => audio_encoder(&ext),
        };
        push_args!(a; "-c:a", enc);
        if encoder_takes_bitrate(enc) {
            push_args!(a; "-b:a", format!("{}k", job.audio_kbps.unwrap_or(192)));
        }
        push_tail(&mut a, job, mov_family);
        push_args!(a; "-progress", "pipe:1", "-nostats", job.output.clone());
        return Ok(a);
    }

    let want_audio = job.keep_audio && canvas.a_codec.is_some();
    let range = merged_range(&job.parts, from, until, canvas.width, canvas.height, canvas.fps, true, want_audio, 0.0, job.hw.is_some())?;
    let MergedRange { mut inputs, mut graph, video, audio, count } = range;
    let video = video.ok_or("No picture to write.")?;
    let mut post = String::new();
    if let Some((w, h, x, y)) = job.crop {
        post.push_str(&format!("crop={w}:{h}:{x}:{y},"));
    }
    if let Some((w, h)) = job.scale_to {
        // The smaller picture, ratio kept: only ever down, as the size was
        // worked out from the crop.
        post.push_str(&format!("scale={w}:{h}:flags=lanczos,"));
    }
    let video = if post.is_empty() {
        video
    } else {
        let post = post.trim_end_matches(',');
        graph.push_str(&format!("[{video}]{post}[vout];"));
        "vout".to_string()
    };
    let audio = audio_with_music(&mut graph, &mut inputs, audio, music, job.dur, count, job.volume);

    push_args!(a; "-hide_banner", "-loglevel", "error", "-y");
    a.extend(inputs);
    push_args!(a; "-filter_complex", graph);
    push_args!(a; "-map", format!("[{video}]"));
    if let Some(al) = &audio {
        push_args!(a; "-map", format!("[{al}]"));
    }
    push_video_encoder(&mut a, job);
    if audio.is_some() {
        // Filtered sound cannot be copied, and every container a merged video
        // is written to (MP4, MKV, MOV) takes AAC.
        push_args!(a; "-c:a", "aac", "-b:a", "192k");
    } else {
        push_args!(a; "-an");
    }
    push_tail(&mut a, job, mov_family);
    push_args!(a; "-progress", "pipe:1", "-nostats", job.output.clone());
    Ok(a)
}

/// Where a bed graph begins: the `-i` inputs it adds, the filter lines, and
/// the label its last filter writes.
struct BedChain {
    inputs: Vec<OsString>,
    graph: String,
    label: String,
}

/// Inputs and filters for a music bed, from bed time `t0` to the end of a
/// clip `out_len` seconds long. `base_input` is the index the first of its
/// `-i` inputs will have.
///
/// Each track is read only for what is used, files may repeat when looping,
/// and the fades are a per-frame gain expression so a preview starting in the
/// middle of the bed hears the same curve the export writes.
fn bed_chain(music: &MusicBed, out_len: f64, t0: f64, base_input: usize) -> Option<BedChain> {
    let inst = music.instances(out_len);
    let from = music.from(out_len, t0)?;
    // (instance, where in its file, crossfade with the one before it)
    let mut plays: Vec<(usize, f64, f64)> = vec![(from.first, from.local, 0.0)];
    let mut next = from.first + 1;
    if from.partial_xfade > 0.0 && next < inst.len() {
        plays.push((next, 0.0, from.partial_xfade));
        next += 1;
    }
    while next < inst.len() {
        plays.push((next, 0.0, inst[next].xfade_in));
        next += 1;
    }

    let mut inputs: Vec<OsString> = Vec::new();
    let mut graph = String::new();
    let mut labels: Vec<String> = Vec::new();
    let mut xfades: Vec<f64> = Vec::new();
    let mut chain = 0.0;
    let seg = (out_len - t0).max(0.0);
    let mut idx = base_input;
    for (k, (ii, local, xf)) in plays.iter().enumerate() {
        let x = inst[*ii];
        let avail = (x.len - local).max(0.0);
        let mut xf = if k == 0 { 0.0 } else { *xf };
        if k > 0 {
            // Never blend more than either side has.
            xf = xf.min(chain).min(avail);
        }
        let need = (seg - (chain - xf)).min(avail).max(0.0);
        if need <= 0.0005 {
            break;
        }
        push_args!(inputs; "-ss", fmt_secs(*local), "-t", fmt_secs(need), "-i",
                   music.tracks[x.track].path.clone());
        // Each file's own level is set before the crossfade blends it, so the
        // row's volume stays the master over all of them.
        let level = music.tracks[x.track].volume;
        let gain = if (level - 100.0).abs() < 0.05 {
            String::new()
        } else {
            format!(",volume={}", fmt_secs((level / 100.0) as f64))
        };
        graph.push_str(&format!(
            "[{idx}:a:0]aresample=48000,aformat=sample_fmts=fltp:channel_layouts=stereo,\
             asetpts=PTS-STARTPTS{gain}[mb{k}];"
        ));
        labels.push(format!("mb{k}"));
        xfades.push(xf);
        chain = chain + need - xf;
        idx += 1;
        if chain >= seg {
            break;
        }
    }
    if labels.is_empty() {
        return None;
    }
    let mut cur = labels[0].clone();
    for k in 1..labels.len() {
        let d = xfades[k];
        let out = format!("mx{k}");
        if d > 0.0 {
            graph.push_str(&format!("[{cur}][{}]acrossfade=d={}:c1=tri:c2=tri[{out}];", labels[k], fmt_secs(d)));
        } else {
            // Crossfading is off (or was cut to nothing): lay them end to end.
            graph.push_str(&format!("[{cur}][{}]concat=n=2:v=0:a=1[{out}];", labels[k]));
        }
        cur = out;
    }
    graph.push_str(&format!(
        "[{cur}]volume='{}':eval=frame,apad,atrim=duration={}[bed];",
        music.gain_expr(out_len, t0),
        fmt_secs(seg.max(0.001))
    ));
    Some(BedChain { inputs, graph, label: "bed".to_string() })
}

/// The original sound as a graph input for mixing: one stereo 48 kHz stream of
/// exactly `dur` seconds.
fn original_audio_chain(graph: &mut String, label: &str, out: &str, dur: f64) {
    graph.push_str(&format!(
        "[{label}]aresample=48000,aformat=sample_fmts=fltp:channel_layouts=stereo,apad,\
         atrim=duration={},asetpts=PTS-STARTPTS[{out}];",
        fmt_secs(dur)
    ));
}

/// Mixes the original sound and the bed into one label. `orig_gain` is applied
/// to the original alone - the bed carries its own master level - so it goes in
/// before the mix. Either side may be missing; both missing gives `None`.
fn mix_audio(graph: &mut String, orig: Option<String>, bed: Option<String>, orig_gain: Option<f64>) -> Option<String> {
    let orig = match (orig, orig_gain) {
        (Some(o), Some(g)) => {
            graph.push_str(&format!("[{o}]volume={}[og];", gain_text(g)));
            Some("og".to_string())
        }
        (o, _) => o,
    };
    match (orig, bed) {
        (Some(o), Some(b)) => {
            graph.push_str(&format!(
                "[{o}][{b}]amix=inputs=2:duration=longest:dropout_transition=0:normalize=0[mix];"
            ));
            Some("mix".to_string())
        }
        (Some(o), None) => Some(o),
        (None, Some(b)) => Some(b),
        (None, None) => None,
    }
}

/// Puts the bed (if there is one) after the original sound, mixes the two and
/// applies the output gain. `base_input` is the index of the bed's first input.
fn audio_with_music(
    graph: &mut String,
    inputs: &mut Vec<OsString>,
    orig: Option<String>,
    music: Option<&MusicBed>,
    out_len: f64,
    base_input: usize,
    gain: Option<f64>,
) -> Option<String> {
    let bed = music.and_then(|m| bed_chain(m, out_len, 0.0, base_input));
    let bed_label = bed.map(|b| {
        inputs.extend(b.inputs);
        graph.push_str(&b.graph);
        b.label
    });
    mix_audio(graph, orig, bed_label, gain)
}

/// The arguments for an export whose sound goes through a filter graph: a
/// music bed, the fades of a sound file, or both. The picture is still copied
/// when nothing else asks for it to be encoded, but the sound has to be
/// written again - a mix, or a fade, cannot be copied.
fn build_sound_args(job: &Job, ext: &str, mov_family: bool) -> Res<Vec<OsString>> {
    let music = music_of(job);
    let mut a: Vec<OsString> = Vec::new();
    let mut graph = String::new();
    push_args!(a; "-hide_banner", "-loglevel", "error", "-y");
    // The GPU switch asks for hardware decoding too, when there is a picture
    // stream to decode.
    if job.hw.is_some() && job.has_video && !job.still {
        push_args!(a; "-hwaccel", "auto");
    }
    push_args!(a; "-ss", fmt_secs(job.start));
    if job.still {
        a.extend(still_input_args(&job.input));
    }
    push_args!(a; "-i", job.input.clone());

    let orig = if job.has_audio && (!job.has_video || job.keep_audio) {
        original_audio_chain(&mut graph, "0:a:0", "o0", job.dur);
        Some("o0".to_string())
    } else {
        None
    };
    // Under a video the fades are the bed's, inside its own chain. A sound
    // file with no added audio has its own fades on the whole of it, so the
    // finished mix is faded below; with added audio the fades are that audio's,
    // exactly as they are under a video.
    let mut inputs: Vec<OsString> = Vec::new();
    let bed = music.and_then(|m| bed_chain(m, job.dur, 0.0, 1)).map(|b| {
        inputs.extend(b.inputs);
        graph.push_str(&b.graph);
        b.label
    });
    a.extend(inputs);
    let mut aout = mix_audio(&mut graph, orig, bed, job.volume).ok_or("The audio could not be prepared.")?;

    // A sound file's fades cover everything written, when there is no added
    // audio to be the subject instead.
    if !job.has_video && music.is_none() && (job.fade_in > 0.0 || job.fade_out > 0.0) {
        let e = crate::music::fade_expr(job.fade_in, job.fade_out, job.dur, 0.0, 1.0);
        graph.push_str(&format!("[{aout}]volume='{e}':eval=frame[afade];"));
        aout = "afade".to_string();
    }

    if job.mode == Mode::Video {
        let chain = video_chain(job);
        if chain.is_empty() {
            graph.push_str("[0:v:0]null[vout];");
        } else {
            graph.push_str(&format!("[0:v:0]{chain}[vout];"));
        }
    }

    push_args!(a; "-t", fmt_secs(job.dur));
    push_args!(a; "-filter_complex", graph);
    if job.mode == Mode::Video {
        push_args!(a; "-map", "[vout]");
    } else if job.mode != Mode::Audio {
        push_args!(a; "-map", "0:v:0");
    }
    push_args!(a; "-map", format!("[{aout}]"));

    match job.mode {
        Mode::Video => {
            push_video_encoder(&mut a, job);
            push_args!(a; "-c:a", "aac", "-b:a", "192k");
        }
        Mode::Remux => {
            push_args!(a; "-c:v", "copy");
            push_args!(a; "-c:a", "aac", "-b:a", "192k");
            push_args!(a; "-avoid_negative_ts", "make_zero");
        }
        Mode::Audio => {
            push_args!(a; "-vn", "-sn", "-dn");
            let enc = match job.audio_kbps {
                Some(_) => "libmp3lame",
                None => audio_encoder(ext),
            };
            push_args!(a; "-c:a", enc);
            if encoder_takes_bitrate(enc) {
                push_args!(a; "-b:a", format!("{}k", job.audio_kbps.unwrap_or(192)));
            }
            push_args!(a; "-avoid_negative_ts", "make_zero");
        }
        Mode::Gif => unreachable!("GIF exports are built by gif_args()"),
    }
    push_tail(&mut a, job, mov_family);
    push_args!(a; "-progress", "pipe:1", "-nostats", job.output.clone());
    Ok(a)
}

/// The two ffmpeg commands a GIF needs: one to build the palette from the
/// trimmed, cropped and scaled picture, one to encode with it.
///
/// The common one-liner (`split` → `palettegen` and `paletteuse` in a single
/// graph) has to hold every frame in memory until the palette is complete, which
/// on a long clip is gigabytes. Two passes decode twice but keep memory flat,
/// and the palette is built from the whole clip instead of its first second.
pub fn gif_args(job: &Job, palette: &Path) -> Res<(Vec<OsString>, Vec<OsString>)> {
    if job.parts.len() > 1 {
        return gif_args_merged(job, palette);
    }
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
        // A still starts at 0; there is nothing to seek to. Its one frame is
        // repeated by the filter below.
        pass2.extend(still_input_args(&job.input));
    } else {
        push_args!(pass2; "-ss", fmt_secs(job.start));
    }
    push_args!(pass2; "-i", job.input.clone(), "-i", palette.to_path_buf());
    push_args!(pass2; "-t", fmt_secs(job.dur), "-an", "-lavfi");
    // This is the pass that needs more than one frame, so the picture is
    // repeated here; the palette pass above reads it once.
    let chain = if job.still { format!("{STILL_LOOP},{chain}") } else { chain };
    push_args!(pass2; format!("{chain}paletteuse=dither=bayer:bayer_scale=5:diff_mode=rectangle"));
    // -loop 0: an animated GIF that repeats forever.
    push_args!(pass2; "-loop", "0", "-progress", "pipe:1", "-nostats", job.output.clone());
    Ok((pass1, pass2))
}

/// The same two passes for a merged timeline: the parts are assembled, cropped,
/// scaled and turned into a palette in pass 1 and encoded in pass 2, all inside
/// the filter graph, so nothing is joined to a file first.
fn gif_args_merged(job: &Job, palette: &Path) -> Res<(Vec<OsString>, Vec<OsString>)> {
    let g = job.gif.unwrap_or_default();
    let canvas = combined_info(&job.parts);
    let from = job.start;
    let until = job.start + job.dur;
    let mut crop = String::new();
    if let Some((w, h, x, y)) = job.crop {
        crop.push_str(&format!("crop={w}:{h}:{x}:{y},"));
    }
    let chain = format!("{crop}fps={},scale={}:{}:flags=lanczos", g.fps, g.width, g.height);

    let p1 = merged_range(&job.parts, from, until, canvas.width, canvas.height, canvas.fps, true, false, 0.0, false)?;
    let MergedRange { inputs: inputs1, graph: mut graph1, video: video1, .. } = p1;
    let video1 = video1.ok_or("No picture to write.")?;
    graph1.push_str(&format!(
        "[{video1}]{chain},palettegen=max_colors={}:stats_mode=diff[p]",
        g.colors
    ));
    let mut pass1: Vec<OsString> = Vec::new();
    push_args!(pass1; "-hide_banner", "-loglevel", "error", "-y");
    pass1.extend(inputs1);
    push_args!(pass1; "-filter_complex", graph1, "-map", "[p]", "-frames:v", "1");
    push_args!(pass1; "-progress", "pipe:1", "-nostats", palette.to_path_buf());

    let p2 = merged_range(&job.parts, from, until, canvas.width, canvas.height, canvas.fps, true, false, 0.0, false)?;
    let palette_index = p2.count;
    let MergedRange { inputs: inputs2, graph: mut graph2, video: video2, .. } = p2;
    let video2 = video2.ok_or("No picture to write.")?;
    graph2.push_str(&format!(
        "[{video2}]{chain}[vpre];[vpre][{palette_index}:v:0]paletteuse=dither=bayer:bayer_scale=5:diff_mode=rectangle[gif]"
    ));
    let mut pass2: Vec<OsString> = Vec::new();
    push_args!(pass2; "-hide_banner", "-loglevel", "error", "-y");
    pass2.extend(inputs2);
    push_args!(pass2; "-i", palette.to_path_buf());
    push_args!(pass2; "-filter_complex", graph2, "-map", "[gif]", "-an");
    // -loop 0: an animated GIF that repeats forever.
    push_args!(pass2; "-loop", "0", "-progress", "pipe:1", "-nostats", job.output.clone());
    Ok((pass1, pass2))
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
    match build_args(job).and_then(|args| run_ffmpeg(bins, args, job.dur, cancel, on_progress)) {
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
    let (pass1, pass2) = gif_args(job, &palette)?;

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
        // A merge already writes AAC and nothing else, so the AAC retry below
        // would only repeat the same failure.
        Err(e) if e != CANCELLED && job.mode == Mode::Video && !job.audio_aac && job.parts.is_empty() => {
            let mut j2 = job.clone();
            j2.audio_aac = true;
            run_export(bins, &j2, cancel, on_progress)
        }
        r => r,
    }
}

/// The one video a list of parts is treated as: the first part's frame and
/// rate, every part's length added up, sound when any part has sound. No file
/// has these properties - the parts are read and joined on the fly wherever a
/// frame, a playback or an export needs them - but every question the window
/// asks about the whole is answered from here.
pub fn combined_info(parts: &[VideoInfo]) -> VideoInfo {
    let first = &parts[0];
    let has_video = first.has_video();
    // x264 in yuv420p refuses an odd size, so the canvas is rounded up to an
    // even width and height; a normal video is already even and keeps its size.
    let width = if has_video { first.width + (first.width % 2) } else { 0 };
    let height = if has_video { first.height + (first.height % 2) } else { 0 };
    let fps = if !has_video {
        0.0
    } else if first.fps.is_finite() && (1.0..=120.0).contains(&first.fps) {
        first.fps
    } else {
        30.0
    };
    VideoInfo {
        path: first.path.clone(),
        width,
        height,
        duration: parts.iter().map(|p| p.duration).sum(),
        fps,
        v_codec: if has_video { first.v_codec.clone() } else { String::new() },
        a_codec: parts.iter().find_map(|p| p.a_codec.clone()),
        ext: first.ext.clone(),
        still: false,
    }
}

/// Which part of a merged list covers time `t`, and how far into that part
/// `t` is. The offset stops a hair short of the part's end, where no frame is
/// left to grab.
pub fn locate(parts: &[VideoInfo], t: f64) -> (usize, f64) {
    let mut acc = 0.0;
    for (i, p) in parts.iter().enumerate() {
        let end = acc + p.duration;
        if t < end || i + 1 == parts.len() {
            let local = (t - acc).clamp(0.0, (p.duration - 0.05).max(0.0));
            return (i, local);
        }
        acc = end;
    }
    (0, 0.0)
}

/// The input arguments and the start of a filter graph for `from`..`until` of
/// a merged list: only the slice of each part that lands in the range is
/// read, every part is fitted into the `w`x`h` frame at `fps`, and one
/// `concat` joins them. `inputs` goes before `-filter_complex`; the graph ends
/// in the labels named by `video` and `audio`, which the caller extends with
/// its own filters or maps straight out.
struct MergedRange {
    inputs: Vec<OsString>,
    graph: String,
    video: Option<String>,
    audio: Option<String>,
    /// How many `-i` inputs `inputs` holds, so a palette can be addressed as
    /// the next one.
    count: usize,
}

#[allow(clippy::too_many_arguments)]
fn merged_range(
    parts: &[VideoInfo],
    from: f64,
    until: f64,
    w: u32,
    h: u32,
    fps: f64,
    want_video: bool,
    want_audio: bool,
    audio_xfade: f64,
    hwaccel: bool,
) -> Res<MergedRange> {
    if !want_video && want_audio && audio_xfade > 0.0 && parts.len() > 1 {
        // A crossfaded sound overlaps at every join, which the per-part
        // slicing below cannot express: the whole sound is joined first and
        // the range is cut out of the result. Audio decodes fast enough for
        // that to be the cheaper answer.
        return audio_range_crossfaded(parts, from, until, audio_xfade);
    }
    let fps = if fps.is_finite() && (1.0..=120.0).contains(&fps) { fps } else { 30.0 };
    let fps_s = format!("{fps:.6}");
    let mut inputs: Vec<OsString> = Vec::new();
    let mut graph = String::new();
    // The concat inputs in order: each part's picture and then its sound.
    let mut labels = String::new();
    let mut count = 0usize;
    let mut acc = 0.0;
    for p in parts {
        let seg_start = acc;
        let seg_end = acc + p.duration;
        acc = seg_end;
        let a = seg_start.max(from);
        let b = seg_end.min(until);
        if b - a < 0.0005 {
            continue;
        }
        let local_start = (a - seg_start).max(0.0);
        let local_dur = (b - a).max(0.001);
        let i = count;
        if hwaccel && p.has_video() && !p.still {
            // Decoded by the graphics card when it can, with the frames handed
            // back to the software filters below.
            push_args!(inputs; "-hwaccel", "auto");
        }
        if p.still {
            // A picture has no moment of its own to seek to: every moment is
            // the same picture, so only the length of the overlap matters.
            inputs.extend(still_input_args(&p.path));
            push_args!(inputs; "-t", fmt_secs(local_dur));
        } else {
            push_args!(inputs; "-ss", fmt_secs(local_start), "-t", fmt_secs(local_dur));
        }
        push_args!(inputs; "-i", p.path.clone());
        if want_video {
            let trim = if p.still { format!(",trim=duration={}", fmt_secs(local_dur)) } else { String::new() };
            let lead = if p.still { format!("{STILL_LOOP},") } else { String::new() };
            graph.push_str(&format!(
                "[{i}:v:0]{lead}fps={fps_s}{trim},setpts=PTS-STARTPTS,\
                 scale={w}:{h}:force_original_aspect_ratio=decrease,\
                 pad={w}:{h}:(ow-iw)/2:(oh-ih)/2:color=black,setsar=1,format=yuv420p[v{i}];"
            ));
            labels.push_str(&format!("[v{i}]"));
        }
        if want_audio {
            let d = fmt_secs(local_dur);
            if p.a_codec.is_some() {
                graph.push_str(&format!(
                    "[{i}:a:0]aresample=48000:async=1:first_pts=0,\
                     aformat=sample_fmts=fltp:channel_layouts=stereo,apad,\
                     atrim=duration={d},asetpts=PTS-STARTPTS[a{i}];"
                ));
            } else {
                // No sound in this part, but another part has some: the join
                // needs a matching stretch of silence to keep the rest in place.
                graph.push_str(&format!(
                    "anullsrc=r=48000:cl=stereo,atrim=duration={d},asetpts=PTS-STARTPTS[a{i}];"
                ));
            }
            labels.push_str(&format!("[a{i}]"));
        }
        count += 1;
    }
    if count == 0 {
        return Err("The selected range is outside the video.".to_string());
    }
    let (video, audio) = if count == 1 {
        (
            if want_video { Some("v0".to_string()) } else { None },
            if want_audio { Some("a0".to_string()) } else { None },
        )
    } else {
        match (want_video, want_audio) {
            (true, true) => {
                graph.push_str(&format!("{labels}concat=n={count}:v=1:a=1[v][a];"));
                (Some("v".to_string()), Some("a".to_string()))
            }
            (true, false) => {
                graph.push_str(&format!("{labels}concat=n={count}:v=1:a=0[v];"));
                (Some("v".to_string()), None)
            }
            (false, true) => {
                graph.push_str(&format!("{labels}concat=n={count}:v=0:a=1[a];"));
                (None, Some("a".to_string()))
            }
            (false, false) => (None, None),
        }
    };
    Ok(MergedRange { inputs, graph, video, audio, count })
}

/// The whole of a sound merge joined with a crossfade at every join, then cut
/// to `from`..`until`. The timeline it is cut on is the joined one, which is
/// shorter than the parts by one crossfade per join.
fn audio_range_crossfaded(parts: &[VideoInfo], from: f64, until: f64, xfade: f64) -> Res<MergedRange> {
    let mut inputs: Vec<OsString> = Vec::new();
    let mut graph = String::new();
    let mut cur: Option<String> = None;
    let mut chain: f64 = 0.0;
    let mut count = 0;
    for (n, p) in parts.iter().enumerate() {
        let dur = p.duration.max(0.001);
        if p.a_codec.is_some() {
            push_args!(inputs; "-i", p.path.clone());
            graph.push_str(&format!(
                "[{count}:a:0]aresample=48000,aformat=sample_fmts=fltp:channel_layouts=stereo,\
                 asetpts=PTS-STARTPTS[ca{n}];"
            ));
            count += 1;
        } else {
            // A part with no sound still holds its place in time.
            graph.push_str(&format!(
                "anullsrc=r=48000:cl=stereo,atrim=duration={},asetpts=PTS-STARTPTS[ca{n}];",
                fmt_secs(dur)
            ));
        }
        cur = match cur {
            None => {
                chain = dur;
                Some(format!("ca{n}"))
            }
            Some(prev) => {
                let d = xfade.min(chain / 2.0).min(dur / 2.0).max(0.0);
                let out = format!("cx{n}");
                if d > 0.0 {
                    graph.push_str(&format!("[{prev}][ca{n}]acrossfade=d={}:c1=tri:c2=tri[{out}];", fmt_secs(d)));
                } else {
                    graph.push_str(&format!("[{prev}][ca{n}]concat=n=2:v=0:a=1[{out}];"));
                }
                chain = chain + dur - d;
                Some(out)
            }
        };
    }
    let cur = cur.ok_or("There is no sound to read.")?;
    graph.push_str(&format!(
        "[{cur}]atrim=start={}:end={},asetpts=PTS-STARTPTS[a];",
        fmt_secs(from.max(0.0)),
        fmt_secs(until.max(from + 0.001))
    ));
    Ok(MergedRange { inputs, graph, video: None, audio: Some("a".to_string()), count })
}

/// The arguments that decode `from`..`until` of a merged list as raw 16-bit
/// stereo PCM at `rate` on stdout, for the preview's sound. `xfade` is the
/// crossfade between the parts, if the merge uses one.
pub fn merged_pcm_args(parts: &[VideoInfo], from: f64, until: f64, rate: u32, xfade: f64) -> Res<Vec<OsString>> {
    let range = merged_range(parts, from, until, 0, 0, 30.0, false, true, xfade, false)?;
    let audio = range.audio.ok_or("This video has no audio track.")?;
    let mut args: Vec<OsString> = Vec::new();
    push_args!(args; "-hide_banner", "-loglevel", "error");
    args.extend(range.inputs);
    push_args!(args; "-filter_complex", range.graph, "-map", format!("[{audio}]"));
    push_args!(args; "-vn", "-sn", "-dn", "-ar", rate.to_string(), "-ac", "2", "-f", "s16le", "-");
    Ok(args)
}

/// The arguments that decode the original sound of what is open - one file, or
/// a merged timeline - as raw 16-bit stereo PCM at `rate` on stdout, from
/// `from` to `until`. `xfade` is the merge's crossfade, if it has one.
pub fn pcm_source_args(
    parts: Option<&[VideoInfo]>,
    input: &Path,
    from: f64,
    until: f64,
    rate: u32,
    xfade: f64,
) -> Res<Vec<OsString>> {
    match parts.filter(|p| p.len() > 1) {
        Some(parts) => merged_pcm_args(parts, from, until, rate, xfade),
        None => {
            let mut args: Vec<OsString> = Vec::new();
            push_args!(args; "-hide_banner", "-loglevel", "error");
            push_args!(args; "-ss", fmt_secs(from), "-t", fmt_secs((until - from).max(0.05)));
            push_args!(args; "-i", input.to_path_buf());
            push_args!(args; "-map", "0:a:0", "-vn", "-sn", "-dn");
            push_args!(args; "-ar", rate.to_string(), "-ac", "2", "-f", "s16le", "-");
            Ok(args)
        }
    }
}

/// The arguments that decode the music bed alone, from bed time `bed_from` to
/// the end of a clip `bed_out_len` seconds long, as raw 16-bit stereo PCM at
/// `rate` on stdout. The fades and the bed's volume are in it, so what is
/// played is what would be written.
pub fn bed_pcm_args(music: &MusicBed, bed_from: f64, bed_out_len: f64, rate: u32) -> Vec<OsString> {
    let mut args: Vec<OsString> = Vec::new();
    push_args!(args; "-hide_banner", "-loglevel", "error");
    match bed_chain(music, bed_out_len, bed_from, 0) {
        Some(b) => {
            args.extend(b.inputs);
            push_args!(args; "-filter_complex", b.graph, "-map", format!("[{}]", b.label));
        }
        None => {
            // Nothing to read (an empty bed): a moment of silence keeps the
            // command valid rather than failing with a graph that maps nothing.
            push_args!(args; "-f", "lavfi", "-i", "anullsrc=r=48000:cl=stereo", "-t", "0.01");
        }
    }
    push_args!(args; "-vn", "-sn", "-dn", "-ar", rate.to_string(), "-ac", "2", "-f", "s16le", "-");
    args
}

/// Arguments that decode a file's sound to mono 1 kHz 16-bit PCM on stdout:
/// small enough to draw a waveform from. A merge is decoded through its own
/// graph, so the waveform spans the joined timeline - with its crossfade, if
/// it has one.
pub fn wave_args(parts: Option<&[VideoInfo]>, input: &Path, dur: f64, xfade: f64) -> Res<Vec<OsString>> {
    let mut args: Vec<OsString> = Vec::new();
    match parts.filter(|p| p.len() > 1) {
        Some(parts) => {
            let range = merged_range(parts, 0.0, dur, 0, 0, 30.0, false, true, xfade, false)?;
            let audio = range.audio.ok_or("This video has no audio track.")?;
            push_args!(args; "-hide_banner", "-loglevel", "error");
            args.extend(range.inputs);
            push_args!(args; "-filter_complex", range.graph, "-map", format!("[{audio}]"));
        }
        None => {
            push_args!(args; "-hide_banner", "-loglevel", "error", "-i", input.to_path_buf());
        }
    }
    push_args!(args; "-vn", "-sn", "-dn", "-ac", "1", "-ar", "1000", "-f", "s16le", "-");
    Ok(args)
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

    /// A small clip for merge tests: chosen size and rate, H.264 picture and,
    /// with `audio`, an AAC tone.
    fn make_clip(name: &str, size: &str, rate: u32, secs: f64, source: &str, audio: bool) -> PathBuf {
        let p = tmp(name);
        let b = bins();
        let mut c = Command::new(&b.ffmpeg);
        c.args(["-v", "error", "-y", "-f", "lavfi", "-i"])
            .arg(format!("{source}=size={size}:rate={rate}"));
        if audio {
            c.args(["-f", "lavfi", "-i", "sine=frequency=660"]);
        }
        c.args(["-t"]).arg(format!("{secs}")).args(["-c:v", "libx264", "-pix_fmt", "yuv420p"]);
        if audio {
            c.args(["-c:a", "aac"]);
        }
        c.arg(&p);
        let st = c.status().unwrap();
        assert!(st.success());
        p
    }

    /// A small audio file for the music bed.
    fn make_audio(name: &str, secs: f64) -> PathBuf {
        let p = tmp(name);
        let b = bins();
        let st = Command::new(&b.ffmpeg)
            .args(["-v", "error", "-y", "-f", "lavfi", "-i", "sine=frequency=440"])
            .args(["-t", &format!("{secs}"), "-c:a", "libmp3lame"])
            .arg(&p)
            .status()
            .unwrap();
        assert!(st.success());
        p
    }

    /// A bed of these files, all settings explicit.
    fn bed(files: &[&Path], fade_in: f64, fade_out: f64, crossfade: bool, volume: f32, loop_on: bool) -> MusicBed {
        let b = bins();
        MusicBed {
            tracks: files.iter().map(|p| probe_audio(&b, p).unwrap()).collect(),
            fade_in,
            fade_out,
            crossfade,
            crossfade_secs: 1.0,
            volume,
            loop_on,
        }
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
            parts: Vec::new(),
            has_audio: true,
            has_video: true,
            fade_in: 0.0,
            fade_out: 0.0,
            music: None,
            main_crossfade: 0.0,
            hw: None,
            scale_to: None,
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

    /// A one-frame GIF is a picture like a PNG is, and the app treats it so.
    /// The GIF demuxer rejects `-loop 1` and `-framerate` (they belong to the
    /// image2 demuxer), so a GIF still has to be looped another way.
    #[test]
    fn a_one_frame_gif_opens_and_exports_as_a_picture() {
        let b = bins();
        let src = tmp("one_frame.gif");
        let st = Command::new(&b.ffmpeg)
            .args(["-v", "error", "-y", "-f", "lavfi", "-i", "testsrc2=size=320x180:rate=30", "-frames:v", "1"])
            .arg(&src)
            .status()
            .unwrap();
        assert!(st.success());
        let info = probe(&b, &src).unwrap();
        assert!(info.still, "a one-frame GIF is a still, duration {}", info.duration);

        let (pw, ph) = preview_size(info.width, info.height);
        let (w, h, data) = grab_frame(&b, &src, 0.3, true, pw, ph).unwrap();
        assert_eq!((w, h), (320, 180));
        assert!(data.iter().any(|&x| x != 0));

        let out = tmp("one_frame.mp4");
        let _ = std::fs::remove_file(&out);
        let mut j = job(&src, &out, Mode::Video, 0.0, STILL_SECONDS, None, true);
        j.still = true;
        export(&b, &j, &AtomicBool::new(false), &|_| {}).unwrap();
        let got = probe(&b, &out).unwrap();
        assert_eq!((got.width, got.height), (320, 180));
        assert!((got.duration - STILL_SECONDS).abs() < 0.1, "duration {}", got.duration);
    }

    /// The window's idea of a merge: the first part's frame and rate, the
    /// lengths added up, sound if any part has it; and which part covers a
    /// time on the joined timeline.
    #[test]
    fn combined_info_adds_up_the_parts_and_locates_times() {
        let b = bins();
        let a = make_clip("merge_info_a.mp4", "640x360", 30, 2.0, "testsrc2", true);
        let c = make_clip("merge_info_c.mp4", "320x180", 25, 1.0, "smptebars", false);
        let parts = vec![probe(&b, &a).unwrap(), probe(&b, &c).unwrap()];
        let info = combined_info(&parts);
        assert_eq!((info.width, info.height), (640, 360), "the first part sets the canvas");
        assert!((info.fps - 30.0).abs() < 0.01);
        assert!((info.duration - 3.0).abs() < 0.3, "duration {}", info.duration);
        assert_eq!(info.a_codec.as_deref(), Some("aac"), "sound comes from the part that has it");
        assert!(!info.still);

        let (i, t) = locate(&parts, 0.5);
        assert_eq!(i, 0);
        assert!((t - 0.5).abs() < 1e-6, "local {t}");
        let (i, t) = locate(&parts, 2.5);
        assert_eq!(i, 1, "past the join");
        assert!((t - 0.5).abs() < 1e-6, "local {t}");

        // An odd first picture rounds the canvas up to even, the way the
        // export does, and two silent pictures make a silent merge.
        let pic = tmp("merge_info_odd.png");
        let st = Command::new(&b.ffmpeg)
            .args(["-v", "error", "-y", "-f", "lavfi", "-i", "testsrc2=size=642x362:rate=30", "-vf", "scale=641:361"])
            .args(["-frames:v", "1"])
            .arg(&pic)
            .status()
            .unwrap();
        assert!(st.success());
        let odd = combined_info(&[probe(&b, &pic).unwrap(), probe(&b, &pic).unwrap()]);
        assert_eq!((odd.width, odd.height), (642, 362));
        assert!(odd.a_codec.is_none());
        assert!((odd.duration - 1.0).abs() < 0.01);
    }

    /// Two parts of different sizes and rates are trimmed across their join
    /// and encoded in one pass: the export reads only the slice it needs from
    /// each file and fits both into the first one's frame.
    #[test]
    fn a_merge_exports_the_trimmed_range_in_one_pass() {
        let b = bins();
        let a = make_clip("merge_exp_a.mp4", "640x360", 30, 2.0, "testsrc2", true);
        let c = make_clip("merge_exp_c.mp4", "320x180", 25, 2.0, "smptebars", true);
        let parts = vec![probe(&b, &a).unwrap(), probe(&b, &c).unwrap()];
        let out = tmp("merge_export.mp4");
        let _ = std::fs::remove_file(&out);
        // 1.0..3.0: one second from each part.
        let mut j = job(Path::new(""), &out, Mode::Video, 1.0, 2.0, None, true);
        j.parts = parts;
        export(&b, &j, &AtomicBool::new(false), &|_| {}).unwrap();

        let info = probe(&b, &out).unwrap();
        assert_eq!((info.width, info.height), (640, 360), "the first part is the canvas");
        assert!((info.duration - 2.0).abs() < 0.15, "duration {}", info.duration);
        assert_eq!(info.v_codec, "h264");
        assert_eq!(info.a_codec.as_deref(), Some("aac"), "both parts' sound is joined and re-encoded");
        let d = dump(&b, &out);
        assert!(d.contains("avg_frame_rate=30/1"), "the canvas rate: {d}");
    }

    /// A picture and a different-sized clip: the picture sets the frame, the
    /// clip is letterboxed inside it, its sound is kept, and playback decodes
    /// the range across the join as one stream of frames.
    #[test]
    fn a_picture_and_a_clip_merge_in_one_export_and_play_across_the_join() {
        let b = bins();
        let pic = make_still(false); // 640x360, 0.5 s as a still
        let small = make_clip("merge_play_small.mp4", "320x180", 25, 2.0, "testsrc2", true);
        let parts = vec![probe(&b, &pic).unwrap(), probe(&b, &small).unwrap()];
        let info = combined_info(&parts);
        assert!((info.duration - 2.5).abs() < 0.2, "{}", info.duration);

        let out = tmp("merge_pic_clip.mp4");
        let _ = std::fs::remove_file(&out);
        let mut j = job(Path::new(""), &out, Mode::Video, 0.0, info.duration, None, true);
        j.parts = parts.clone();
        export(&b, &j, &AtomicBool::new(false), &|_| {}).unwrap();
        let got = probe(&b, &out).unwrap();
        assert_eq!((got.width, got.height), (640, 360), "the picture sets the canvas; the clip is fitted into it");
        assert!((got.duration - 2.5).abs() < 0.35, "duration {}", got.duration);
        assert_eq!(got.a_codec.as_deref(), Some("aac"), "the clip's sound survives; the picture contributes silence");

        // Playback from the picture across the join into the clip.
        let (pw, ph) = preview_size(info.width, info.height);
        let mut p = Player::start_merged(
            &b,
            &parts,
            0.2,
            1.2,
            info.width,
            info.height,
            info.fps,
            None,
            Arc::new(|| {}),
        )
        .unwrap();
        // Count what the player decoded rather than what this loop happened to
        // poll: under load the single "newest frame" slot can be overwritten
        // between polls, and a frame that arrived still played.
        let end = std::time::Instant::now() + std::time::Duration::from_secs(15);
        let mut seen = 0;
        while p.decoded() < 24 && std::time::Instant::now() < end {
            if let Some((w, h, data)) = p.take_frame() {
                assert_eq!((w, h), (pw, ph));
                assert!(data.iter().any(|&x| x != 0), "a frame was entirely black");
                seen += 1;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        let decoded = p.decoded();
        p.stop();
        assert!(decoded >= 24, "only {decoded} frames came out of the merge across its join");
        assert!(seen >= 1, "no frame was ever taken for checking");
    }

    #[test]
    fn a_merge_becomes_a_gif() {
        let b = bins();
        let a = make_clip("merge_gif_a.mp4", "640x360", 30, 2.0, "testsrc2", true);
        let c = make_clip("merge_gif_c.mp4", "320x180", 25, 2.0, "smptebars", true);
        let parts = vec![probe(&b, &a).unwrap(), probe(&b, &c).unwrap()];
        let out = tmp("merge.gif");
        let _ = std::fs::remove_file(&out);
        // 1.0..2.5: one second from the first part and half a second from the second.
        let mut j = job(Path::new(""), &out, Mode::Gif, 1.0, 1.5, None, true);
        j.parts = parts;
        j.gif = Some(GifOpts { fps: 10, width: 160, height: 90, colors: 32 });
        export(&b, &j, &AtomicBool::new(false), &|_| {}).unwrap();

        let got = probe(&b, &out).unwrap();
        assert_eq!(got.v_codec, "gif");
        assert_eq!((got.width, got.height), (160, 90));
        assert!(got.a_codec.is_none());
        assert!((got.duration - 1.5).abs() < 0.3, "duration {}", got.duration);
        assert!(!palette_for(&out).exists(), "the palette scratch file was left behind");
    }

    /// The sound alone from a merge: the clip's track and silence where the
    /// picture is, joined into one track that spans the trim.
    #[test]
    fn a_merge_gives_up_its_sound_as_one_track() {
        let b = bins();
        let a = make_clip("merge_aud_a.mp4", "640x360", 30, 2.0, "testsrc2", true);
        let pic = make_still(false);
        let parts = vec![probe(&b, &a).unwrap(), probe(&b, &pic).unwrap()];
        let out = tmp("merge_audio.m4a");
        let _ = std::fs::remove_file(&out);
        // 1.5..2.2: half a second of the clip's sound, then 0.2 s of silence.
        let mut j = job(Path::new(""), &out, Mode::Audio, 1.5, 0.7, None, true);
        j.parts = parts;
        export(&b, &j, &AtomicBool::new(false), &|_| {}).unwrap();

        let d = dump(&b, &out);
        assert!(d.contains("codec_name=aac"), "{d}");
        assert!(!d.contains("codec_type=video"), "an audio-only export has no picture: {d}");
        let dur: f64 = d.lines()
            .filter_map(|l| l.trim().strip_prefix("duration="))
            .filter_map(|v| v.parse::<f64>().ok())
            .fold(0.0, f64::max);
        assert!((dur - 0.7).abs() < 0.2, "duration {dur} in\n{d}");
    }

    /// A merged video follows the controls like any other: the crop lands on
    /// the joined canvas, keeping the sound off writes no track, and stripping
    /// the tags works beside the filter graph.
    #[test]
    fn a_merged_export_honours_crop_silence_and_metadata_off() {
        let b = bins();
        let a = make_clip("merge_opt_a.mp4", "640x360", 30, 2.0, "testsrc2", true);
        let c = make_clip("merge_opt_c.mp4", "320x180", 25, 2.0, "smptebars", true);
        let parts = vec![probe(&b, &a).unwrap(), probe(&b, &c).unwrap()];
        let out = tmp("merge_opts.mp4");
        let _ = std::fs::remove_file(&out);
        let mut j = job(Path::new(""), &out, Mode::Video, 0.0, 2.0, Some((320, 180, 160, 90)), false);
        j.parts = parts;
        j.keep_audio = false;
        export(&b, &j, &AtomicBool::new(false), &|_| {}).unwrap();

        let got = probe(&b, &out).unwrap();
        assert_eq!((got.width, got.height), (320, 180), "the crop is cut from the merged canvas");
        assert!(got.a_codec.is_none(), "Keep audio off writes no track: {:?}", got.a_codec);
        let d = dump(&b, &out);
        let tags: String = d
            .lines()
            .filter(|l| l.to_ascii_lowercase().starts_with("tag:"))
            .collect::<Vec<_>>()
            .join("\n");
        for needle in ["lavf", "lavc", "libx264"] {
            assert!(!tags.to_ascii_lowercase().contains(needle), "found {needle} in tags:\n{tags}");
        }
        let bytes = std::fs::read(&out).unwrap();
        assert!(!bytes.windows(11).any(|w| w == b"x264 - core"), "the x264 SEI is still present");
    }

    /// The output volume reaches a merged file too: its gain goes into the
    /// filter graph (a simple `-af` cannot sit beside a complex graph), for a
    /// video export and for the sound-only export alike.
    #[test]
    fn a_merged_export_applies_the_volume_gain() {
        let b = bins();
        let a = make_clip("merge_vol_a.mp4", "640x360", 30, 2.0, "testsrc2", true);
        let c = make_clip("merge_vol_c.mp4", "320x180", 25, 2.0, "smptebars", true);
        let parts = vec![probe(&b, &a).unwrap(), probe(&b, &c).unwrap()];
        let mean = |name: &str, gain: Option<f64>, mode: Mode, ext: &str| -> f64 {
            let out = tmp(name);
            let _ = std::fs::remove_file(&out);
            let mut j = job(Path::new(""), &out, mode, 0.0, 2.0, None, true);
            j.parts = parts.clone();
            j.volume = gain;
            export(&b, &j, &AtomicBool::new(false), &|_| {}).unwrap();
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
                .unwrap_or_else(|| panic!("{name} ({ext}): volumedetect said nothing useful:\n{text}"));
            line.split("mean_volume:").nth(1).unwrap().trim().trim_end_matches(" dB").parse::<f64>().unwrap()
        };
        let plain = mean("merge_vol_plain.mp4", None, Mode::Video, "mp4");
        let half = mean("merge_vol_half.mp4", Some(0.5), Mode::Video, "mp4");
        let double = mean("merge_vol_double.mp4", Some(2.0), Mode::Video, "mp4");
        assert!((plain - half - 6.02).abs() < 1.5, "video at half: {plain:.2} -> {half:.2} dB");
        assert!((double - plain - 6.02).abs() < 1.5, "video at double: {plain:.2} -> {double:.2} dB");

        let a_plain = mean("merge_vol_plain.m4a", None, Mode::Audio, "m4a");
        let a_half = mean("merge_vol_half.m4a", Some(0.5), Mode::Audio, "m4a");
        assert!((a_plain - a_half - 6.02).abs() < 1.5, "sound-only at half: {a_plain:.2} -> {a_half:.2} dB");
    }

    /// The preview's sound for a merge: one PCM stream across the join, from
    /// the clip and the silence that stands in for the picture.
    #[test]
    fn the_sound_of_a_merge_decodes_as_one_pcm_stream() {
        let b = bins();
        let a = make_clip("merge_pcm_a.mp4", "640x360", 30, 2.0, "testsrc2", true);
        let pic = make_still(false);
        let parts = vec![probe(&b, &a).unwrap(), probe(&b, &pic).unwrap()];
        // 0.5..1.5: half a second of the clip's sound, half a second of silence.
        let args = merged_pcm_args(&parts, 0.5, 1.5, 48_000, 0.0).unwrap();
        let out = Command::new(&b.ffmpeg).args(&args).stdin(Stdio::null()).output().unwrap();
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        let want = 48_000usize * 4; // one second of 16-bit stereo
        let got = out.stdout.len();
        assert!(got.abs_diff(want) < 4096, "expected about {want} PCM bytes, got {got}");
        assert!(out.stdout.iter().any(|&x| x != 0), "the first half should carry the tone");
    }

    /// With nothing cut or cropped the picture is still copied - only the
    /// sound is written again, because it now comes from a mix.
    #[test]
    fn a_bed_forces_only_the_sound_to_be_written_again() {
        let b = bins();
        let src = make_video(); // 12 s
        let song = make_audio("music_remux.mp3", 3.0);
        let out = tmp("bed_remux.mp4");
        let _ = std::fs::remove_file(&out);
        let mut j = job(&src, &out, Mode::Remux, 0.0, 12.0, None, true);
        j.music = Some(bed(&[&song], 0.0, 1.0, false, 50.0, true));
        let a = joined(&build_args(&j).unwrap());
        assert!(a.contains("-c:v copy"), "the picture is copied: {a}");
        assert!(a.contains("-c:a aac"), "the sound is written again: {a}");
        export(&b, &j, &AtomicBool::new(false), &|_| {}).unwrap();
        let info = probe(&b, &out).unwrap();
        assert!((info.duration - 12.0).abs() < 0.4, "duration {}", info.duration);
        assert!(info.a_codec.is_some());
    }

    /// A music bed under a video is mixed into the export: the file keeps the
    /// picture's length, still has its sound, and the bed comes from a second
    /// input that was never joined to disk.
    #[test]
    fn a_music_bed_is_mixed_under_the_video() {
        let b = bins();
        let src = make_video(); // 12 s, with sound
        let song = make_audio("music_3s.mp3", 3.0);
        let out = tmp("bed_mix.mp4");
        let _ = std::fs::remove_file(&out);
        let mut j = job(&src, &out, Mode::Video, 2.0, 4.0, None, true);
        j.music = Some(bed(&[&song], 0.5, 0.5, false, 50.0, true));

        export(&b, &j, &AtomicBool::new(false), &|_| {}).unwrap();
        let info = probe(&b, &out).unwrap();
        assert!((info.duration - 4.0).abs() < 0.3, "duration {}", info.duration);
        assert_eq!(info.a_codec.as_deref(), Some("aac"), "the mix is written as AAC");
        let o = Command::new(&b.ffmpeg)
            .args(["-v", "info", "-i"])
            .arg(&out)
            .args(["-af", "volumedetect", "-f", "null", "-"])
            .output()
            .unwrap();
        let text = String::from_utf8_lossy(&o.stderr).to_string();
        assert!(text.contains("mean_volume"), "the mixed file is not silent:\n{text}");
    }

    /// With the file's own sound muted, the bed is the only sound, and the
    /// file still comes out with an audio track.
    #[test]
    fn music_alone_is_written_when_the_original_is_dropped() {
        let b = bins();
        let src = make_video();
        let song = make_audio("music_alone.mp3", 5.0);
        let out = tmp("bed_alone.mp4");
        let _ = std::fs::remove_file(&out);
        let mut j = job(&src, &out, Mode::Video, 0.0, 2.0, None, true);
        j.keep_audio = false;
        j.music = Some(bed(&[&song], 0.0, 0.0, false, 100.0, false));
        export(&b, &j, &AtomicBool::new(false), &|_| {}).unwrap();
        let info = probe(&b, &out).unwrap();
        assert!(info.a_codec.is_some(), "the added audio is the sound");
        assert!((info.duration - 2.0).abs() < 0.3, "duration {}", info.duration);
    }

    /// Audio longer than the video is cut to fit: the output is as long as the
    /// trim, not as long as the song.
    #[test]
    fn a_long_music_bed_is_cut_to_the_video() {
        let b = bins();
        let src = make_clip("bed_short.mp4", "320x180", 30, 2.0, "testsrc2", true);
        let song = make_audio("music_long.mp3", 20.0);
        let out = tmp("bed_cut.mp4");
        let _ = std::fs::remove_file(&out);
        let mut j = job(&src, &out, Mode::Video, 0.0, 2.0, None, true);
        j.music = Some(bed(&[&song], 0.0, 0.0, false, 100.0, false));
        export(&b, &j, &AtomicBool::new(false), &|_| {}).unwrap();
        let info = probe(&b, &out).unwrap();
        assert!((info.duration - 2.0).abs() < 0.3, "20 s of music over 2 s of video: {}", info.duration);
    }

    /// Two songs crossfade into each other, and the bed is still padded or cut
    /// to the video's length.
    #[test]
    fn two_songs_crossfade_into_one_bed() {
        let b = bins();
        let src = make_video();
        let one = make_audio("music_x1.mp3", 3.0);
        let two = make_audio("music_x2.mp3", 3.0);
        let out = tmp("bed_xfade.mp4");
        let _ = std::fs::remove_file(&out);
        let mut j = job(&src, &out, Mode::Video, 0.0, 4.0, None, true);
        j.music = Some(bed(&[&one, &two], 0.2, 0.2, true, 80.0, false));
        export(&b, &j, &AtomicBool::new(false), &|_| {}).unwrap();
        let info = probe(&b, &out).unwrap();
        assert!((info.duration - 4.0).abs() < 0.3, "duration {}", info.duration);
        assert!(info.a_codec.is_some());
    }

    /// The bed works on a merged timeline too: the parts and the songs all go
    /// through the one graph.
    #[test]
    fn a_music_bed_reaches_a_merged_video() {
        let b = bins();
        let a = make_clip("bed_merge_a.mp4", "640x360", 30, 2.0, "testsrc2", true);
        let c = make_clip("bed_merge_c.mp4", "320x180", 25, 2.0, "smptebars", true);
        let song = make_audio("bed_merge_song.mp3", 5.0);
        let parts = vec![probe(&b, &a).unwrap(), probe(&b, &c).unwrap()];
        let out = tmp("bed_merge.mp4");
        let _ = std::fs::remove_file(&out);
        let mut j = job(Path::new(""), &out, Mode::Video, 0.0, 3.0, None, true);
        j.parts = parts;
        j.music = Some(bed(&[&song], 0.3, 0.3, false, 60.0, true));
        export(&b, &j, &AtomicBool::new(false), &|_| {}).unwrap();
        let info = probe(&b, &out).unwrap();
        assert_eq!((info.width, info.height), (640, 360));
        assert!((info.duration - 3.0).abs() < 0.3, "duration {}", info.duration);
        assert_eq!(info.a_codec.as_deref(), Some("aac"));
    }

    /// Extracting the sound of a video with a bed gives the mix, not only the
    /// original track.
    #[test]
    fn a_music_bed_reaches_the_extracted_sound() {
        let b = bins();
        let src = make_video();
        let song = make_audio("music_extract.mp3", 5.0);
        let out = tmp("bed_sound.m4a");
        let _ = std::fs::remove_file(&out);
        let mut j = job(&src, &out, Mode::Audio, 0.0, 3.0, None, true);
        j.music = Some(bed(&[&song], 0.0, 0.0, false, 70.0, false));
        export(&b, &j, &AtomicBool::new(false), &|_| {}).unwrap();
        let d = dump(&b, &out);
        assert!(d.contains("codec_name=aac"), "{d}");
        let dur: f64 = d
            .lines()
            .filter_map(|l| l.trim().strip_prefix("duration="))
            .filter_map(|v| v.parse::<f64>().ok())
            .fold(0.0, f64::max);
        assert!((dur - 3.0).abs() < 0.3, "duration {dur} in\n{d}");
    }

    /// The preview's two sound sources decode on their own: the original from
    /// where playback is, and the bed from its matching place, for as long as
    /// the playback lasts.
    #[test]
    fn the_preview_sources_decode_as_pcm_on_their_own() {
        let b = bins();
        let src = make_video();
        let song = make_audio("music_preview.mp3", 4.0);
        let m = bed(&[&song], 0.0, 0.0, false, 50.0, true);

        // The original: two seconds of a 12 s clip.
        let args = pcm_source_args(None, &src, 2.0, 4.0, 48_000, 0.0).unwrap();
        let out = Command::new(&b.ffmpeg).args(&args).stdin(Stdio::null()).output().unwrap();
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        let want = 96_000usize * 4;
        assert!(out.stdout.len().abs_diff(want) < 8192, "original: expected about {want}, got {}", out.stdout.len());
        assert!(out.stdout.iter().any(|&x| x != 0));

        // The bed: from 2 s in, to the end of a 4 s bed - two seconds too.
        let args = bed_pcm_args(&m, 2.0, 4.0, 48_000);
        let out = Command::new(&b.ffmpeg).args(&args).stdin(Stdio::null()).output().unwrap();
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        assert!(out.stdout.len().abs_diff(want) < 8192, "bed: expected about {want}, got {}", out.stdout.len());
        assert!(out.stdout.iter().any(|&x| x != 0));
    }

    /// Mean volume of one range of a file, in dB, as `volumedetect` reports it.
    fn mean_volume(b: &Bins, path: &Path, range: &str) -> f64 {
        let o = Command::new(&b.ffmpeg)
            .args(["-v", "info", "-i"])
            .arg(path)
            .args(["-af", &format!("atrim={range},volumedetect"), "-f", "null", "-"])
            .output()
            .unwrap();
        let text = String::from_utf8_lossy(&o.stderr).to_string();
        text.lines()
            .find(|l| l.contains("mean_volume"))
            .unwrap_or_else(|| panic!("no mean volume for {range}:\n{text}"))
            .split("mean_volume:")
            .nth(1)
            .unwrap()
            .trim()
            .trim_end_matches(" dB")
            .parse()
            .unwrap()
    }

    /// A fade is really in the file: the first moments of a faded bed are
    /// quieter than its middle.
    #[test]
    fn a_long_fade_is_quieter_at_the_start_than_in_the_middle() {
        let b = bins();
        let src = make_clip("bed_fade_src.mp4", "320x180", 30, 6.0, "testsrc2", true);
        let song = make_audio("music_fade.mp3", 6.0);
        let out = tmp("bed_fade.m4a");
        let _ = std::fs::remove_file(&out);
        let mut j = job(&src, &out, Mode::Audio, 0.0, 6.0, None, true);
        j.music = Some(bed(&[&song], 2.0, 2.0, false, 100.0, false));
        export(&b, &j, &AtomicBool::new(false), &|_| {}).unwrap();

        let head = mean_volume(&b, &out, "start=0:duration=0.3");
        let middle = mean_volume(&b, &out, "start=2.5:duration=1");
        assert!(middle - head > 3.0, "the fade barely changed anything: head {head:.1} dB, middle {middle:.1} dB");
    }

    /// A sound file's own fade is really in the file too, with no bed involved.
    #[test]
    fn a_sound_file_fades_at_its_ends() {
        let b = bins();
        let song = make_audio("fade_solo.mp3", 6.0);
        let out = tmp("fade_solo.m4a");
        let _ = std::fs::remove_file(&out);
        let mut j = job(&song, &out, Mode::Audio, 0.0, 6.0, None, true);
        j.has_video = false;
        j.fade_in = 2.0;
        j.fade_out = 2.0;
        export(&b, &j, &AtomicBool::new(false), &|_| {}).unwrap();

        let head = mean_volume(&b, &out, "start=0:duration=0.3");
        let middle = mean_volume(&b, &out, "start=2.5:duration=1");
        assert!(middle - head > 3.0, "the fade barely changed anything: head {head:.1} dB, middle {middle:.1} dB");
    }

    /// A bed under a video keeps its fades in the bed's own chain, while a
    /// sound file's fades are on the finished mix: the graph says which.
    #[test]
    fn a_sound_files_fade_is_on_the_mix_and_a_beds_is_on_the_bed() {
        use crate::music::{MusicBed, MusicTrack};
        let m = MusicBed {
            tracks: vec![MusicTrack {
                path: PathBuf::from("song.mp3"),
                duration: 30.0,
                codec: "mp3".to_string(),
                volume: 100.0,
            }],
            fade_in: 1.0,
            fade_out: 1.0,
            crossfade: false,
            crossfade_secs: 0.0,
            volume: 100.0,
            loop_on: false,
        };

        // A sound file with no added audio: the mix is faded ([afade]).
        let mut j = job(Path::new("in.mp3"), Path::new("out.mp3"), Mode::Audio, 0.0, 8.0, None, true);
        j.has_video = false;
        j.fade_in = 1.0;
        j.fade_out = 1.0;
        let a = joined(&build_args(&j).unwrap());
        assert!(a.contains("[afade]"), "the mix is faded: {a}");

        // With added audio, the fades are that audio's, not the mix's - and
        // the same is true under a video.
        for (has_video, mode, name) in [(false, Mode::Audio, "out.m4a"), (true, Mode::Video, "out.mp4")] {
            let mut j = job(Path::new("in.mp4"), Path::new(name), mode, 0.0, 8.0, None, true);
            j.has_video = has_video;
            j.fade_in = 1.0;
            j.fade_out = 1.0;
            j.music = Some(m.clone());
            let a = joined(&build_args(&j).unwrap());
            assert!(!a.contains("[afade]"), "has_video {has_video}: the added audio carries the fades: {a}");
        }
    }

    /// A sound file opens on its own: no picture, its duration and codec -
    /// and the waveform decode reads the whole of it.
    #[test]
    fn a_sound_file_opens_without_a_picture() {
        let b = bins();
        let song = make_audio("solo.mp3", 4.0);
        let info = probe(&b, &song).unwrap();
        assert!(!info.has_video(), "an MP3 has no picture");
        assert_eq!((info.width, info.height), (0, 0));
        assert_eq!(info.a_codec.as_deref(), Some("mp3"));
        assert!((info.duration - 4.0).abs() < 0.2, "duration {}", info.duration);
        assert!(!info.still);

        // The sound alone is written with the trim applied.
        let out = tmp("solo_cut.mp3");
        let _ = std::fs::remove_file(&out);
        let mut j = job(&song, &out, Mode::Audio, 1.0, 2.0, None, true);
        j.has_audio = true;
        export(&b, &j, &AtomicBool::new(false), &|_| {}).unwrap();
        let d = dump(&b, &out);
        assert!(d.contains("codec_name=mp3"), "{d}");
        let dur: f64 = d
            .lines()
            .filter_map(|l| l.trim().strip_prefix("duration="))
            .filter_map(|v| v.parse::<f64>().ok())
            .fold(0.0, f64::max);
        assert!((dur - 2.0).abs() < 0.2, "duration {dur}");

        // The waveform decode: mono 1 kHz 16-bit PCM for the whole file.
        let args = wave_args(None, &song, info.duration, 0.0).unwrap();
        let o = Command::new(&b.ffmpeg).args(&args).stdin(Stdio::null()).output().unwrap();
        assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
        let want = (info.duration * 1000.0 * 2.0) as usize;
        assert!(o.stdout.len().abs_diff(want) < 10_000, "expected about {want} bytes, got {}", o.stdout.len());
        let w = crate::waveform::from_pcm(&o.stdout, 200);
        assert_eq!(w.len(), 200);
        assert!(w.iter().any(|&(lo, hi)| hi > 0.1 || lo < -0.1), "a sine should show peaks");
    }

    /// Two sounds merge into one sound: no picture at all, and the export is
    /// the joined track.
    #[test]
    fn merging_sounds_joins_them_without_a_picture() {
        let b = bins();
        let one = make_audio("join1.mp3", 2.0);
        let two = make_audio("join2.mp3", 1.0);
        let parts = vec![probe(&b, &one).unwrap(), probe(&b, &two).unwrap()];
        let info = combined_info(&parts);
        assert!(!info.has_video());
        assert!((info.duration - 3.0).abs() < 0.2, "{}", info.duration);

        let out = tmp("joined.m4a");
        let _ = std::fs::remove_file(&out);
        let mut j = job(Path::new(""), &out, Mode::Audio, 0.0, info.duration, None, true);
        j.parts = parts;
        export(&b, &j, &AtomicBool::new(false), &|_| {}).unwrap();
        let d = dump(&b, &out);
        assert!(d.contains("codec_name=aac"), "{d}");
        let dur: f64 = d
            .lines()
            .filter_map(|l| l.trim().strip_prefix("duration="))
            .filter_map(|v| v.parse::<f64>().ok())
            .fold(0.0, f64::max);
        assert!((dur - 3.0).abs() < 0.3, "duration {dur}");
    }

    /// A crossfade between main sound files overlaps them, so the joined
    /// sound is shorter by one crossfade per join - and the export writes it.
    #[test]
    fn a_crossfade_between_main_sounds_shortens_the_join() {
        let b = bins();
        let one = make_audio("xf1.mp3", 2.0);
        let two = make_audio("xf2.mp3", 2.0);
        let parts = vec![probe(&b, &one).unwrap(), probe(&b, &two).unwrap()];

        // The decoded join is 3 s, not 4.
        let args = merged_pcm_args(&parts, 0.0, 3.0, 48_000, 1.0).unwrap();
        let o = Command::new(&b.ffmpeg).args(&args).stdin(Stdio::null()).output().unwrap();
        assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
        let want = 144_000usize * 4; // 3 s of 16-bit stereo
        assert!(o.stdout.len().abs_diff(want) < 8192, "expected about {want} bytes, got {}", o.stdout.len());

        // And the export of a 3 s job over the two parts.
        let out = tmp("xf_join.m4a");
        let _ = std::fs::remove_file(&out);
        let mut j = job(Path::new(""), &out, Mode::Audio, 0.0, 3.0, None, true);
        j.parts = parts;
        j.main_crossfade = 1.0;
        export(&b, &j, &AtomicBool::new(false), &|_| {}).unwrap();
        let d = dump(&b, &out);
        assert!(d.contains("codec_name=aac"), "{d}");
        let dur: f64 = d
            .lines()
            .filter_map(|l| l.trim().strip_prefix("duration="))
            .filter_map(|v| v.parse::<f64>().ok())
            .fold(0.0, f64::max);
        assert!((dur - 3.0).abs() < 0.3, "duration {dur}");
    }

    /// Each added file has its own level, under the row's master volume, and
    /// the level is really in the written sound.
    #[test]
    fn a_tracks_own_volume_scales_it_in_the_bed() {
        let b = bins();
        let one = make_audio("vol_a.mp3", 2.0);
        let two = make_audio("vol_b.mp3", 2.0);
        let mut m = bed(&[&one, &two], 0.0, 0.0, false, 100.0, false);
        m.tracks[1].volume = 25.0;

        let out = tmp("bed_levels.m4a");
        let _ = std::fs::remove_file(&out);
        let mut j = job(&one, &out, Mode::Audio, 0.0, 4.0, None, true);
        j.has_audio = false; // the bed is the only sound
        j.music = Some(m);
        export(&b, &j, &AtomicBool::new(false), &|_| {}).unwrap();

        let first = mean_volume(&b, &out, "start=0.2:duration=1");
        let second = mean_volume(&b, &out, "start=2.5:duration=1");
        assert!(
            first - second > 9.0,
            "a quarter level should be about 12 dB down: first {first:.1} dB, second {second:.1} dB"
        );
    }

    /// A JPEG says it lasts one frame (0.04 s) - it is still a picture, not a
    /// blink of video.
    #[test]
    fn a_jpeg_is_a_picture_though_it_reports_a_duration() {
        let b = bins();
        let png = make_still(false);
        let jpg = tmp("still.jpg");
        let st = Command::new(&b.ffmpeg).args(["-v", "error", "-y", "-i"]).arg(&png).arg(&jpg).status().unwrap();
        assert!(st.success());
        let info = probe(&b, &jpg).unwrap();
        assert!(info.still, "a JPEG is a picture, duration {}", info.duration);
        assert_eq!(info.duration, STILL_SECONDS);
        assert!(info.has_video());
    }

    /// Two frames are already a moving picture, not a slide: only a blink of a
    /// duration with an image extension is a picture.
    #[test]
    fn a_two_frame_gif_stays_a_video() {
        let b = bins();
        let p = tmp("two_frames.gif");
        let st = Command::new(&b.ffmpeg)
            .args(["-v", "error", "-y", "-f", "lavfi", "-i", "testsrc2=size=160x90:rate=25", "-frames:v", "2"])
            .arg(&p)
            .status()
            .unwrap();
        assert!(st.success());
        let info = probe(&b, &p).unwrap();
        assert!(!info.still, "two frames at 25 fps is 0.08 s of video, not a slide");
    }

    /// Only the image2 demuxer takes a frame rate: a GIF or a WebP is a movie
    /// container of its own and rejects the option, which would stop its
    /// first frame from being read at all.
    #[test]
    fn only_image2_takes_a_frame_rate() {
        let joined = |p: &str| {
            still_input_args(Path::new(p))
                .iter()
                .map(|a| a.to_string_lossy().to_string())
                .collect::<Vec<_>>()
                .join(" ")
        };
        assert_eq!(joined("a.png"), "-framerate 30");
        assert_eq!(joined("a.JPG"), "-framerate 30");
        assert_eq!(joined("a.gif"), "");
        assert_eq!(joined("a.webp"), "");
    }

    /// A picture whose container does not say its size is measured from one
    /// decoded frame.
    #[test]
    fn a_pictures_size_can_come_from_a_decoded_frame() {
        let b = bins();
        let p = make_still(false); // 640x360
        assert_eq!(decoded_size(&b, &p), Some((640, 360)));
        let junk = tmp("no_picture.png");
        std::fs::write(&junk, b"nothing").unwrap();
        assert_eq!(decoded_size(&b, &junk), None);
    }

    /// A picture is only taken when a frame really comes out of it: a file
    /// that ffprobe reads but ffmpeg cannot decode would break the timing
    /// later without saying why.
    #[test]
    fn a_picture_is_only_taken_when_a_frame_decodes() {
        let b = bins();
        assert!(can_decode_picture(&b, &make_still(false)));
        let junk = tmp("not_really.png");
        std::fs::write(&junk, b"this is not a picture").unwrap();
        assert!(!can_decode_picture(&b, &junk));
    }

    /// Each vendor names its quality its own way; the numbers are not
    /// comparable between them, so each gets its own argument.
    #[test]
    fn each_vendor_names_its_quality_its_own_way() {
        let h = |kind| HwEncoder { name: "hevc_x", kind };
        assert!(h(HwKind::Nvenc).video_args(23).join(" ").contains("-cq 23"));
        assert!(h(HwKind::Qsv).video_args(23).join(" ").contains("-global_quality 23"));
        assert!(h(HwKind::Amf).video_args(23).join(" ").contains("-qp_i 23"));
        assert!(h(HwKind::Mf).video_args(23).join(" ").contains("hevc_x"));
        for kind in [HwKind::Nvenc, HwKind::Qsv, HwKind::Amf, HwKind::Mf] {
            let a = h(kind).video_args(18).join(" ");
            assert!(a.starts_with("-c:v hevc_x"), "{a}");
        }
    }

    /// With the GPU box ticked the picture is written as HEVC by the card -
    /// where one answers. The software path stays the default everywhere.
    #[test]
    fn the_gpu_encoder_writes_hevc_when_it_is_there() {
        let b = bins();
        let Some(hw) = hw_encoder(&b) else { return }; // not every machine has one
        let src = make_video();
        let out = tmp("gpu.mp4");
        let _ = std::fs::remove_file(&out);
        let mut j = job(&src, &out, Mode::Video, 0.0, 2.0, None, true);
        j.hw = Some(hw);
        let args = joined(&build_args(&j).unwrap());
        assert!(args.contains("-hwaccel auto"), "the GPU switch also decodes on it: {args}");
        export(&b, &j, &AtomicBool::new(false), &|_| {}).unwrap();
        let info = probe(&b, &out).unwrap();
        assert_eq!(info.v_codec, "hevc", "the hardware encoder wrote {}", info.v_codec);
        assert!((info.duration - 2.0).abs() < 0.3, "duration {}", info.duration);
    }

    /// A smaller output is written at the size asked for, ratio kept.
    #[test]
    fn a_smaller_output_is_written_at_the_size_asked() {
        let b = bins();
        let src = make_video(); // 640x360
        let out = tmp("small.mp4");
        let _ = std::fs::remove_file(&out);
        let mut j = job(&src, &out, Mode::Video, 0.0, 2.0, None, true);
        j.scale_to = Some((320, 180));
        export(&b, &j, &AtomicBool::new(false), &|_| {}).unwrap();
        let info = probe(&b, &out).unwrap();
        assert_eq!((info.width, info.height), (320, 180));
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
        let a = joined(&build_args(&j).unwrap());
        assert!(a.contains("-c copy"), "the picture should still be copied: {a}");
        assert!(a.contains("-c:a aac"), "{a}");
        assert!(a.contains("-af volume=0.5"), "{a}");
        assert!(a.contains("-b:a 192k"), "{a}");

        // FLAC is lossless, so there is no bitrate to ask for.
        let mut j = job(src, Path::new("sound.flac"), Mode::Audio, 0.0, 5.0, None, true);
        j.volume = Some(1.5);
        let a = joined(&build_args(&j).unwrap());
        assert!(a.contains("-c:a flac"), "{a}");
        assert!(a.contains("-af volume=1.5"), "{a}");
        assert!(!a.contains("-b:a"), "FLAC has no bitrate: {a}");

        // MP3 keeps the quality step's bitrate.
        let mut j = job(src, Path::new("sound.mp3"), Mode::Audio, 0.0, 5.0, None, true);
        j.volume = Some(2.0);
        j.audio_kbps = Some(128);
        let a = joined(&build_args(&j).unwrap());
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
        assert!(copy_compat(&i, "mp4", true).is_some());
        assert!(copy_compat(&i, "mkv", true).is_none());
        i.v_codec = "h264".into();
        assert!(copy_compat(&i, "mp4", true).is_none());

        // AV1 with Opus is the pair that made a file look uncopyable: the video
        // is fine as it is, and the audio is converted to AAC, so nothing here
        // should stop the save.
        i.v_codec = "av1".into();
        i.a_codec = Some("opus".into());
        assert!(copy_compat(&i, "mp4", true).is_none(), "av1/opus into mp4 is handled");
        assert!(audio_needs_aac(&i, "mp4"), "and that is what handles it");
        assert!(!audio_needs_aac(&i, "mkv"), "MKV keeps Opus as it is");

        // Audio nothing can rescue still has to be refused...
        i.a_codec = Some("wmav2".into());
        assert!(copy_compat(&i, "mp4", true).is_some());
        // ...unless a music bed is added: then the sound is written again and
        // only the picture has to fit.
        assert!(copy_compat(&i, "mp4", false).is_none());
    }
}
