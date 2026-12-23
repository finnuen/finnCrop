use crate::audio;
use crate::crop::{self, Aspect, CropRect, Handle};
use crate::ffmpeg::{self, Bins, Job, Mode, VideoInfo};
use crate::music::{MusicBed, MusicTrack};
use crate::settings;
use crate::timeline;
use crate::update;
use crate::version_line;
use eframe::egui::{self, pos2, vec2, Color32, CursorIcon, Pos2, Rect, RichText, Sense, Stroke, Vec2};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::Arc;

const VIDEO_EXTS: &[&str] = &[
    "mp4", "m4v", "mov", "mkv", "webm", "avi", "wmv", "flv", "3gp", "mpg", "mpeg", "ts", "mts", "m2ts", "ogv", "gif",
];

/// What the audio picker offers for the music bed. Any file with an audio
/// stream is accepted - a video can be used for its sound - so "All files" is
/// there too, and whatever is picked is checked with ffprobe.
const AUDIO_EXTS: &[&str] = &[
    "mp3", "m4a", "aac", "wav", "flac", "ogg", "oga", "opus", "wma", "aif", "aiff", "alac", "mka", "ac3", "eac3",
];

/// One press of the up or down arrow, or one notch of the wheel over the box,
/// moves the volume this far, in percent.
const VOLUME_STEP: f32 = 5.0;

/// How far one point of mouse movement turns the volume, in percent: a sixth
/// of a percent, so a whole percent is six pixels of travel and the full
/// 0-200% range takes about 1200 pixels of dragging - three times the travel
/// egui's own drag would ask for, which is what makes a single odd number
/// easy to land on.
const VOLUME_PER_POINT: f32 = 1.0 / 6.0;

/// A smooth wheel reports points rather than notches; this many of them are
/// one notch.
const POINTS_PER_NOTCH: f32 = 50.0;

/// Columns of the drawn waveform: more than any window is wide, so drawing
/// only ever downsamples it.
const WAVE_BINS: usize = 2000;

enum Msg {
    Bins(Result<Bins, String>),
    Probed(u64, Result<Vec<VideoInfo>, String>),
    /// The files picked for the music bed, probed.
    AudioProbed(u64, Result<Vec<MusicTrack>, String>),
    /// The peaks of the open sound file, for the waveform.
    Waveform(u64, Vec<(f32, f32)>),
    Frame(u64, Result<(usize, usize, Vec<u8>), String>),
    Keyframes(u64, Vec<f64>),
    Progress(f32),
    Done(Result<PathBuf, String>),
    /// The start-up question to GitHub, answered.
    Update(update::Checked),
}

/// FFmpeg is prepared on a worker thread: on the first run the two packed
/// binaries have to be written to disk, and a frozen window would look broken.
enum BinsState {
    Preparing,
    Ready(Bins),
    Failed(String),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum OutFormat {
    Same,
    Mp4,
    Mkv,
    Mov,
    Gif,
    /// The sound alone, copied into the container its codec calls for.
    Audio,
    /// The sound alone, re-encoded to MP3.
    Mp3,
}

impl OutFormat {
    fn label(self) -> &'static str {
        match self {
            OutFormat::Same => "Same as source",
            OutFormat::Mp4 => "MP4",
            OutFormat::Mkv => "MKV",
            OutFormat::Mov => "MOV",
            OutFormat::Gif => "GIF",
            OutFormat::Audio => "Extract audio",
            OutFormat::Mp3 => "MP3",
        }
    }

    /// True for the two formats that write the sound and no picture.
    fn is_audio(self) -> bool {
        matches!(self, OutFormat::Audio | OutFormat::Mp3)
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Quality {
    High,
    Medium,
    Small,
}

impl Quality {
    fn label(self) -> &'static str {
        match self {
            Quality::High => "High quality",
            Quality::Medium => "Balanced",
            Quality::Small => "Smaller file",
        }
    }
    fn crf(self) -> u32 {
        match self {
            Quality::High => 18,
            Quality::Medium => 23,
            Quality::Small => 28,
        }
    }

    /// The same three steps as an MP3 bitrate: MP3 has no constant-quality
    /// mode worth exposing, and 320/192/128 covers "keep it", "normal" and
    /// "small enough to send".
    fn mp3_kbps(self) -> u32 {
        match self {
            Quality::High => 320,
            Quality::Medium => 192,
            Quality::Small => 128,
        }
    }

    /// GIF has no bitrate to turn down, so each quality steps the frame rate,
    /// the size and the palette together. `cw`/`ch` are the cropped picture; the
    /// long side is only ever made smaller, never blown up.
    fn gif_opts(self, cw: u32, ch: u32) -> ffmpeg::GifOpts {
        let (fps, max_side, colors) = match self {
            Quality::High => (15, 800.0, 256),
            Quality::Medium => (12, 640.0, 192),
            Quality::Small => (10, 480.0, 128),
        };
        let scale = (max_side / cw.max(ch).max(1) as f64).min(1.0);
        ffmpeg::GifOpts {
            fps,
            width: ((cw as f64 * scale).round() as u32).max(1),
            height: ((ch as f64 * scale).round() as u32).max(1),
            colors,
        }
    }
}

struct Exporting {
    progress: f32,
    cancel: Arc<AtomicBool>,
}

#[derive(Clone)]
enum Notice {
    Info(String),
    Error(String),
    Saved(PathBuf),
}

/// What a confirmation is for: closing the open file, opening another one
/// over it, or opening a set of files (from a drop or the picker) in its place.
#[derive(Clone)]
enum Discard {
    Clear,
    Open,
    Files { paths: Vec<PathBuf>, append: bool },
}

/// How many steps back the undo stack keeps. Each is a few strings and numbers,
/// so this is generous.
const UNDO_MAX: usize = 100;

/// How many parts a video looping to its music may expand to. Each repeat is
/// one more input to ffmpeg, so a very short clip under very long music is
/// capped rather than turned into thousands of them.
const MAX_LOOP_PARTS: usize = 500;

/// Everything an undo brings back: the open file (or files), the sound under
/// it, the trim, the crop and the output choices. The playhead is not in it -
/// it is where the eye is, not the work - and neither are the preview picture,
/// the keyframes or the notices, which are worked out again.
#[derive(Clone, PartialEq)]
struct Snapshot {
    info: Option<VideoInfo>,
    entries: Vec<Entry>,
    music: Vec<MusicTrack>,
    start: f64,
    end: f64,
    crop: CropRect,
    aspect: Aspect,
    format: OutFormat,
    quality: Quality,
    keep_metadata: bool,
    /// Whether the file's own sound is kept. *Mute* on line 0 of the Audio row
    /// turns it off - in the preview and in the save alike.
    keep_audio: bool,
    volume: f32,
    disable_smoothing: bool,
    fade_in: f64,
    fade_out: f64,
    fade_in_on: bool,
    fade_out_on: bool,
    crossfade: bool,
    crossfade_secs: f64,
    loop_music: bool,
    music_volume: f32,
    follow_audio: bool,
    out_height: Option<u32>,
    loop_video: bool,
    base_len: Option<f64>,
}

#[derive(Clone)]
struct Plan {
    mode: Mode,
    cropped: bool,
    trim_changed: bool,
    can_save: bool,
    warn: Option<String>,
    out_ext: String,
    eff_start: f64,
    dur: f64,
    crop_px: Option<(u32, u32, u32, u32)>,
    /// Gain to apply to the sound, when the box under the controls asks for
    /// one. `None` leaves the audio as it is copied or converted.
    volume: Option<f64>,
    /// Geometry and frame rate, when the output is a GIF.
    gif: Option<ffmpeg::GifOpts>,
}

/// A crop-box drag in progress. The box is recomputed from the one it started
/// with every frame, so a slow drag is never rounded away by the snapping and
/// nothing accumulates while the pointer is held down.
#[derive(Clone, Copy)]
struct Drag {
    handle: Handle,
    origin: Pos2,
    rect: CropRect,
}

/// One of the files that make up what is open. With one entry it is the file
/// itself; with several they are merged, in this order, into one video.
#[derive(Clone, PartialEq)]
struct Entry {
    path: PathBuf,
    info: VideoInfo,
}

pub struct App {
    tx: Sender<Msg>,
    rx: Receiver<Msg>,
    bins: BinsState,
    about_open: bool,
    /// A question waiting to be answered before the open video is closed or
    /// replaced, and what it will do when the answer is yes.
    confirm_discard: Option<Discard>,
    /// What the title bar currently says, so it is only updated when it changes.
    title: String,
    gen: u64,
    loading: bool,
    /// How many files the probe in progress is reading (more than one while
    /// a merge list is being opened).
    loading_files: usize,
    info: Option<VideoInfo>,
    /// The files the open video is made of, in order. One is a plain file;
    /// several are merged on the fly by ffmpeg wherever they are read, and the
    /// combined `info` is the single video they form.
    /// The merge order list's entries, and the music bed added under the
    /// video. Both belong to the open file and are cleared with it.
    entries: Vec<Entry>,
    /// Extra audio files under the video, in order.
    music: Vec<MusicTrack>,
    /// Audio dropped together with a video: it is added once that video has
    /// opened, because opening clears the bed.
    pending_audio: Vec<PathBuf>,
    /// The next open is an addition to the list, not a replacement: keep the
    /// music bed that is already there.
    keep_music: bool,
    /// Peaks of the open sound file, one per column, drawn in place of the
    /// picture. `None` while they are being read, or for anything with video.
    waveform: Option<Vec<(f32, f32)>>,
    /// Music row settings. They outlive the file, like format and quality.
    /// The two switches decide whether the fade numbers beside them are used.
    fade_in: f64,
    fade_out: f64,
    fade_in_on: bool,
    fade_out_on: bool,
    crossfade: bool,
    crossfade_secs: f64,
    /// The bed's level in percent, 0..=200. The preview's volume box is a
    /// separate gain, applied after the mix.
    music_volume: f32,
    /// The added files' levels when the running sound was started, so a drag
    /// can scale the bed at once by the ratio to them.
    music_baked: Vec<f32>,
    /// The ratio a track-volume drag is applying on top of the master, or 1.
    live_bed_ratio: f32,
    loop_music: bool,
    /// The video loops until the added audio has played once, and the clip is
    /// as long as that audio. Only one of the two loops is on at a time.
    loop_video: bool,
    /// The clip's length before the video started looping, put back when the
    /// loop is turned off.
    base_len: Option<f64>,
    /// A picture's clip follows the added audio's length.
    follow_audio: bool,
    /// Encode the video with the GPU (HEVC) instead of x264, when the Format
    /// row says so. Remembered between runs.
    gpu: bool,
    /// The output's height when the picture is made smaller, or `None` for the
    /// source's own size. Only ever lowers, keeping the ratio. Remembered.
    out_height: Option<u32>,
    /// The part of a pixel a downscale drag has moved but not yet reached, so
    /// a slow drag still moves the number.
    downscale_frac: f32,
    /// The bed's one-pass length as last seen, so a picture told to follow it
    /// is resized when the bed changes and not every frame.
    bed_len_seen: f64,
    /// A bed setting was changed while the mouse was still down: the sound
    /// restarts when it is let go, rather than at every step of a drag.
    bed_dirty: bool,
    /// Wheel remainder for the Audio row's number boxes, like `volume_notches`
    /// is for the volume box.
    bed_notches: f32,
    texture: Option<egui::TextureHandle>,
    frame_in_flight: bool,
    pending_t: Option<f64>,
    keyframes: Vec<f64>,
    crop: CropRect,
    aspect: Aspect,
    drag: Option<Drag>,
    /// Preview view: 1.0 is the picture fitted to the window, and the wheel
    /// scales it from there; `pan` shifts a zoomed picture.
    zoom: f32,
    pan: Vec2,
    /// Preview only, never the saved file: nearest-neighbour sampling, and the
    /// crop edges land on whole pixels.
    disable_smoothing: bool,
    pos: f64,
    start: f64,
    end: f64,
    keep_metadata: bool,
    keep_audio: bool,
    format: OutFormat,
    quality: Quality,
    export: Option<Exporting>,
    /// Playback, when it is running.
    player: Option<ffmpeg::Player>,
    /// The soundtrack of that playback. Kept apart from the player: sound is
    /// optional and can fail while the picture plays on.
    sound: Option<audio::Sound>,
    /// Whether the saved settings really live on disk. The real window turns
    /// this on; a test window built with `with_ctx` leaves it off, so a test
    /// save never touches `%LOCALAPPDATA%`.
    persist: bool,
    /// What was last written to the settings file, so a change is noticed once
    /// and not rewritten every frame.
    saved: settings::Settings,
    /// How many saves have finished; the number goes after the suggested name
    /// from the second save on. Remembered between runs.
    export_count: u32,
    /// Whether this run asks GitHub whether a newer release exists. Remembered
    /// between runs, and off means no request leaves the machine at all.
    update_on: bool,
    /// What that question found, once it has been answered. `None` means it is
    /// still in flight, or was never asked.
    update: Option<update::Checked>,
    /// The file's own sound in percent, 0..=200, under the master in the Audio row.
    /// The save applies it, re-encoding the sound when it is not 100.
    volume: f32,
    /// The part of a wheel notch that has arrived but not yet filled one: a
    /// smooth wheel sends a few points at a time, and a step should wait for
    /// the rest instead of being rounded away.
    volume_notches: f32,
    /// Where the volume box was drawn last frame. Nothing in the window needs
    /// it; the tests put the pointer over the box with it.
    volume_box: Rect,
    /// Video time the current playback started at, and how many frames it has
    /// shown since: position follows the pictures, not the wall clock.
    play_from: f64,
    play_frames: u64,
    /// Playback of a sound file with no picture: when it started and from
    /// where. The sound is the clock then, and the playhead follows the wall.
    audio_play: Option<(std::time::Instant, f64)>,
    /// The playhead was moved while playing: start again from the new place
    /// as soon as the button is let go.
    resume_after_seek: bool,
    notice: Option<Notice>,
    /// Steps back and forward through the work, and the state as it was at
    /// the end of the last settled frame so a change is noticed once.
    undo: Vec<Snapshot>,
    redo: Vec<Snapshot>,
    current: Option<Snapshot>,
    /// Where the video is drawn on screen and the video-px -> screen scale (set every frame).
    disp: Rect,
    scale: f32,
}

fn fmt_time(t: f64) -> String {
    let t = t.max(0.0);
    let ms = ((t - t.floor()) * 1000.0).round() as u64 % 1000;
    let s = t.floor() as u64;
    format!("{:02}:{:02}:{:02}.{:03}", s / 3600, (s / 60) % 60, s % 60, ms)
}

/// What an `End at` edit means for the list: the lengths to set, as
/// (index, seconds) pairs. The edited slide, and - when the one after it is a
/// slide and `shift_next` is set - that one too, so the switch point moves
/// while the end of the next slide (and everything after it) stays put. A
/// non-slide after it cannot be resized, so the edit stops at its start.
fn end_edit(durations: &[f64], i: usize, t: f64, shift_next: bool) -> Vec<(usize, f64)> {
    if i >= durations.len() {
        return Vec::new();
    }
    let start: f64 = durations[..i].iter().sum();
    let mut end = t.max(start + 0.05);
    if shift_next && i + 1 < durations.len() {
        // The next slide keeps its end: what this one gains, it loses.
        let next_end = start + durations[i] + durations[i + 1];
        end = end.min(next_end - 0.05);
        vec![(i, end - start), (i + 1, next_end - end)]
    } else {
        if i + 1 < durations.len() {
            end = end.min(start + durations[i]);
        }
        vec![(i, end - start)]
    }
}

/// Reads a time typed into a box: plain seconds (`12.5`) or the shapes
/// `fmt_time` writes (`1:02.5`, `1:02:03.250`).
fn parse_time(s: &str) -> Option<f64> {
    let s = s.trim();
    if s.is_empty() {
        return None;
    }
    let parts: Vec<&str> = s.split(':').collect();
    let mut total = 0.0;
    let mut mult = 1.0;
    for part in parts.iter().rev() {
        let v: f64 = part.trim().parse().ok()?;
        total += v * mult;
        mult *= 60.0;
    }
    Some(total)
}

/// A gain as the whole percentage the controls show, for the sentences under
/// them: `1.5` reads as `150%`.
fn pct(gain: f64) -> String {
    format!("{}%", (gain * 100.0).round() as i64)
}

/// Every extension the window can open, in one filter: the picker does not
/// make the user choose between "video", "picture" and "audio" before it knows
/// what they picked - the file itself says what it is.
fn media_exts() -> Vec<&'static str> {
    let mut v: Vec<&'static str> = VIDEO_EXTS.to_vec();
    v.extend_from_slice(ffmpeg::IMAGE_EXTS);
    v.extend_from_slice(AUDIO_EXTS);
    v.sort_unstable();
    v.dedup();
    v
}

fn pick_video() -> Option<PathBuf> {
    let media = media_exts();
    rfd::FileDialog::new()
        .add_filter("Media", &media)
        .add_filter("All files", &["*"])
        .pick_file()
}

/// Several files at once, for merging after what is open (or for opening
/// several together when nothing is).
fn pick_videos() -> Option<Vec<PathBuf>> {
    let media = media_exts();
    rfd::FileDialog::new()
        .add_filter("Media", &media)
        .add_filter("All files", &["*"])
        .pick_files()
}

/// The files for the music bed. Several at once are added in the order
/// picked.
fn pick_audio() -> Option<Vec<PathBuf>> {
    rfd::FileDialog::new()
        .add_filter("Audio", AUDIO_EXTS)
        .add_filter("All files", &["*"])
        .pick_files()
}

fn is_audio_path(p: &Path) -> bool {
    p.extension()
        .and_then(|e| e.to_str())
        .map(|e| e.to_ascii_lowercase())
        .is_some_and(|e| AUDIO_EXTS.contains(&e.as_str()))
}

fn reveal(path: &Path) {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        let _ = std::process::Command::new("explorer")
            .raw_arg(format!("/select,\"{}\"", path.display()))
            .spawn();
    }
    #[cfg(not(windows))]
    {
        if let Some(p) = path.parent() {
            let _ = std::process::Command::new("xdg-open").arg(p).spawn();
        }
    }
}

impl App {
    pub fn new(cc: &eframe::CreationContext<'_>) -> Self {
        let mut app = Self::with_ctx(&cc.egui_ctx);
        // The settings that are remembered from the last run. Tests build the
        // window through `with_ctx`, so they never touch the real file, and the
        // check below is only ever started by the real program: a test run must
        // not go asking GitHub questions.
        app.apply_settings(settings::Settings::load());
        app.persist = true;
        if app.update_on {
            app.start_update_check(&cc.egui_ctx);
        }
        app
    }

    /// Takes every remembered choice into the window.
    fn apply_settings(&mut self, s: settings::Settings) {
        self.update_on = s.update_on;
        self.export_count = s.export_count.max(1);
        self.volume = s.volume;
        self.keep_metadata = s.keep_metadata;
        self.keep_audio = s.keep_audio;
        self.disable_smoothing = s.disable_smoothing;
        self.crossfade = s.crossfade;
        self.fade_in = s.fade_in;
        self.fade_out = s.fade_out;
        self.fade_in_on = s.fade_in_on;
        self.fade_out_on = s.fade_out_on;
        self.crossfade_secs = s.crossfade_secs;
        self.loop_music = s.loop_music;
        self.loop_video = s.loop_video;
        self.music_volume = s.music_volume;
        self.follow_audio = s.follow_audio;
        self.gpu = s.gpu;
        self.out_height = if s.out_height > 0 { Some(s.out_height) } else { None };
        self.saved = s;
    }

    /// What the window would remember right now.
    fn current_settings(&self) -> settings::Settings {
        settings::Settings {
            update_on: self.update_on,
            export_count: self.export_count.max(1),
            volume: self.volume,
            keep_metadata: self.keep_metadata,
            keep_audio: self.keep_audio,
            disable_smoothing: self.disable_smoothing,
            crossfade: self.crossfade,
            fade_in: self.fade_in,
            fade_out: self.fade_out,
            fade_in_on: self.fade_in_on,
            fade_out_on: self.fade_out_on,
            crossfade_secs: self.crossfade_secs,
            loop_music: self.loop_music,
            loop_video: self.loop_video,
            music_volume: self.music_volume,
            follow_audio: self.follow_audio,
            gpu: self.gpu,
            out_height: self.out_height.unwrap_or(0),
        }
    }

    /// Writes the remembered choices. Only the real window does this; a test
    /// window leaves the user's settings file alone.
    fn save_settings(&mut self) {
        if self.persist {
            let s = self.current_settings();
            s.save();
            self.saved = s;
        }
    }

    /// Writes the choices once they have settled: a change is saved on the
    /// next frame, and never in the middle of a drag, so dragging a number
    /// does not write the file at every pixel.
    fn persist_if_changed(&mut self, ctx: &egui::Context) {
        if !self.persist {
            return;
        }
        let now = self.current_settings();
        if now != self.saved && !ctx.input(|i| i.pointer.any_down()) {
            now.save();
            self.saved = now;
        }
    }

    /// Asks GitHub, on a thread of its own, whether a newer release exists. The
    /// window is drawn meanwhile; the answer arrives as a message.
    fn start_update_check(&mut self, ctx: &egui::Context) {
        let (tx, ctx) = (self.tx.clone(), ctx.clone());
        std::thread::spawn(move || {
            let found = update::check(crate::VERSION);
            let _ = tx.send(Msg::Update(found));
            // The link appears when this lands, without waiting for the pointer
            // to move over the window.
            ctx.request_repaint();
        });
    }

    fn with_ctx(ctx: &egui::Context) -> Self {
        ctx.set_visuals(egui::Visuals::dark());
        let (tx, rx) = channel();
        let mut app = Self {
            tx,
            rx,
            bins: BinsState::Preparing,
            about_open: false,
            confirm_discard: None,
            title: version_line(),
            gen: 0,
            loading: false,
            loading_files: 0,
            info: None,
            entries: Vec::new(),
            music: Vec::new(),
            pending_audio: Vec::new(),
            keep_music: false,
            waveform: None,
            fade_in: 0.0,
            fade_out: 0.0,
            fade_in_on: true,
            fade_out_on: true,
            crossfade: false,
            crossfade_secs: 1.0,
            music_volume: 100.0,
            music_baked: Vec::new(),
            live_bed_ratio: 1.0,
            loop_music: false,
            loop_video: false,
            base_len: None,
            follow_audio: false,
            gpu: false,
            out_height: None,
            downscale_frac: 0.0,
            bed_len_seen: 0.0,
            bed_dirty: false,
            bed_notches: 0.0,
            texture: None,
            frame_in_flight: false,
            pending_t: None,
            keyframes: Vec::new(),
            crop: CropRect::full(1.0, 1.0),
            aspect: Aspect::Free,
            drag: None,
            zoom: 1.0,
            pan: Vec2::ZERO,
            // Whole pixels by default: a crop is easier to place on the grid
            // the picture actually has, and the edges then land on it too.
            disable_smoothing: true,
            pos: 0.0,
            start: 0.0,
            end: 0.0,
            keep_metadata: true,
            keep_audio: true,
            format: OutFormat::Same,
            quality: Quality::High,
            export: None,
            player: None,
            sound: None,
            persist: false,
            saved: settings::Settings::default(),
            export_count: 1,
            update_on: true,
            update: None,
            volume: 100.0,
            volume_notches: 0.0,
            volume_box: Rect::NOTHING,
            play_from: 0.0,
            play_frames: 0,
            audio_play: None,
            resume_after_seek: false,
            notice: None,
            undo: Vec::new(),
            redo: Vec::new(),
            current: None,
            disp: Rect::NOTHING,
            scale: 1.0,
        };
        app.prepare(ctx);
        app
    }

    /// Find the packed FFmpeg (writing it out on first use) without blocking the
    /// window for the second or two that takes.
    fn prepare(&mut self, ctx: &egui::Context) {
        self.bins = BinsState::Preparing;
        let (tx, ctx2) = (self.tx.clone(), ctx.clone());
        std::thread::spawn(move || {
            let _ = tx.send(Msg::Bins(ffmpeg::find_bins()));
            ctx2.request_repaint();
        });
    }

    /// The binaries, if they are ready.
    fn bins(&self) -> Option<Bins> {
        match &self.bins {
            BinsState::Ready(b) => Some(b.clone()),
            _ => None,
        }
    }

    /// Sampling for preview textures. Without smoothing the picture is drawn
    /// as nearest pixel, so a zoom shows the pixels the file actually has
    /// instead of a blurred guess at them. Saved files are never affected.
    fn tex_options(&self) -> egui::TextureOptions {
        if self.disable_smoothing {
            egui::TextureOptions::NEAREST
        } else {
            egui::TextureOptions::LINEAR
        }
    }

    /// How large a still preview should be grabbed. Zoomed in, it is grabbed
    /// above 1280 so that a video pixel is not softer than the screen pixel it
    /// lands on - that is what makes a crop to one pixel possible. The step
    /// doubles, so a turn of the wheel does not re-grab at a new size for
    /// every notch; it never goes past the picture's own size.
    fn still_size(&self, info: &VideoInfo) -> (usize, usize) {
        if !info.has_video() {
            return (1, 1);
        }
        let level = if self.zoom > 1.0 { 2f32.powf(self.zoom.log2().floor()).max(1.0) } else { 1.0 };
        let long = (1280.0 * level).round() as u32;
        ffmpeg::fit_size(info.width, info.height, long.min(info.width.max(info.height).max(1)))
    }

    // ---------------------------------------------------------------- loading

    /// Opens a single file, replacing whatever is open. The window itself goes
    /// through `open_all` with a list; the tests use this shorthand.
    #[cfg(test)]
    fn open(&mut self, ctx: &egui::Context, path: PathBuf) {
        self.open_all(ctx, vec![path]);
    }

    /// True while the open video is several files merged into one.
    fn joined(&self) -> bool {
        self.entries.len() > 1
    }

    /// Whether the open file should be asked about before it is closed or
    /// replaced: anything open, video or sound, since the crop, the trim, the
    /// fades and the added audio would all be lost. Nothing is asked while a
    /// save is running (the buttons are dimmed).
    fn wants_discard_confirm(&self) -> bool {
        self.export.is_none() && self.info.is_some()
    }

    /// The fades that are actually applied: a number counts only while its
    /// switch is on.
    fn fades(&self) -> (f64, f64) {
        (
            if self.fade_in_on { self.fade_in } else { 0.0 },
            if self.fade_out_on { self.fade_out } else { 0.0 },
        )
    }

    /// The music bed as the export and the preview take it, or `None` when no
    /// audio was added.
    fn music_bed(&self) -> Option<MusicBed> {
        if self.music.is_empty() {
            return None;
        }
        let (fade_in, fade_out) = self.fades();
        Some(MusicBed {
            tracks: self.music.clone(),
            fade_in,
            fade_out,
            crossfade: self.crossfade,
            crossfade_secs: self.crossfade_secs,
            volume: self.music_volume,
            loop_on: self.loop_music,
        })
    }

    /// Whether the preview has anything to play: the open file's own track,
    /// or a music bed added under it. A silent video with music is hearable.
    /// The window always plays what it has; this is for the tests.
    #[cfg(test)]
    fn preview_has_sound(&self) -> bool {
        self.info.as_ref().is_some_and(|i| i.a_codec.is_some()) || !self.music.is_empty()
    }

    /// The crossfade between the main files, when that is what the switch is
    /// for: an audio-only merge with no added audio. With added audio the
    /// crossfade belongs to the bed instead.
    fn main_crossfade(&self) -> f64 {        if !self.crossfade || !self.music.is_empty() || self.entries.len() < 2 {
            return 0.0;
        }
        if self.entries.iter().any(|e| e.info.has_video()) {
            return 0.0;
        }
        self.crossfade_secs.max(0.0)
    }

    /// Whether this save would use the GPU: the box is ticked, there is a
    /// picture, and the format is one the graphics card can write.
    fn gpu_encode(&self) -> bool {
        self.gpu
            && self.info.as_ref().is_some_and(|i| i.has_video())
            && matches!(self.format, OutFormat::Mp4 | OutFormat::Mkv | OutFormat::Mov)
    }

    /// The format as the list shows it: always saying whether the processor or
    /// the graphics card writes it - green for the card, and only MP4, MKV and
    /// MOV can hold the HEVC it writes.
    fn format_label(&self, f: OutFormat) -> egui::RichText {
        if self.gpu && matches!(f, OutFormat::Mp4 | OutFormat::Mkv | OutFormat::Mov) {
            return egui::RichText::new(format!("GPU - {}", f.label())).color(Color32::from_rgb(120, 210, 150));
        }
        egui::RichText::new(format!("CPU - {}", f.label()))
    }

    /// The size the saved picture will have: the crop's size, lowered to the
    /// height asked for (never raised), with the ratio kept and both sides
    /// even.
    fn output_size(&self, info: &VideoInfo) -> (u32, u32) {
        if !info.has_video() {
            return (0, 0);
        }
        let (cw, ch, _, _) = self.crop.to_pixels(info.width, info.height);
        let (cw, ch) = (cw.max(2), ch.max(2));
        let h = match self.out_height {
            Some(t) if t < ch => (t.max(2)) & !1,
            _ => return (cw, ch),
        };
        let w = (((cw as f64 * h as f64 / ch as f64).round() as u32).max(2)) & !1;
        (w, h)
    }

    /// What the title bar and the top row call the open thing: a file's own
    /// name, or the first of several files and how many more follow it.
    fn shown_name(&self) -> Option<String> {
        if self.entries.len() > 1 {
            let first = self.entries[0].path.file_name()?.to_string_lossy().to_string();
            return Some(format!("{first} + {} more", self.entries.len() - 1));
        }
        self.info.as_ref().and_then(|i| i.path.file_name()).map(|n| n.to_string_lossy().to_string())
    }

    /// The name the Save dialog suggests: the stem and what was done to it,
    /// and from the second save on the app's own count of finished saves -
    /// `clip_cut.mp4`, `clip_cut_2.mp4`, `clip_cut_3.mp4`. The number is not a
    /// look at the folder: the dialog opens wherever the user last was, and a
    /// folder check could offer one name here and the same name in another.
    fn export_file_name(&self, stem: &str, suffix: &str, ext: &str) -> String {
        let n = self.export_count.max(1);
        if n > 1 {
            format!("{stem}{suffix}_{n}.{ext}")
        } else {
            format!("{stem}{suffix}.{ext}")
        }
    }

    /// Opens these files as one video: a single file as itself, several as a
    /// merged timeline the crop box, the trim, the preview and the save all
    /// act on as one whole. Nothing is joined to disk first.
    fn open_all(&mut self, ctx: &egui::Context, paths: Vec<PathBuf>) {
        let Some(bins) = self.bins() else { return };
        if paths.is_empty() {
            return;
        }
        self.stop_playback();
        self.resume_after_seek = false;
        self.confirm_discard = None;
        self.gen += 1;
        self.loading = true;
        self.loading_files = paths.len();
        self.info = None;
        self.texture = None;
        self.waveform = None;
        self.keyframes.clear();
        self.pending_t = None;
        self.drag = None;
        self.zoom = 1.0;
        self.pan = Vec2::ZERO;
        self.notice = None;
        self.entries.clear();
        // Adding to the open list (Add files) keeps the music bed; opening
        // something new starts without it.
        if !std::mem::take(&mut self.keep_music) {
            self.music.clear();
        }
        // A new file has its own length; any loop that followed the music
        // starts from it again.
        self.base_len = None;
        let many = paths.len() > 1;
        let (tx, ctx2, gen) = (self.tx.clone(), ctx.clone(), self.gen);
        std::thread::spawn(move || {
            let mut infos = Vec::with_capacity(paths.len());
            let mut failed = None;
            for p in &paths {
                match ffmpeg::probe(&bins, p) {
                    Ok(i) => {
                        // A picture whose header reads but whose frame cannot
                        // be decoded would be accepted and then break the
                        // timing silently: refuse it now, by name.
                        if i.still && !ffmpeg::can_decode_picture(&bins, p) {
                            let name = p.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
                            failed = Some(format!("{name}: this picture cannot be decoded"));
                            break;
                        }
                        infos.push(i)
                    }
                    Err(e) => {
                        // A single file keeps ffprobe's own sentence; with a
                        // list, say which one it was.
                        failed = Some(if many {
                            let name = p.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
                            format!("{name}: {e}")
                        } else {
                            e
                        });
                        break;
                    }
                }
            }
            if failed.is_none() && infos.len() > 1 {
                let any_video = infos.iter().any(|i| i.has_video());
                let all_video = infos.iter().all(|i| i.has_video());
                if any_video != all_video {
                    failed = Some("Audio and video files can't be merged together.".to_string());
                }
            }
            let r = match failed {
                Some(e) => Err(e),
                None => Ok(infos),
            };
            let _ = tx.send(Msg::Probed(gen, r));
            ctx2.request_repaint();
        });
    }

    /// Appends files after the ones already open, merging if that makes more
    /// than one. With nothing open this opens them.
    fn add_paths(&mut self, ctx: &egui::Context, extra: Vec<PathBuf>) {
        let mut all: Vec<PathBuf> = self.entries.iter().map(|e| e.path.clone()).collect();
        all.extend(extra);
        if !all.is_empty() {
            self.open_all(ctx, all);
        }
    }

    /// What a set of picked or dropped files means. Audio goes under an open
    /// video, into an open sound's own list, or waits for a file that is still
    /// opening; the rest are opened - or, from Add files, appended after what
    /// is open.
    fn take_files(&mut self, ctx: &egui::Context, paths: Vec<PathBuf>, append: bool) {
        if paths.is_empty() {
            return;
        }
        let has_other = paths.iter().any(|p| !is_audio_path(p));
        // Adding to an open video keeps it (and its music) as part of the
        // merge, so only a replacement - or an addition to a sound, which
        // cannot be merged with a video and would clear it - is worth asking
        // about.
        let risky = has_other
            && self.wants_discard_confirm()
            && (!append || !self.info.as_ref().is_some_and(|i| i.has_video()));
        if risky {
            // Opening these loses the crop, trim and audio of what is open
            // (a merge starts the window over), so ask first - the same
            // question *Open file* and *Clear* ask.
            self.confirm_discard = Some(Discard::Files { paths, append });
            return;
        }
        self.take_files_now(ctx, paths, append);
    }

    /// The work behind [`App::take_files`], once there is nothing to ask.
    fn take_files_now(&mut self, ctx: &egui::Context, paths: Vec<PathBuf>, append: bool) {
        if paths.is_empty() {
            return;
        }
        let (audio, other): (Vec<PathBuf>, Vec<PathBuf>) =
            paths.into_iter().partition(|p| is_audio_path(p));
        if !other.is_empty() {
            // A file is going to be opened: audio goes under it once it is
            // there, which `start_with_info` takes care of.
            self.pending_audio.extend(audio);
            if append {
                // Adding to what is open: the music already under it stays.
                self.keep_music = true;
                self.add_paths(ctx, other);
            } else {
                self.open_all(ctx, other);
            }
            return;
        }
        if self.loading {
            self.pending_audio.extend(audio);
        } else if self.info.as_ref().is_some_and(|i| i.has_video()) {
            // A video is open: audio is the bed under it.
            self.add_audio(ctx, audio);
        } else if self.info.is_some() {
            // A sound is open: more sound extends its list.
            self.add_paths(ctx, audio);
        } else {
            self.open_all(ctx, audio);
        }
    }

    /// Probes the picked audio files on a worker thread and appends them to
    /// the bed when they come back. A file with no sound is refused by name.
    fn add_audio(&mut self, ctx: &egui::Context, paths: Vec<PathBuf>) {
        let Some(bins) = self.bins() else { return };
        if paths.is_empty() {
            return;
        }
        let (tx, ctx2, gen) = (self.tx.clone(), ctx.clone(), self.gen);
        std::thread::spawn(move || {
            let mut tracks = Vec::new();
            let mut failed = None;
            for p in &paths {
                match ffmpeg::probe_audio(&bins, p) {
                    Ok(t) => tracks.push(t),
                    Err(e) => {
                        let name = p.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
                        failed = Some(format!("{name}: {e}"));
                        break;
                    }
                }
            }
            let r = match failed {
                Some(e) => Err(e),
                None => Ok(tracks),
            };
            let _ = tx.send(Msg::AudioProbed(gen, r));
            ctx2.request_repaint();
        });
    }

    /// Moves one entry to another place in the merge order and merges again.
    fn move_entry(&mut self, ctx: &egui::Context, from: usize, to: usize) {
        let n = self.entries.len();
        if from >= n || to >= n || from == to {
            return;
        }
        let mut paths: Vec<PathBuf> = self.entries.iter().map(|e| e.path.clone()).collect();
        let p = paths.remove(from);
        paths.insert(to, p);
        // Reordering is not throwing the project away: the music stays.
        self.keep_music = true;
        self.open_all(ctx, paths);
    }

    /// Drops one entry from the merge list; the rest are merged again, and
    /// removing the last one closes the file.
    fn remove_entry(&mut self, ctx: &egui::Context, idx: usize) {
        if idx >= self.entries.len() {
            return;
        }
        let mut paths: Vec<PathBuf> = self.entries.iter().map(|e| e.path.clone()).collect();
        paths.remove(idx);
        if paths.is_empty() {
            // Nothing left to play it under: only here does the music go by
            // itself.
            self.clear();
        } else {
            // Taking one file out is not a reason to lose the added audio.
            self.keep_music = true;
            self.open_all(ctx, paths);
        }
    }

    /// The window state once a file - or the merged video - has been probed:
    /// the trim covers the whole of it, the crop box the whole picture, and a
    /// fresh preview is asked for.
    fn start_with_info(&mut self, ctx: &egui::Context, info: VideoInfo, merged: bool) {
        self.loading = false;
        self.loading_files = 0;
        let has_video = info.has_video();
        self.crop = if has_video {
            CropRect::full(info.width as f32, info.height as f32)
        } else {
            CropRect::full(1.0, 1.0)
        };
        self.aspect = Aspect::Free;
        self.start = 0.0;
        self.end = info.duration;
        // The playhead starts where the trim does. It used
        // to jump ten percent in (three seconds at most)
        // to skip a black opening frame, but that put the
        // indicator somewhere the trim did not: the first
        // preview was a frame nobody asked for, and Play
        // began there instead of at the start.
        self.pos = 0.0;
        // A sound file has no frame to show; its waveform takes the place.
        self.pending_t = if has_video { Some(0.0) } else { None };
        if !has_video {
            // A sound has no picture for the video formats to hold, and a
            // merge of sounds has no single container: one file keeps its own
            // format, a merge opens as the sound alone.
            let valid = if merged {
                matches!(self.format, OutFormat::Audio | OutFormat::Mp3)
            } else {
                matches!(self.format, OutFormat::Same | OutFormat::Audio | OutFormat::Mp3)
            };
            if !valid {
                self.format = if merged { OutFormat::Audio } else { OutFormat::Same };
            }
        } else if merged {
            // A merge has no single source container to keep; it opens as MP4.
            // A format the user chose for the output itself (GIF, say) is left
            // alone, as it is for a picture.
            if matches!(self.format, OutFormat::Same) || self.format.is_audio() {
                self.format = OutFormat::Mp4;
            }
        } else if info.still
            && !matches!(
                self.format,
                OutFormat::Mp4 | OutFormat::Mkv | OutFormat::Mov | OutFormat::Gif
            )
        {
            // A picture has no container of its own to copy and
            // no sound to extract, so neither "Same as source"
            // nor an audio format left over from the last file
            // can mean anything: it opens as MP4. A format the
            // user chose for pictures themselves (GIF, say) is
            // left alone.
            self.format = OutFormat::Mp4;
        }
        // A picture has no keyframes to find; the empty list is what the
        // timeline expects anyway. A merge takes each part's keyframes and
        // moves them onto the joined timeline. A sound file has no picture
        // for a keyframe to be in.
        self.info = Some(info);
        self.request_keyframes(ctx);
        if !has_video {
            let parts: Vec<VideoInfo> = if merged {
                self.entries.iter().map(|e| e.info.clone()).collect()
            } else {
                Vec::new()
            };
            if let Some(info) = self.info.clone() {
                self.start_waveform(ctx, &info, parts);
            }
        }
        if !self.pending_audio.is_empty() {
            let ps = std::mem::take(&mut self.pending_audio);
            self.add_audio(ctx, ps);
        }
    }

    /// Asks a worker for the keyframe times of what is open, moved onto the
    /// joined timeline. Nothing for a picture or a sound file, which have
    /// none.
    fn request_keyframes(&mut self, ctx: &egui::Context) {
        let Some(info) = self.info.clone() else { return };
        if !info.has_video() || info.still {
            self.keyframes.clear();
            return;
        }
        let Some(bins) = self.bins() else { return };
        let (tx, ctx2, gen) = (self.tx.clone(), ctx.clone(), self.gen);
        let parts: Vec<VideoInfo> = if self.joined() {
            self.entries.iter().map(|e| e.info.clone()).collect()
        } else {
            vec![info]
        };
        std::thread::spawn(move || {
            let mut k = Vec::new();
            let mut acc = 0.0;
            for p in &parts {
                if !p.still && p.has_video() {
                    if let Ok(keys) = ffmpeg::keyframes(&bins, &p.path) {
                        for t in keys {
                            if t >= 0.0 && t < p.duration {
                                k.push(acc + t);
                            }
                        }
                    }
                }
                acc += p.duration;
            }
            let _ = tx.send(Msg::Keyframes(gen, k));
            ctx2.request_repaint();
        });
    }

    /// Reads the peaks of the open sound file on a worker thread, so the
    /// window opens at once and the waveform appears when it is ready.
    fn start_waveform(&mut self, ctx: &egui::Context, info: &VideoInfo, parts: Vec<VideoInfo>) {
        let Some(bins) = self.bins() else { return };
        self.waveform = None;
        let args = match ffmpeg::wave_args(if parts.len() > 1 { Some(&parts) } else { None }, &info.path, info.duration, self.main_crossfade()) {
            Ok(a) => a,
            Err(_) => return,
        };
        let (tx, ctx2, gen) = (self.tx.clone(), ctx.clone(), self.gen);
        std::thread::spawn(move || {
            let out = ffmpeg::command(&bins.ffmpeg)
                .args(&args)
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::null())
                .output();
            if let Ok(o) = out {
                if o.status.success() {
                    let w = crate::waveform::from_pcm(&o.stdout, WAVE_BINS);
                    let _ = tx.send(Msg::Waveform(gen, w));
                    ctx2.request_repaint();
                }
            }
        });
    }

    /// Put the window back to how it starts: nothing open, nothing drawn,
    /// nothing pending. The generation counter is what makes that final: a
    /// probe or a frame already on its way arrives with the old number and is
    /// ignored, so it cannot paint itself over the empty window afterwards.
    ///
    /// Output preferences (format, quality, metadata, audio)
    /// are deliberately left alone; clearing a file is not a reset of choices.
    fn clear(&mut self) {
        self.stop_playback();
        self.resume_after_seek = false;
        self.confirm_discard = None;
        self.keep_music = false;
        self.base_len = None;
        self.gen += 1;
        self.loading = false;
        self.loading_files = 0;
        self.info = None;
        self.entries.clear();
        self.music.clear();
        self.pending_audio.clear();
        self.waveform = None;
        self.audio_play = None;
        self.texture = None;
        self.keyframes.clear();
        self.pending_t = None;
        self.drag = None;
        self.zoom = 1.0;
        self.pan = Vec2::ZERO;
        self.notice = None;
        self.crop = CropRect::full(1.0, 1.0);
        self.aspect = Aspect::Free;
        self.pos = 0.0;
        self.start = 0.0;
        self.end = 0.0;
    }

    fn handle_msgs(&mut self, ctx: &egui::Context) {
        while let Ok(m) = self.rx.try_recv() {
            match m {
                Msg::Bins(res) => {
                    self.bins = match res {
                        Ok(b) => BinsState::Ready(b),
                        Err(e) => BinsState::Failed(e),
                    }
                }
                Msg::Probed(g, res) if g == self.gen => match res {
                    Ok(infos) => {
                        self.entries = infos
                            .iter()
                            .cloned()
                            .map(|info| Entry { path: info.path.clone(), info })
                            .collect();
                        let merged = self.entries.len() > 1;
                        if merged {
                            // A picture in a list is a slide: one second by
                            // default, not the half second a single picture
                            // opens as. The end box in the list changes it.
                            for e in &mut self.entries {
                                if e.info.still {
                                    e.info.duration = 1.0;
                                }
                            }
                        }
                        // Several files are not joined on disk: the window holds
                        // their combined length and frame, and each frame,
                        // playback or export reads the parts straight from
                        // where they sit.
                        let info = if merged {
                            let parts = self.played_parts();
                            let mut i = ffmpeg::combined_info(&parts);
                            // A crossfaded sound is shorter than its parts:
                            // each join loses the crossfade from the total.
                            if !i.has_video() {
                                i.duration =
                                    (i.duration - (parts.len().saturating_sub(1)) as f64 * self.main_crossfade()).max(0.1);
                            }
                            i
                        } else {
                            infos.into_iter().next().unwrap()
                        };
                        self.start_with_info(ctx, info, merged);
                    }
                    Err(e) => {
                        self.loading = false;
                        self.loading_files = 0;
                        self.pending_audio.clear();
                        self.notice = Some(Notice::Error(e));
                    }
                },
                Msg::Frame(g, res) => {
                    self.frame_in_flight = false;
                    // A single-frame grab can land after playback has started;
                    // showing its older picture would make the video jump back.
                    if g == self.gen && !self.is_playing() {
                        match res {
                            Ok((w, h, data)) => {
                                let img = egui::ColorImage::from_rgba_unmultiplied([w, h], &data);
                                let opts = self.tex_options();
                                self.texture = Some(ctx.load_texture("frame", img, opts));
                            }
                            Err(e) => self.notice = Some(Notice::Error(e)),
                        }
                    }
                }
                Msg::AudioProbed(g, res) if g == self.gen => match res {
                    Ok(ts) => {
                        // The switch could do nothing while there was no sound
                        // at all; the first bed added to a silent file turns it
                        // on, so pressing Play is not silent by surprise.
                        self.music.extend(ts);
                        // The bed changes what the preview should sound like,
                        // and what the save would write.
                        if self.is_playing() {
                            self.start_sound(self.pos, true);
                        }
                    }
                    Err(e) => self.notice = Some(Notice::Error(e)),
                },
                Msg::Waveform(g, w) if g == self.gen => self.waveform = Some(w),
                Msg::Keyframes(g, k) if g == self.gen => self.keyframes = k,
                Msg::Update(found) => self.update = Some(found),
                Msg::Progress(p) => {
                    if let Some(e) = &mut self.export {
                        e.progress = p;
                    }
                }
                Msg::Done(res) => {
                    self.export = None;
                    self.notice = Some(match res {
                        Ok(p) => {
                            // A save that finished takes the next number; one
                            // cancelled or failed above does not.
                            self.export_count = self.export_count.max(1) + 1;
                            self.save_settings();
                            Notice::Saved(p)
                        }
                        Err(e) if e == ffmpeg::CANCELLED => Notice::Info("Export cancelled.".to_string()),
                        Err(e) => Notice::Error(e),
                    });
                }
                _ => {}
            }
        }
    }

    fn pump_frame(&mut self, ctx: &egui::Context) {
        if self.frame_in_flight || self.is_playing() {
            return;
        }
        // A sound file has no frame to grab; the waveform is its picture.
        if self.info.as_ref().is_some_and(|i| !i.has_video()) {
            self.pending_t = None;
            return;
        }
        // (bins, path, local time, still, preview size, fitted into the canvas)
        let job = {
            let Some(bins) = self.bins() else {
                return;
            };
            let (Some(t), Some(info)) = (self.pending_t, self.info.as_ref()) else {
                return;
            };
            let size = self.still_size(info);
            if self.virtual_parts() {
                // The frame comes from whichever part covers the playhead, at
                // that part's own time, fitted into the merge canvas the way
                // the export fits it.
                let parts = self.played_parts();
                let (idx, local) = ffmpeg::locate(&parts, t);
                // The part that covers the playhead: a repeated pass is the
                // same file again, and the entries only hold one of it.
                let entry = &parts[idx];
                (bins, entry.path.clone(), local, entry.still, size, true)
            } else {
                let local = t.min(info.duration - 0.05).max(0.0);
                (bins, info.path.clone(), local, info.still, size, false)
            }
        };
        self.pending_t = None;
        self.frame_in_flight = true;
        let (bins, path, local, still, (pw, ph), fitted) = job;
        let (tx, ctx2, gen) = (self.tx.clone(), ctx.clone(), self.gen);
        std::thread::spawn(move || {
            let r = if fitted {
                ffmpeg::grab_frame_fitted(&bins, &path, local, still, pw, ph)
            } else {
                ffmpeg::grab_frame(&bins, &path, local, still, pw, ph)
            };
            let _ = tx.send(Msg::Frame(gen, r));
            ctx2.request_repaint();
        });
    }

    // ---------------------------------------------------------------- playback

    /// True while something is playing: a video with its sound, or a sound
    /// file on its own.
    fn is_playing(&self) -> bool {
        self.player.is_some() || self.audio_play.is_some()
    }

    /// Video time shown since playback started, counted from the frames that
    /// were actually drawn rather than from the clock: that keeps the playhead
    /// in step with the picture even when decoding is slower than real time.
    fn played(&self) -> f64 {
        match self.info.as_ref() {
            Some(info) if info.fps > 0.0 => self.play_frames as f64 / info.fps,
            _ => 0.0,
        }
    }

    fn toggle_play(&mut self, ctx: &egui::Context) {
        if self.is_playing() {
            self.stop_playback();
        } else {
            self.start_playback(ctx);
        }
    }

    fn start_playback(&mut self, ctx: &egui::Context) {
        if self.is_playing() || self.export.is_some() {
            return;
        }
        let (Some(bins), Some(info)) = (self.bins(), self.info.clone()) else {
            return;
        };
        // A picture is one frame held for as long as the clip lasts; playing
        // it would show the same picture and then stop.
        if info.still {
            return;
        }
        // Play from the playhead, but if it sits at (or past) the end of the
        // trim, start the trim over instead of playing nothing.
        if self.pos >= self.end - 0.05 || self.pos < self.start {
            self.pos = self.start;
        }
        if !info.has_video() {
            // A sound file has no picture to pace the playhead, so the sound
            // starts at once and the playhead follows the wall clock.
            self.start_sound_playback(ctx);
            return;
        }
        // A picture list can end before the timeline does - the audio under it
        // is longer - and there would be nothing to decode past that point.
        // The sound then plays on with the last picture held, exactly as it
        // does for a sound file.
        let content_end: f64 = if self.virtual_parts() {
            self.played_parts().iter().map(|p| p.duration).sum()
        } else {
            info.duration
        };
        if self.pos >= content_end - 0.05 {
            self.start_sound_playback(ctx);
            return;
        }
        self.play_from = self.pos;
        self.play_frames = 0;
        self.pending_t = None;

        // A crop changes what playback is: the decoder is told to cut out just
        // that box, so the preview plays the selection instead of showing the
        // whole frame with the rest of it going unnoticed.
        let (fw, fh) = (info.width as f32, info.height as f32);
        let crop_px = if self.crop.is_full(fw, fh) { None } else { Some(self.crop.to_pixels(info.width, info.height)) };

        let ctx2 = ctx.clone();
        let repaint: Arc<dyn Fn() + Send + Sync> = Arc::new(move || ctx2.request_repaint());
        let started = if self.virtual_parts() {
            let parts = self.played_parts();
            ffmpeg::Player::start_merged(
                &bins,
                &parts,
                self.pos,
                self.end,
                info.width,
                info.height,
                info.fps,
                crop_px,
                repaint,
            )
        } else {
            ffmpeg::Player::start(
                &bins,
                &info.path,
                self.pos,
                self.end,
                info.width,
                info.height,
                info.fps,
                crop_px,
                repaint,
            )
        };
        match started {
            Ok(p) => {
                self.player = Some(p);
                self.notice = None;
                self.start_sound(self.pos, false);
            }
            Err(e) => self.notice = Some(Notice::Error(e)),
        }
        ctx.request_repaint();
    }

    /// Plays the sound alone from the playhead, with the playhead on the wall
    /// clock: for a file with no picture, or for the stretch of a picture list
    /// past its last picture. Whatever is on screen stays there.
    fn start_sound_playback(&mut self, ctx: &egui::Context) {
        self.start_sound(self.pos, true);
        if self.sound.is_some() {
            self.audio_play = Some((std::time::Instant::now(), self.pos));
            self.notice = None;
            ctx.request_repaint();
        }
    }

    /// Starts the soundtrack at `from`, or leaves the preview silent when the
    /// switch is off or there is no sound at all. `now` is for the switch being
    /// ticked during playback: the picture is already running, so the sound
    /// has nothing to wait for.
    fn start_sound(&mut self, from: f64, now: bool) {
        self.sound = None;
        let (Some(bins), Some(info)) = (self.bins(), self.info.clone()) else { return };
        let bed = self.music_bed();
        let has_original = info.a_codec.is_some();
        if !has_original && bed.is_none() {
            return;
        }
        // Mute takes the file's own sound out of the preview too; a sound file
        // is its own sound and has no mute (the button is dimmed there).
        let orig_mix = has_original && (self.keep_audio || !info.has_video());
        // The row's volume is the master, and the running sound takes it as
        // such: the file's sound at its own level under it, the bed at the
        // master alone - its per-file levels and fades are already decoded in,
        // so the master is left out of that stream and applied live instead.
        let master = self.music_volume / 100.0;
        let gain = self.volume / 100.0 * master;
        let bed_gain = master;
        let preview_bed = bed.as_ref().map(|b| MusicBed { volume: 100.0, ..b.clone() });
        let parts = self.played_parts();
        let parts = if self.virtual_parts() { Some(parts.as_slice()) } else { None };
        // The bed is aligned to the export's timeline: it starts at the trim's
        // start, so where playback is inside the trim is where it is inside
        // the bed.
        let bed_from = (from - self.start).max(0.0);
        let bed_out_len = (self.end - self.start).max(0.01);
        // A sound file's fades cover the whole of it, applied in software
        // while it plays - but when added audio is present, the fades are that
        // audio's, and they are inside its decoded stream already.
        let fade = if info.has_video() || bed.is_some() {
            None
        } else {
            let (fade_in, fade_out) = self.fades();
            Some(audio::Fade { fade_in, fade_out, out_len: bed_out_len, t0: bed_from })
        };
        self.sound = audio::Sound::start_preview(
            &bins,
            parts,
            &info.path,
            orig_mix,
            from,
            self.end,
            bed_from,
            bed_out_len,
            preview_bed.as_ref(),
            gain,
            bed_gain,
            fade,
            self.main_crossfade(),
        )
        .ok();
        if now {
            if let Some(sound) = self.sound.as_ref() {
                sound.begin();
            }
        }
        // The levels the running bed was built with: a drag scales from these.
        self.music_baked = self.music.iter().map(|t| t.volume).collect();
        self.live_bed_ratio = 1.0;
    }

    /// One of the two volume boxes moved: pass both levels to the sound that
    /// is playing, if one is. The next buffers are ramped, so nothing clicks.
    fn volume_changed(&mut self) {
        let master = self.music_volume / 100.0;
        if let Some(sound) = self.sound.as_ref() {
            // The row's volume is the master: it scales the file's own sound
            // and the bed alike, and each entry's percentage is under it.
            sound.set_gains(self.volume / 100.0 * master, master * self.live_bed_ratio);
        }
    }

    /// Steps the volume by whole 5% increments, kept whole and inside the
    /// box's range. One call per key event, so holding an arrow key moves
    /// at the speed the keyboard repeats at, with nothing added on top.
    fn nudge_volume(&mut self, steps: f32) {
        let v = (self.volume + steps * VOLUME_STEP).round().clamp(0.0, 200.0);
        if v != self.volume {
            self.volume = v;
            self.volume_changed();
        }
    }

    /// The drag of the volume box, in points.
    ///
    /// The pointer's position cannot drive this. Windows stops a pointer at
    /// the edge of the screen, so a drag that follows it stops there too, and
    /// the volume would be stuck halfway up just because the window is not
    /// full-screen. The mouse's own movement keeps arriving after the pointer
    /// has stopped, in pixels, so that is what moves the number - the drag
    /// then works until the button is let go, wherever the pointer is.
    ///
    /// Raw motion is optional, and a backend that does not report it still
    /// moves the pointer, which is the same movement in points.
    fn volume_drag_points(events: &[egui::Event], pointer_delta: Vec2, pixels_per_point: f32) -> f32 {
        let raw: f32 = events
            .iter()
            .map(|e| match e {
                // Up as well as right: a small box is easier to drag upwards.
                egui::Event::MouseMoved(d) => d.x - d.y,
                _ => 0.0,
            })
            .sum();
        if raw != 0.0 {
            raw / pixels_per_point.max(0.01)
        } else {
            pointer_delta.x - pointer_delta.y
        }
    }

    /// How many notches of the wheel this frame's events add up to. A notched
    /// mouse sends whole lines; a smooth wheel sends points, which are counted
    /// in fractions of a notch so that one 5% step still needs a whole notch.
    fn volume_scroll_notches(events: &[egui::Event]) -> f32 {
        events
            .iter()
            .map(|e| match e {
                egui::Event::MouseWheel { unit, delta, .. } => match unit {
                    egui::MouseWheelUnit::Line => delta.y,
                    egui::MouseWheelUnit::Point => delta.y / POINTS_PER_NOTCH,
                    egui::MouseWheelUnit::Page => delta.y,
                },
                _ => 0.0,
            })
            .sum()
    }

    /// Adds this frame's notches to the part of one already waiting, and
    /// returns the whole ones to step by, keeping the rest for next frame.
    fn whole_notches(left: &mut f32, notches: f32) -> f32 {
        *left += notches;
        let steps = left.trunc();
        *left -= steps;
        steps
    }

    /// Dropping the player kills the decoder and joins its reader thread.
    ///
    /// The last picture it drew is the crop, so a still of the whole frame has
    /// to be grabbed again before the preview goes back to showing one.
    ///
    /// The sound goes first and at once: a pause should be silent the moment it
    /// is asked for, not one buffer later.
    fn stop_playback(&mut self) {
        self.audio_play = None;
        self.bed_dirty = false;
        self.sound = None;
        let was = self.player.take();
        if was.is_some() && self.info.is_some() {
            self.pending_t = Some(self.pos);
        }
    }

    /// Playback reached the end of the trim by itself. The picture is done, but
    /// the sound still has a few buffers queued and cutting them would clip the
    /// last word; that thread stops when it runs out, and the next playback
    /// collects what is left of it.
    fn finish_playback(&mut self) {
        let was = self.player.take();
        if was.is_none() || self.info.is_none() {
            return;
        }
        if self.pos < self.end - 0.05 {
            // The pictures ran out before the trim did (a slideshow shorter
            // than its music): the last one stays on screen and the sound goes
            // on with the playhead, so it can still be paused. Leaving the
            // sound alone here would play it to its end with no Pause.
            self.audio_play = Some((std::time::Instant::now(), self.pos));
        } else {
            self.pending_t = Some(self.pos);
        }
    }

    /// Move the playhead by whole frames. Stepping stops playback: a frame
    /// cannot be looked at while the video is running past it.
    fn step_frame(&mut self, delta: i64) {
        let Some(info) = self.info.as_ref() else { return };
        let fps = if info.fps > 0.5 { info.fps } else { 30.0 };
        let last = (info.duration * fps).floor() as i64;
        let frame = ((self.pos * fps).round() as i64 + delta).clamp(0, last.max(0));
        self.stop_playback();
        self.pos = frame as f64 / fps;
        self.pending_t = Some(self.pos);
    }

    fn pump_playback(&mut self, ctx: &egui::Context) {
        if let Some((t0, from)) = self.audio_play {
            // No frames to count for a sound file: the wall clock is the
            // playhead, and the sound card keeps its own pace.
            self.pos = from + t0.elapsed().as_secs_f64();
            if self.pos >= self.end - 0.001 {
                self.pos = self.end;
                self.audio_play = None;
                self.sound = None;
                ctx.request_repaint();
            } else {
                ctx.request_repaint_after(std::time::Duration::from_millis(16));
            }
            return;
        }
        let Some(player) = self.player.as_ref() else { return };

        if let Some((w, h, data)) = player.take_frame() {
            let img = egui::ColorImage::from_rgba_unmultiplied([w, h], &data);
            let opts = self.tex_options();
            match &mut self.texture {
                Some(tex) if tex.size() == [w, h] => tex.set(img, opts),
                _ => {
                    self.texture = Some(ctx.load_texture("frame", img, opts));
                }
            }
        }

        // Follow the decoder, not the frames the window had time to draw.
        self.play_frames = player.decoded();
        if self.play_frames > 0 {
            self.pos = self.play_from + self.played();
            // The first picture is on screen, so the sound may follow it now.
            if let Some(sound) = self.sound.as_ref() {
                sound.begin();
            }
        }

        let ended = player.finished() || self.pos >= self.end - 0.001;
        if ended {
            self.finish_playback();
            self.pos = self.pos.clamp(self.start, self.end);
            ctx.request_repaint();
        } else {
            // A short delay rather than a busy loop: the reader thread asks for
            // a repaint as each frame arrives anyway.
            ctx.request_repaint_after(std::time::Duration::from_millis(8));
        }
    }

    // ---------------------------------------------------------------- planning

    fn plan(&self) -> Option<Plan> {
        let info = self.info.as_ref()?;
        let joined = self.joined();
        let has_video = info.has_video();
        let (fw, fh) = (info.width as f32, info.height as f32);
        let cropped = has_video && !self.crop.is_full(fw, fh);
        let trim_changed = self.start > 0.001 || self.end < info.duration - 0.001;
        let gif = self.format == OutFormat::Gif && has_video;
        let audio = self.format.is_audio();
        let has_music = self.music_bed().is_some();
        // The GPU is an encode: it re-writes the picture even when nothing was
        // cut or cropped.
        let hw = self.gpu_encode();
        // A smaller picture has to be scaled, and a stream copy cannot do
        // that: asking for one is an encode as much as a cut is.
        let downscale = has_video && {
            let (ow, oh) = self.output_size(&info);
            let (cw, ch, _, _) = self.crop.to_pixels(info.width, info.height);
            (ow, oh) != (cw, ch)
        };
        // The row's volume is the master, so the file's sound is written at its
        // own percentage under it - and only when that is not 100%.
        let master = self.music_volume / 100.0;
        let orig_gain = self.volume / 100.0 * master;
        let volume = if !gif
            && info.a_codec.is_some()
            && (audio || !has_video || self.keep_audio || has_music)
            && (orig_gain - 1.0).abs() >= 0.005
        {
            Some(orig_gain as f64)
        } else {
            None
        };
        // Cutting re-encodes the picture. A stream copy can only begin on a
        // keyframe, so it cannot start where the trim says unless the trim
        // happens to land on one - and a cut that quietly becomes a different,
        // longer clip is worse than one that takes a moment longer to write.
        // The copy path is left for the one case that cannot go wrong: no cut
        // and no crop, only the tags being rewritten.
        // A picture has to be encoded: there is no PNG or JPEG stream to copy
        // into an MP4, and half a second of it is 15 frames of new video.
        let mode = if gif {
            Mode::Gif
        } else if audio || !has_video {
            // A sound file has no picture to cut, so the export is the sound
            // alone even when *Same as source* is chosen.
            Mode::Audio
        } else if hw || downscale || info.still || joined || trim_changed || cropped {
            // A merge always goes through the re-encoding path: its parts are
            // joined, fitted and encoded in one filter graph at save time.
            Mode::Video
        } else {
            Mode::Remux
        };

        let out_ext = match self.format {
            OutFormat::Gif => "gif".to_string(),
            OutFormat::Mp4 => "mp4".to_string(),
            OutFormat::Mkv => "mkv".to_string(),
            OutFormat::Mov => "mov".to_string(),
            OutFormat::Mp3 => "mp3".to_string(),
            // "Same as source" for the sound is the source codec's own
            // container. Without a codec there is nothing to extract and the
            // warning below stops the save, so the extension is a placeholder.
            OutFormat::Audio => {
                info.a_codec.as_deref().map(ffmpeg::audio_ext).unwrap_or("m4a").to_string()
            }
            OutFormat::Same => {
                if info.still || (joined && has_video) {
                    // A picture has no container and a merge has no single
                    // source container; both are written as MP4. The format
                    // row dims "Same as source" in either case, so this is a
                    // safety net only.
                    "mp4".to_string()
                } else if joined && !has_video {
                    // A merge of sounds has no single container to keep; the
                    // codec's own is the honest answer (and Same is dimmed).
                    info.a_codec.as_deref().map(ffmpeg::audio_ext).unwrap_or("mka").to_string()
                } else if (volume.is_some() || has_music) && !has_video {
                    // A sound is written again into the container its codec
                    // belongs to - the one it came from in all but odd cases -
                    // rather than into a Matroska file it was never in.
                    info.a_codec.as_deref().map(ffmpeg::audio_ext).unwrap_or("mka").to_string()
                } else if mode == Mode::Video && !matches!(info.ext.as_str(), "mp4" | "m4v" | "mov" | "mkv") {
                    "mp4".to_string()
                } else if (volume.is_some() || has_music) && !matches!(info.ext.as_str(), "mp4" | "m4v" | "mov" | "mkv") {
                    // A volume change or a music bed re-encodes the sound, and
                    // the safe codec for that is AAC - which AVI, WMV and WebM
                    // cannot hold. Matroska takes everything.
                    "mkv".to_string()
                } else {
                    info.ext.clone()
                }
            }
        };

        // A picture has nothing to start at: wherever the playhead sits, the
        // frame is the same. Only the end of the trim means anything, and it
        // is the clip's length.
        let eff_start = if info.still { 0.0 } else { self.start };
        let dur = (self.end - eff_start).max(0.05);
        let warn = if audio && info.a_codec.is_none() && !has_music {
            // With a music bed there is sound to extract even from a silent video.
            Some("This video has no audio track to extract.".to_string())
        } else if mode == Mode::Remux {
            // A bed is written again whatever its codec, so only the picture
            // has to be copyable into the container then.
            ffmpeg::copy_compat(info, &out_ext, !has_music)
        } else {
            None
        };
        // GIF and either audio format are a decision about the output itself,
        // so choosing one is always something to save. So are a picture, a
        // merge and a music bed: each is already a new file.
        let can_save = info.still
            || joined
            || has_music
            || hw
            || downscale
            || gif
            || audio
            || cropped
            || trim_changed
            || (!has_video && { let (fi, fo) = self.fades(); fi > 0.0 || fo > 0.0 })
            || !self.keep_metadata
            || !self.keep_audio
            || volume.is_some();
        // The picture is not written at all when only the sound is, so a box
        // drawn on it changes nothing.
        let crop_px = if cropped && !audio { Some(self.crop.to_pixels(info.width, info.height)) } else { None };
        let (mut gw, mut gh) = match crop_px {
            Some((w, h, _, _)) => (w, h),
            None => (info.width, info.height),
        };
        // The resolution limit is the picture's size, so a GIF honours it too.
        let (ow, oh) = self.output_size(info);
        if oh > 0 && oh < gh {
            gw = ow;
            gh = oh;
        }
        let gif = if gif { Some(self.quality.gif_opts(gw, gh)) } else { None };
        Some(Plan { mode, cropped, trim_changed, can_save, warn, out_ext, eff_start, dur, crop_px, volume, gif })
    }

    /// What the saved file is called after its stem: what was done to it, and
    /// `_music` when a bed was added. A bed alone is `_music`; the sound alone
    /// is `_audio`, or `_mix` when a bed went into it.
    fn export_suffix(&self, plan: &Plan, info: &VideoInfo) -> String {
        let base = if !info.has_video() {
            // A sound file is a trimmer: the same sound cut is _cut, and a
            // conversion (or an untouched save) is _audio.
            if plan.trim_changed {
                "_cut"
            } else {
                "_audio"
            }
        } else if plan.mode == Mode::Audio {
            "_audio"
        } else if plan.cropped {
            "_cropped"
        } else if plan.mode == Mode::Gif {
            "_gif"
        } else if info.still {
            "_clip"
        } else if plan.trim_changed {
            "_cut"
        } else if self.joined() {
            "_merged"
        } else {
            "_clean"
        };
        if self.music_bed().is_none() {
            return if self.gpu_encode() && base == "_clean" { "_gpu".to_string() } else { base.to_string() };
        }
        match base {
            "_clean" => "_music".to_string(),
            "_audio" => "_mix".to_string(),
            other => format!("{other}_music"),
        }
    }

    fn start_export(&mut self, ctx: &egui::Context) {
        let (Some(plan), Some(info)) = (self.plan(), self.info.clone()) else {
            return;
        };
        let joined = self.joined();
        // A merged video is saved under the first part's name, in its folder;
        // the temporary file it lives in has no name worth keeping.
        let stem = if joined {
            self.entries.first().and_then(|e| e.path.file_stem()).map(|s| s.to_string_lossy().to_string())
        } else {
            info.path.file_stem().map(|s| s.to_string_lossy().to_string())
        }
        .unwrap_or_else(|| "video".into());
        let suffix = self.export_suffix(&plan, &info);
        let filter = match plan.mode {
            Mode::Gif => "GIF",
            Mode::Audio => "Audio",
            _ => "Video",
        };
        let mut dlg = rfd::FileDialog::new()
            .set_file_name(self.export_file_name(&stem, &suffix, &plan.out_ext))
            .add_filter(filter, &[plan.out_ext.as_str()]);
        if let Some(dir) = self.entries.first().and_then(|e| e.path.parent()).or_else(|| info.path.parent()) {
            dlg = dlg.set_directory(dir);
        }
        let Some(mut out) = dlg.save_file() else { return };
        if out.extension().is_none() {
            out.set_extension(&plan.out_ext);
        }
        // The originals are never overwritten, and neither is the merged copy
        // the export reads from.
        let same = |k: &Path| out == k || matches!((out.canonicalize(), k.canonicalize()), (Ok(a), Ok(b)) if a == b);
        if same(&info.path) || self.entries.iter().any(|e| same(&e.path)) {
            self.notice = Some(Notice::Error("Choose a different file name; the original can't be overwritten.".into()));
            return;
        }
        self.begin_export(ctx, out);
    }

    fn begin_export(&mut self, ctx: &egui::Context, out: PathBuf) {
        let (Some(plan), Some(info), Some(bins)) = (self.plan(), self.info.clone(), self.bins()) else {
            return;
        };
        self.stop_playback();
        let parts: Vec<VideoInfo> = if self.virtual_parts() {
            // As played: a picture list following its audio has its last
            // picture held to the end, and a video looping to its music is
            // its files again - so the export covers the whole clip.
            self.played_parts()
        } else {
            Vec::new()
        };
        let (fade_in, fade_out) = self.fades();
        // The smaller output, when the resolution bar asked for one: the size
        // is worked out from the crop, so it keeps that ratio.
        let (ow, oh) = self.output_size(&info);
        let (cw, ch) = if info.has_video() {
            let (w, h, _, _) = self.crop.to_pixels(info.width, info.height);
            (w, h)
        } else {
            (0, 0)
        };
        let scale_to = if info.has_video() && (ow, oh) != (cw, ch) { Some((ow, oh)) } else { None };
        let job = Job {
            input: info.path.clone(),
            output: out,
            mode: plan.mode,
            start: plan.eff_start,
            dur: plan.dur,
            crop: plan.crop_px,
            still: info.still,
            keep_metadata: self.keep_metadata,
            keep_audio: self.keep_audio,
            crf: self.quality.crf(),
            // The audio is copied whenever it can be, except for two cases. One
            // is playback support: Opus and Vorbis in MP4. The other is
            // Matroska, and it is ffmpeg's doing - a copied stream there makes
            // it keep the input timestamps on the re-encoded video, so the
            // picture starts where the cut began while the sound starts at
            // zero, and the two sit however far the trim started from apart.
            audio_aac: self.keep_audio
                && plan.mode != Mode::Audio
                && (ffmpeg::audio_needs_aac(&info, &plan.out_ext)
                    || (plan.mode == Mode::Video && plan.out_ext == "mkv")),
            gif: plan.gif,
            audio_kbps: if plan.mode == Mode::Audio && self.format == OutFormat::Mp3 {
                Some(self.quality.mp3_kbps())
            } else {
                None
            },
            volume: plan.volume,
            parts,
            has_audio: info.a_codec.is_some(),
            has_video: info.has_video(),
            fade_in,
            fade_out,
            music: self.music_bed(),
            main_crossfade: self.main_crossfade(),
            hw: if self.gpu_encode() { ffmpeg::hw_encoder(&bins) } else { None },
            scale_to,
        };
        let cancel = Arc::new(AtomicBool::new(false));
        self.export = Some(Exporting { progress: 0.0, cancel: cancel.clone() });
        self.notice = None;
        let (tx, ctx2) = (self.tx.clone(), ctx.clone());
        std::thread::spawn(move || {
            let (tx2, c2) = (tx.clone(), ctx2.clone());
            let res = ffmpeg::export(&bins, &job, &cancel, &|p| {
                let _ = tx2.send(Msg::Progress(p));
                c2.request_repaint();
            });
            let _ = tx.send(Msg::Done(res.map(|_| job.output.clone())));
            ctx2.request_repaint();
        });
    }

    // ---------------------------------------------------------------- UI pieces

    fn ui_top(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        // Picks and list edits are collected during the layout and carried out
        // after it, when the frame's borrows are done with: each one re-probes
        // or re-merges, which starts over from a clean window.
        let mut opening: Option<PathBuf> = None;
        let mut adding: Option<Vec<PathBuf>> = None;
        let mut moving: Option<(usize, usize)> = None;
        let mut removing: Option<usize> = None;
        let busy = self.export.is_some();
        ui.add_space(6.0);
        ui.horizontal(|ui| {
            let ready = self.bins().is_some();
            // With nothing open, *Open file* and *Add files* are the same
            // button, so only the multi-file one is shown - the picker for one
            // file is the same dialog anyway.
            let has_file = self.info.is_some() || self.loading || !self.entries.is_empty();
            if has_file && ui.add_enabled(!busy && ready, egui::Button::new("Open file...")).clicked() {
                if self.wants_discard_confirm() {
                    // Nothing is picked before the answer: discarding the open
                    // file is the decision, and a file dialog on top of it
                    // would be asking for a file that might never be used.
                    self.confirm_discard = Some(Discard::Open);
                } else if let Some(p) = pick_video() {
                    opening = Some(p);
                }
            }
            // Add sits beside Open: it appends files to what is open, and from
            // two files on they are merged into one video.
            if ui
                .add_enabled(!busy && !self.loading && ready, egui::Button::new("Add files..."))
                .on_hover_text(
                    "Add more files after this one, in the order picked. Two or more videos are \
                     merged into one that plays, crops and trims as a whole; audio goes under an \
                     open video, or into an open sound's own list.",
                )
                .clicked()
            {
                if let Some(ps) = pick_videos() {
                    adding = Some(ps);
                }
            }
            // Clear sits to the right of the picker and is always laid out:
            // with no file it is greyed out rather than gone, so the row never
            // rearranges itself under the pointer. A file still being read
            // counts as open, so a slow or wrong pick can be undone.
            if ui
                .add_enabled(!busy && has_file, egui::Button::new("Clear"))
                .on_hover_text("Close this file and go back to the drop area")
                .clicked()
            {
                if self.wants_discard_confirm() {
                    self.confirm_discard = Some(Discard::Clear);
                } else {
                    self.clear();
                }
            }
            if let Some(info) = &self.info {
                let name = self.shown_name().unwrap_or_default();
                ui.label(RichText::new(name).strong());
                let about = if info.has_video() {
                    format!(
                        "{}x{}   {}   {}{}",
                        info.width,
                        info.height,
                        fmt_time(info.duration),
                        info.v_codec,
                        info.a_codec.as_ref().map(|a| format!(" / {a}")).unwrap_or_default()
                    )
                } else {
                    format!("{}   {}", fmt_time(info.duration), info.a_codec.as_deref().unwrap_or("audio"))
                };
                ui.label(RichText::new(about).weak());
            } else if self.loading {
                ui.spinner();
                if self.loading_files > 1 {
                    ui.label(format!("Reading {} files...", self.loading_files));
                } else {
                    ui.label("Reading file...");
                }
            }
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui.button("About").clicked() {
                    self.about_open = true;
                }
                // A newer release is one line, and the line is the link. It is
                // only drawn while the check is on: switching the check off
                // stops the program asking, and stops it pointing.
                if self.update_on {
                    if let Some(update::Checked::Newer(release)) = &self.update {
                        let text = RichText::new(format!("v{} is available", release.tag))
                            .color(Color32::from_rgb(130, 190, 250));
                        if ui
                            .add(egui::Link::new(text))
                            .on_hover_text(
                                "Opens the release page in your browser. finnCrop downloads nothing \
                                 itself: the new exe goes over the old one.",
                            )
                            .clicked()
                        {
                            update::open_in_browser(&release.url);
                        }
                    }
                }
            });
        });
        // The merge list, in the order the files are joined. A single file is
        // not a list, so this only appears once there is more than one.
        if self.entries.len() > 1 {
            ui.add_space(4.0);
            let editable = !busy && !self.loading;
            let n = self.entries.len();
            let mut resized: Vec<(usize, f64)> = Vec::new();
            let durations: Vec<f64> = self.entries.iter().map(|e| e.info.duration).collect();
            for i in 0..n {
                let name = self.entries[i]
                    .path
                    .file_name()
                    .map(|x| x.to_string_lossy().to_string())
                    .unwrap_or_default();
                let duration = self.entries[i].info.duration;
                let still = self.entries[i].info.still;
                // Where this part sits on the joined timeline.
                let start_at: f64 = self.entries.iter().take(i).map(|e| e.info.duration).sum();
                let mut end_at = start_at + duration;
                // A slide's end can move the switch point: the slide after it
                // takes the difference, so the end of that one stays put. A
                // video after it has its own length and cannot give any.
                let next_is_slide = i + 1 < n && self.entries[i + 1].info.still;
                let max_end = if i + 1 < n {
                    if next_is_slide {
                        start_at + duration + self.entries[i + 1].info.duration - 0.05
                    } else {
                        start_at + duration
                    }
                } else {
                    1.0e7
                };
                // A part that starts past the end of what will be written is
                // not shown at all; its name says so in red.
                let late = start_at >= self.end - 0.001;
                ui.horizontal(|ui| {
                    ui.label(RichText::new(format!("{}.", i + 1)).monospace().weak());
                    let name_text = if late {
                        RichText::new(name).strong().color(Color32::from_rgb(235, 90, 90))
                    } else {
                        RichText::new(name).strong()
                    };
                    ui.label(name_text);
                    // Every entry says when it ends, so the list reads as one
                    // timeline. A slide's end is a choice; a video's is its own
                    // length.
                    ui.label("End at");
                    if still {
                        let r = ui
                            .add_enabled(
                                editable,
                                egui::DragValue::new(&mut end_at)
                                    .range((start_at + 0.05)..=max_end)
                                    .speed(0.1)
                                    .custom_formatter(|v, _| fmt_time(v))
                                    .custom_parser(parse_time),
                            )
                            .on_hover_text("When this picture ends. The wheel moves it a second a notch.")
                            .on_disabled_hover_text("Wait for the file to finish opening.");
                        let mut moved = r.changed();
                        if editable && r.hovered() {
                            let notches = ui.input(|i| Self::volume_scroll_notches(&i.events));
                            let steps = Self::whole_notches(&mut self.bed_notches, notches);
                            if steps != 0.0 {
                                end_at = (end_at + steps as f64).clamp(start_at + 0.05, max_end);
                                moved = true;
                            }
                        }
                        if moved {
                            end_at = end_at.clamp(start_at + 0.05, max_end);
                            resized = end_edit(&durations, i, end_at, next_is_slide);
                        }
                    } else {
                        ui.label(RichText::new(fmt_time(start_at + duration)).monospace().weak());
                    }
                    if ui
                        .add_enabled(editable && i > 0, egui::Button::new("Up").small())
                        .on_hover_text("Move earlier in the merge")
                        .clicked()
                    {
                        moving = Some((i, i - 1));
                    }
                    if ui
                        .add_enabled(editable && i + 1 < n, egui::Button::new("Down").small())
                        .on_hover_text("Move later in the merge")
                        .clicked()
                    {
                        moving = Some((i, i + 1));
                    }
                    if ui
                        .add_enabled(editable, egui::Button::new("Remove").small())
                        .on_hover_text("Leave this file out and merge the rest")
                        .clicked()
                    {
                        removing = Some(i);
                    }
                });
            }
            if !resized.is_empty() {
                for (k, secs) in resized {
                    if let Some(e) = self.entries.get_mut(k) {
                        e.info.duration = secs.max(0.05);
                    }
                }
                // The switch point moved, or the whole got longer: the
                // timeline follows.
                self.retime(ctx);
            }
        }
        // The version stays visible even when a file is open, so the title bar
        // is still the place to read it from.
        let title = match self.shown_name() {
            Some(name) => format!("{name} - {}", version_line()),
            None => version_line(),
        };
        if title != self.title {
            ctx.send_viewport_cmd(egui::ViewportCommand::Title(title.clone()));
            self.title = title;
        }
        if let Some(p) = opening {
            self.open_all(ctx, vec![p]);
        } else if let Some(ps) = adding {
            self.take_files(ctx, ps, true);
        } else if let Some((from, to)) = moving {
            self.move_entry(ctx, from, to);
        } else if let Some(i) = removing {
            self.remove_entry(ctx, i);
        }
        ui.add_space(6.0);
    }

    fn ui_center(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        if matches!(self.bins, BinsState::Preparing) {
            ui.vertical_centered(|ui| {
                ui.add_space(ui.available_height() * 0.3);
                ui.spinner();
                ui.add_space(8.0);
                ui.heading("Getting FFmpeg ready");
                ui.add_space(6.0);
                ui.label(RichText::new("This happens once, on the first run.").weak());
            });
            return;
        }
        if let BinsState::Failed(msg) = &self.bins {
            let msg = msg.clone();
            let mut retry = false;
            ui.vertical_centered(|ui| {
                ui.add_space(ui.available_height() * 0.3);
                ui.heading("FFmpeg could not be prepared");
                ui.add_space(6.0);
                ui.label(msg);
                ui.add_space(10.0);
                if ui.button("Try again").clicked() {
                    retry = true;
                }
            });
            if retry {
                self.prepare(ctx);
            }
            return;
        }

        let Some(info) = self.info.clone() else {
            ui.vertical_centered(|ui| {
                ui.add_space(ui.available_height() * 0.32);
                if self.loading {
                    ui.spinner();
                } else {
                    ui.heading("Drop a video, a picture or an audio file here");
                    ui.add_space(6.0);
                    ui.label(RichText::new("or use Add files... above. Drop several files together to merge them.").weak());
                    if let Some(Notice::Error(e)) = &self.notice {
                        ui.add_space(12.0);
                        ui.colored_label(Color32::from_rgb(230, 100, 100), e);
                    }
                }
            });
            return;
        };

        // A sound file has no picture to crop; its waveform is what is drawn.
        if !info.has_video() {
            self.ui_waveform(ui, &info);
            return;
        }

        let (fw, fh) = (info.width as f32, info.height as f32);
        let area = ui.available_rect_before_wrap();
        ui.allocate_rect(area, Sense::hover());
        let avail = area.shrink(8.0);
        let busy = self.export.is_some();
        let playing = self.is_playing();
        let cropped = !self.crop.is_full(fw, fh);

        // While a cropped clip plays, the decoder hands over just the crop, so
        // the preview *is* the selection - the picture the file will hold, and
        // nothing around it. Paused, the whole frame is shown, fitted to the
        // window and then zoomed by the wheel.
        let (cw, ch) = if playing && cropped {
            (self.crop.w().max(1.0), self.crop.h().max(1.0))
        } else {
            (fw, fh)
        };
        let fit = (avail.width() / cw).min(avail.height() / ch).max(0.01);
        let view = |zoom: f32, pan: Vec2| {
            let scale = fit * zoom;
            (scale, Rect::from_center_size(avail.center() + pan, vec2(cw * scale, ch * scale)))
        };
        let (mut scale, mut disp) =
            view(if playing { 1.0 } else { self.zoom }, if playing { Vec2::ZERO } else { self.pan });

        // The picture only answers the pointer where the panel can show it: a
        // zoomed one is larger than the panel, and must not take clicks from
        // the bar below.
        let resp = ui.interact(disp.expand(6.0).intersect(area), ui.id().with("crop_area"), Sense::click_and_drag());

        // The right button belongs to the picture, not to the box: it pans and
        // nothing else, even when it is pressed on a handle.
        let right_held = ui.input(|i| i.pointer.button_down(egui::PointerButton::Secondary));

        if !playing {
            // The wheel zooms around the pointer, so the pixel under it stays
            // under it while the picture grows and shrinks.
            let zoom_before = self.zoom;
            if resp.hovered() {
                let scroll = ui.input(|i| i.raw_scroll_delta.y);
                if scroll != 0.0 {
                    self.zoom = (self.zoom * (scroll * 0.0025).exp()).clamp(1.0, 8.0);
                    if let Some(p) = resp.hover_pos() {
                        let anchor = (p - disp.min) / scale.max(0.01);
                        let ns = fit * self.zoom;
                        self.pan = p - anchor * ns + vec2(cw, ch) * ns / 2.0 - avail.center();
                    }
                }
            }
            // Right-drag pans, the way a map does.
            let (delta, pointer) = ui.input(|i| (i.pointer.delta(), i.pointer.interact_pos()));
            if right_held && pointer.is_some_and(|p| area.contains(p)) && self.zoom > 1.0 {
                self.pan += delta;
            }
            // Keep the picture over the window: it cannot be dragged off into
            // the dark, and a fitted one cannot move at all.
            let (_, fitted) = view(self.zoom, self.pan);
            let room = (fitted.size() - avail.size()) / 2.0;
            self.pan = vec2(
                self.pan.x.clamp(-room.x.max(0.0), room.x.max(0.0)),
                self.pan.y.clamp(-room.y.max(0.0), room.y.max(0.0)),
            );
            let (s2, d2) = view(self.zoom, self.pan);
            scale = s2;
            disp = d2;

            // A zoomed picture is grabbed larger, so one video pixel keeps a
            // pixel of its own on screen.
            if self.zoom != zoom_before && !self.frame_in_flight && self.pending_t.is_none() {
                let size = self.still_size(&info);
                if self.texture.as_ref().map(|t| t.size()) != Some([size.0, size.1]) {
                    self.pending_t = Some(self.pos);
                }
            }
        }
        self.disp = disp;
        self.scale = scale;

        // Frame.
        let painter = ui.painter_at(area);
        painter.rect_filled(disp, 0.0, Color32::BLACK);
        match &self.texture {
            Some(tex) => {
                painter.image(tex.id(), disp, Rect::from_min_max(pos2(0.0, 0.0), pos2(1.0, 1.0)), Color32::WHITE);
            }
            None => {
                painter.text(
                    disp.center(),
                    egui::Align2::CENTER_CENTER,
                    "Loading preview...",
                    egui::FontId::proportional(16.0),
                    Color32::GRAY,
                );
            }
        }

        // Crop interaction.
        let to_screen = |c: &CropRect| CropRect {
            x0: disp.left() + c.x0 * scale,
            y0: disp.top() + c.y0 * scale,
            x1: disp.left() + c.x1 * scale,
            y1: disp.top() + c.y1 * scale,
        };
        // A click on the picture pauses, the way a player behaves.
        if playing && resp.clicked() {
            self.stop_playback();
        }
        if !busy && !playing {
            let sr = to_screen(&self.crop);
            let hover = resp.hover_pos().and_then(|p| crop::hit_test(&sr, p.x, p.y, 10.0));
            // Only the primary button drags the box. egui reports a drag for
            // every button, so without this a right-drag would move the box
            // while it panned the picture under it.
            let primary = egui::PointerButton::Primary;
            if resp.drag_started_by(primary) {
                let origin = ui.input(|i| i.pointer.press_origin());
                let rect = self.crop;
                self.drag = origin
                    .and_then(|p| crop::hit_test(&sr, p.x, p.y, 10.0).map(|handle| Drag { handle, origin: p, rect }));
            }
            if resp.dragged_by(primary) {
                if let (Some(d), Some(p)) = (self.drag, resp.interact_pointer_pos()) {
                    // Every frame starts from the box the drag began with, so
                    // a slow drag is never rounded away by the snapping.
                    let mut r = d.rect;
                    let delta = (p - d.origin) / scale.max(0.01);
                    crop::apply_drag(&mut r, d.handle, delta.x, delta.y, fw, fh, 16.0, self.aspect.ratio());
                    if self.disable_smoothing {
                        crop::snap(&mut r, fw, fh);
                    }
                    self.crop = r;
                }
            }
            if resp.drag_stopped() {
                self.drag = None;
            }
            if let Some(h) = self.drag.map(|d| d.handle).or(hover).filter(|_| !right_held) {
                ctx.set_cursor_icon(match h {
                    Handle::Move => CursorIcon::Move,
                    Handle::N | Handle::S => CursorIcon::ResizeVertical,
                    Handle::E | Handle::W => CursorIcon::ResizeHorizontal,
                    Handle::NE | Handle::SW => CursorIcon::ResizeNeSw,
                    Handle::NW | Handle::SE => CursorIcon::ResizeNwSe,
                });
            } else if right_held && self.zoom > 1.0 {
                ctx.set_cursor_icon(CursorIcon::Grabbing);
            }
        }

        // Overlay. Not while playing: there a dimmed crop box would just get in
        // the way of the thing the user is watching.
        if !self.is_playing() {
            let sr = to_screen(&self.crop);
            let dim = Color32::from_black_alpha(150);
            let r = |x0: f32, y0: f32, x1: f32, y1: f32| Rect::from_min_max(pos2(x0, y0), pos2(x1, y1));
            painter.rect_filled(r(disp.left(), disp.top(), disp.right(), sr.y0), 0.0, dim);
            painter.rect_filled(r(disp.left(), sr.y1, disp.right(), disp.bottom()), 0.0, dim);
            painter.rect_filled(r(disp.left(), sr.y0, sr.x0, sr.y1), 0.0, dim);
            painter.rect_filled(r(sr.x1, sr.y0, disp.right(), sr.y1), 0.0, dim);
            let box_rect = r(sr.x0, sr.y0, sr.x1, sr.y1);
            let thin = Stroke::new(1.0_f32, Color32::from_white_alpha(80));
            for i in 1..3 {
                let f = i as f32 / 3.0;
                let x = sr.x0 + (sr.x1 - sr.x0) * f;
                let y = sr.y0 + (sr.y1 - sr.y0) * f;
                painter.line_segment([pos2(x, sr.y0), pos2(x, sr.y1)], thin);
                painter.line_segment([pos2(sr.x0, y), pos2(sr.x1, y)], thin);
            }
            painter.rect_stroke(box_rect, 0.0, Stroke::new(2.0_f32, Color32::WHITE));
            let (mx, my) = ((sr.x0 + sr.x1) / 2.0, (sr.y0 + sr.y1) / 2.0);
            for p in [
                pos2(sr.x0, sr.y0),
                pos2(sr.x1, sr.y0),
                pos2(sr.x0, sr.y1),
                pos2(sr.x1, sr.y1),
                pos2(mx, sr.y0),
                pos2(mx, sr.y1),
                pos2(sr.x0, my),
                pos2(sr.x1, my),
            ] {
                let hr = Rect::from_center_size(p, vec2(9.0, 9.0));
                painter.rect_filled(hr, 1.5, Color32::WHITE);
                painter.rect_stroke(hr, 1.5, Stroke::new(1.0_f32, Color32::from_gray(60)));
            }
        }

        // Drop highlight. Several files dropped together are merged.
        let hovering = ctx.input(|i| i.raw.hovered_files.len());
        if hovering > 0 {
            painter.rect_filled(area, 0.0, Color32::from_rgba_unmultiplied(40, 90, 160, 120));
            painter.text(
                area.center(),
                egui::Align2::CENTER_CENTER,
                if hovering > 1 { "Drop to merge" } else { "Drop to open" },
                egui::FontId::proportional(26.0),
                Color32::WHITE,
            );
        }
    }

    /// What a sound file shows in place of a picture: its waveform, with what
    /// is outside the trim dimmed and the playhead drawn through it.
    fn ui_waveform(&self, ui: &mut egui::Ui, info: &VideoInfo) {
        let area = ui.available_rect_before_wrap();
        ui.allocate_rect(area, Sense::hover());
        let painter = ui.painter_at(area);
        painter.rect_filled(area, 0.0, Color32::BLACK);
        let track = area.shrink2(vec2(12.0, 24.0));
        let dur = info.duration.max(0.001);
        let x = |t: f64| track.left() + (t / dur).clamp(0.0, 1.0) as f32 * track.width();
        let mid = track.center().y;
        let half = (track.height() / 2.0 - 4.0).max(4.0);
        match &self.waveform {
            Some(w) => {
                let n = w.len().max(1);
                let stroke = Stroke::new(1.0_f32, Color32::from_rgb(90, 170, 230));
                for (i, (lo, hi)) in w.iter().enumerate() {
                    let px = track.left() + i as f32 / n as f32 * track.width();
                    let top = mid - hi.clamp(-1.0, 1.0) * half;
                    let bot = mid - lo.clamp(-1.0, 1.0) * half;
                    painter.line_segment([pos2(px, top), pos2(px, bot.max(top + 1.0))], stroke);
                }
            }
            None => {
                painter.text(
                    track.center(),
                    egui::Align2::CENTER_CENTER,
                    "Reading waveform...",
                    egui::FontId::proportional(16.0),
                    Color32::GRAY,
                );
            }
        }
        // Outside the trim is dimmed, the way the crop box dims the rest of a
        // video.
        let dim = Color32::from_black_alpha(150);
        painter.rect_filled(
            Rect::from_min_max(track.left_top(), pos2(x(self.start), track.bottom())),
            0.0,
            dim,
        );
        painter.rect_filled(
            Rect::from_min_max(pos2(x(self.end), track.top()), track.right_bottom()),
            0.0,
            dim,
        );
        for t in [self.start, self.end] {
            painter.line_segment(
                [pos2(x(t), track.top()), pos2(x(t), track.bottom())],
                Stroke::new(1.5_f32, Color32::from_gray(220)),
            );
        }
        let px = x(self.pos);
        painter.line_segment(
            [pos2(px, track.top() - 6.0), pos2(px, track.bottom() + 6.0)],
            Stroke::new(2.0_f32, Color32::from_rgb(255, 160, 40)),
        );
        painter.circle_filled(pos2(px, track.top() - 6.0), 4.0, Color32::from_rgb(255, 160, 40));
    }

    fn ui_bottom(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        let Some(info) = self.info.clone() else {
            return;
        };
        let plan = self.plan();
        let busy = self.export.is_some();
        let (fw, fh) = (info.width as f32, info.height as f32);
        ui.add_space(6.0);

        ui.add_enabled_ui(!busy, |ui| {
            // Timeline.
            if timeline::show(
                ui,
                info.duration,
                &mut self.pos,
                &mut self.start,
                &mut self.end,
                &self.keyframes,
                !info.still,
            ) {
                // Seeking does not end playback: the sound stops while the
                // playhead is being moved (there is nothing sensible to hear
                // from the old place) and starts again from the new one when
                // the button is let go. A paused window only takes a new frame.
                if self.is_playing() {
                    self.stop_playback();
                    self.resume_after_seek = true;
                }
                self.pos = self.pos.clamp(0.0, (info.duration - 0.05).max(0.0));
                if info.has_video() {
                    self.pending_t = Some(self.pos);
                }
            }
            if self.resume_after_seek && ui.input(|i| !i.pointer.any_down()) {
                self.resume_after_seek = false;
                self.start_playback(ctx);
            }
            ui.horizontal(|ui| {
                let label = if self.is_playing() { "Pause" } else { "Play" };
                // A sound file has nothing to play silently: without the sound
                // switch there would be no sound and no picture either.
                let playable = !info.still;
                let play = ui
                    .add_enabled(playable, egui::Button::new(label).min_size(vec2(60.0, 20.0)))
                    .on_hover_text("Play from the playhead to the end of the trim (Space)")
                    .on_disabled_hover_text(if info.still {
                        "A picture is one frame; there is nothing to play."
                    } else {
                        "Turn Sound on to hear an audio file."
                    })
                    .clicked();
                if play {
                    self.toggle_play(ctx);
                }
                ui.separator();
                if ui
                    .add_enabled(!info.still, egui::Button::new("Set start"))
                    .on_hover_text("Trim start = current position")
                    .on_disabled_hover_text("A picture has no start; the end of the trim sets the clip's length.")
                    .clicked()
                {
                    self.start = self.pos.min(self.end - 0.05).max(0.0);
                }
                ui.label(RichText::new(fmt_time(self.start)).monospace());
                ui.separator();
                ui.label(RichText::new(format!("Position {}", fmt_time(self.pos))).monospace().weak());
                ui.separator();
                ui.label(RichText::new(fmt_time(self.end)).monospace());
                if ui.button("Set end").on_hover_text("Trim end = current position").clicked() {
                    self.end = self.pos.max(self.start + 0.05).min(info.duration);
                }
                if ui.button("Reset trim").clicked() {
                    self.start = 0.0;
                    self.end = info.duration;
                }
                // A preview setting, not an output one, so it sits next to the
                // other trims rather than with the format choices.
                if ui
                    .checkbox(&mut self.disable_smoothing, "Disable video smoothing")
                    .on_hover_text(
                        "Preview only: draws whole pixels instead of a smoothed picture, and makes \
                         the crop edges land on whole pixels. The saved file is not affected.\n\
                         Scroll over the picture to zoom; right-drag pans a zoomed one.",
                    )
                    .changed()
                    && !self.is_playing()
                    && self.info.is_some()
                {
                    // The sampling is fixed when the texture is uploaded, so
                    // the frame has to be grabbed again to change it.
                    self.pending_t = Some(self.pos);
                }
            });

            ui.add_space(4.0);
            // Aspect presets. A sound file has no picture to shape, so the row
            // is not there at all.
            let crop_before = self.crop;
            if info.has_video() {
                ui.horizontal_wrapped(|ui| {
                    ui.label("Aspect:");
                    for a in Aspect::ALL {
                        if ui.selectable_label(self.aspect == a, a.label()).clicked() {
                            self.aspect = a;
                            if let Some(ra) = a.ratio() {
                                self.crop = crop::fit_aspect(fw, fh, ra);
                                if self.disable_smoothing {
                                    crop::snap(&mut self.crop, fw, fh);
                                }
                            }
                        }
                    }
                    if ui.button("Reset crop").clicked() {
                        self.crop = CropRect::full(fw, fh);
                        self.aspect = Aspect::Free;
                    }
                    // The running decoder was started with the crop it was given
                    // then; showing its frames in the new crop's box would
                    // stretch them, so playback starts again with the new one.
                    if self.crop != crop_before && self.is_playing() {
                        self.stop_playback();
                        self.start_playback(ctx);
                    }
                    // The saved size, right where the crop is read: a box that
                    // drags like the volume one (and takes the wheel), only ever
                    // down from the crop, with the other side following its
                    // ratio.
                    let (_, ch, cx, cy) = self.crop.to_pixels(info.width, info.height);
                    let ch = ch.max(2);
                    ui.separator();
                    ui.label("Downscale Y:");
                    let mut h = self.out_height.unwrap_or(ch).clamp(2, ch);
                    let r = ui.add(
                        egui::DragValue::new(&mut h)
                            .range(2..=ch)
                            .speed(0.0)
                            .max_decimals(0)
                            .suffix(" px"),
                    );
                    if ui
                        .add_enabled(self.out_height.is_some(), egui::Button::new("Reset").small())
                        .on_hover_text("Back to the crop's own size")
                        .on_disabled_hover_text("It is already at its own size")
                        .clicked()
                    {
                        self.out_height = None;
                    }
                    let mut set = r.changed();
                    if r.dragged() {
                        // The mouse's own travel, as for the volume: the
                        // pointer stops at the screen's edge, the mouse does not.
                        // The part of a pixel that has not arrived yet is kept,
                        // or a slow drag would move nothing at all.
                        let moved = ui.input(|i| Self::volume_drag_points(&i.events, i.pointer.delta(), i.pixels_per_point));
                        if moved != 0.0 {
                            let x = h as f32 + self.downscale_frac + moved;
                            let whole = x.floor();
                            self.downscale_frac = x - whole;
                            h = (whole.max(2.0).min(ch as f32)) as u32;
                            if h <= 2 || h >= ch {
                                self.downscale_frac = 0.0;
                            }
                            set = true;
                        }
                    }
                    if r.drag_stopped() {
                        self.downscale_frac = 0.0;
                    }
                    if r.hovered() {
                        let notches = ui.input(|i| Self::volume_scroll_notches(&i.events));
                        let n = Self::whole_notches(&mut self.bed_notches, notches);
                        if n != 0.0 {
                            h = ((h as f32 + n * 16.0) as u32).clamp(2, ch);
                            set = true;
                        }
                    }
                    if set {
                        // An odd height is kept even, since the encoders need
                        // that, and the full height means no downscale at all.
                        self.out_height = if h >= ch { None } else { Some(h & !1) };
                    }
                    let (ow, oh) = self.output_size(&info);
                    ui.label(RichText::new(format!("   cropped: {ow} x {oh}  at ({cx}, {cy})")).monospace().weak());
                });
            }

            ui.add_space(2.0);
            // Output options.
            let joined = self.joined();
            ui.horizontal_wrapped(|ui| {
                ui.label("Format:");
                // The combo closes on any click inside it; ticking *Use GPU* is
                // a switch, not a choice, so it is opened again right after.
                let format_popup = ui.make_persistent_id(egui::Id::new("format")).with("popup");
                let mut keep_format_open = false;
                egui::ComboBox::from_id_salt("format").selected_text(self.format_label(self.format)).show_ui(ui, |ui| {
                    // The GPU switch belongs to the format row: with it on, the
                    // entries say whether the graphics card or the processor
                    // writes them. Only MP4, MKV and MOV can hold the HEVC the
                    // card writes; the rest stay usable on the CPU.
                    let hw_here = self.bins().and_then(|b| ffmpeg::hw_encoder(&b));
                    if ui
                        .add_enabled(hw_here.is_some(), egui::Checkbox::new(&mut self.gpu, "Use GPU"))
                        .on_hover_text(
                            "Encodes the video as HEVC on the graphics card instead of the CPU - much \
                             faster on a long video, at a slightly larger file for the same look.",
                        )
                        .on_disabled_hover_text("No hardware HEVC encoder answered on this machine; the CPU is used.")
                        .changed()
                    {
                        keep_format_open = true;
                    }
                    if hw_here.is_none() {
                        self.gpu = false;
                    }
                    ui.separator();
                    for f in [
                        OutFormat::Same,
                        OutFormat::Mp4,
                        OutFormat::Mkv,
                        OutFormat::Mov,
                        OutFormat::Gif,
                        OutFormat::Audio,
                        OutFormat::Mp3,
                    ] {
                        // A sound file has no picture for a video format to
                        // hold: only the audio formats are offered for it.
                        if !info.has_video()
                            && matches!(f, OutFormat::Mp4 | OutFormat::Mkv | OutFormat::Mov | OutFormat::Gif)
                        {
                            continue;
                        }
                        // A picture has no sound to extract, and no container
                        // of its own to copy: the two audio formats are gone
                        // from the list and "Same as source" is greyed out,
                        // because a picture is written as MP4. A merge has no
                        // single source container either, so it greys the same
                        // item out; its sound can still be extracted.
                        if info.still && f.is_audio() {
                            continue;
                        }
                        if (info.still || joined) && f == OutFormat::Same {
                            let why = if info.still {
                                "A picture is written as MP4; there is no source container to keep."
                            } else {
                                "A merged video is written as MP4; there is no single source container to keep."
                            };
                            ui.add_enabled(false, egui::SelectableLabel::new(false, self.format_label(f)))
                                .on_disabled_hover_text(why);
                            continue;
                        }
                        let label = self.format_label(f);
                        ui.selectable_value(&mut self.format, f, label);
                    }
                });
                if keep_format_open {
                    ui.memory_mut(|m| m.open_popup(format_popup));
                }
                let reencode = plan
                    .as_ref()
                    .map(|p| p.mode == Mode::Video || (p.mode == Mode::Audio && self.format == OutFormat::Mp3))
                    .unwrap_or(false);
                ui.add_enabled_ui(reencode, |ui| {
                    egui::ComboBox::from_id_salt("quality").selected_text(self.quality.label()).show_ui(ui, |ui| {
                        for q in [Quality::High, Quality::Medium, Quality::Small] {
                            ui.selectable_value(&mut self.quality, q, q.label());
                        }
                    });
                })
                .response
                .on_hover_text("The picture's frame rate and size, or the MP3 bitrate.");
                let gif = plan.as_ref().map(|p| p.mode == Mode::Gif).unwrap_or(false);
                ui.add_enabled(
                    !gif,
                    egui::Checkbox::new(&mut self.keep_metadata, "Keep metadata"),
                )
                .on_hover_text(
                    "Off: removes tags such as title, creation date, GPS location and encoder info.\nVideo and audio are not re-encoded just for this.",
                )
                .on_disabled_hover_text("A GIF has no place to keep the tags.");
            });
        });

        ui.add_space(2.0);
        let gif = plan.as_ref().map(|p| p.mode == Mode::Gif).unwrap_or(false);
        self.ui_audio(ui, ctx, gif);

        ui.add_space(4.0);
        // GIF is the only mode with something worth announcing: its size, rate
        // and colour count are chosen by the quality step. A cut is just a cut.
        if let Some(p) = &plan {
            if let Mode::Gif = p.mode {
                let g = p.gif.unwrap_or_default();
                ui.colored_label(
                    Color32::from_rgb(240, 180, 90),
                    format!(
                        "GIF: {} x {} at {} fps, {} colours, silent, loops forever. Re-encoded in two passes.",
                        g.width, g.height, g.fps, g.colors
                    ),
                );
                if !self.music.is_empty() {
                    ui.label(RichText::new("A GIF has no sound; the added audio is left out.").weak());
                }
            }
            if p.mode == Mode::Audio {
                let codec = info.a_codec.as_deref().unwrap_or("the sound");
                let level = p.volume.map(|g| format!(", volume {}", pct(g))).unwrap_or_default();
                let text = if self.format == OutFormat::Mp3 {
                    format!(
                        "Audio only: {codec} converted to MP3 at {} kbps{level}. No picture is written.",
                        self.quality.mp3_kbps()
                    )
                } else if p.volume.is_some() {
                    format!("Audio only: {codec} re-encoded into .{}{level}. No picture is written.", p.out_ext)
                } else {
                    format!("Audio only: {codec} copied as it is into .{}. No picture is written.", p.out_ext)
                };
                ui.label(RichText::new(text).weak());
            }
            // Always shown: the length of what Save would write is worth
            // knowing before anything is changed, not only after a trim. The
            // sound's level is said on the same line, at the right.
            ui.horizontal(|ui| {
                ui.label(RichText::new(format!("Output length {}", fmt_time(p.dur))).weak());
                if let Some(g) = p.volume {
                    if p.mode != Mode::Audio {
                        ui.add_space(24.0);
                        ui.label(
                            RichText::new(format!(
                                "Sound at {}: the audio is re-encoded, the picture is not.",
                                pct(g)
                            ))
                            .weak(),
                        );
                    }
                }
            });
            if self.keep_audio && ffmpeg::audio_needs_aac(&info, &p.out_ext) {
                ui.label(
                    RichText::new(format!(
                        "Audio is converted to AAC: {} in .{} plays in few players.",
                        info.a_codec.as_deref().unwrap_or("this audio"),
                        p.out_ext
                    ))
                    .weak(),
                );
            }
            if let Some(w) = &p.warn {
                ui.colored_label(Color32::from_rgb(230, 100, 100), w);
            }
        }

        ui.add_space(6.0);
        ui.horizontal(|ui| {
            let ok = plan.as_ref().map(|p| p.can_save && p.warn.is_none()).unwrap_or(false);
            if ui
                .add_enabled(ok && !busy, egui::Button::new("Save...").min_size(vec2(96.0, 28.0)))
                .on_disabled_hover_text("Crop the video, trim it, or turn off Keep metadata first.")
                .clicked()
            {
                self.start_export(ctx);
            }
            if let Some(e) = &self.export {
                ui.add(egui::ProgressBar::new(e.progress).desired_width(280.0).show_percentage());
                if ui.button("Cancel").clicked() {
                    e.cancel.store(true, Ordering::Relaxed);
                }
            } else if let Some(n) = self.notice.clone() {
                match n {
                    Notice::Info(s) => {
                        ui.label(s);
                    }
                    Notice::Error(s) => {
                        ui.colored_label(Color32::from_rgb(230, 100, 100), s);
                    }
                    Notice::Saved(p) => {
                        let name = p.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
                        ui.colored_label(Color32::from_rgb(110, 200, 140), format!("Saved {name}"));
                        if ui.button("Show in folder").clicked() {
                            reveal(&p);
                        }
                    }
                }
            }
        });
        ui.add_space(8.0);
    }

    /// The music row under the format row: the files added under the video,
    /// their order, and how they are laid out. A GIF has no sound, so the
    /// whole row is dimmed for it.
    fn ui_audio(&mut self, ui: &mut egui::Ui, ctx: &egui::Context, gif: bool) {
        let mut add: Option<Vec<PathBuf>> = None;
        let mut remove: Option<usize> = None;
        let mut resized_level: Option<(usize, f32)> = None;
        // Nothing here may be changed while a save is running: the job was
        // built from these very numbers.
        let busy = self.export.is_some();
        // The bed settings before this frame, to hear a change in the running
        // preview once it is made (see the end of the function). The levels are
        // not here: they are applied to the running sound directly.
        let before = (self.fade_in, self.fade_out, self.fade_in_on, self.fade_out_on, self.crossfade, self.crossfade_secs, self.loop_music);
        let xf_before = (self.crossfade, self.crossfade_secs);
        let follow_before = self.follow_audio;
        let has = !self.music.is_empty();
        // A sound file's fades are its own, so they work with no bed added;
        // under a video they are the bed's, and mean nothing without one.
        let talkative = self.info.as_ref().is_some_and(|i| !i.has_video());
        let fadeable = has || talkative;
        let mut retime_later = false;
        // The crossfade has something to blend when the open sound is several
        // files, or when two or more files were added.
        let main_audio_many = self.entries.len() > 1 && self.entries.iter().all(|e| !e.info.has_video());
        let xfade_usable = main_audio_many || self.music.len() > 1;
        ui.add_enabled_ui(!gif && !busy, |ui| {
            ui.horizontal_wrapped(|ui| {
                ui.label("Audio:");
                if ui
                    .button("Add audio...")
                    .on_hover_text("Adds music or other sound under the video. Several files play one after another.")
                    .clicked()
                {
                    if let Some(ps) = pick_audio() {
                        add = Some(ps);
                    }
                }
                ui.label("Master volume");
                // A level is worth setting whenever there is any sound at all,
                // not only once a file has been added under it.
                let audible = has || self.info.as_ref().is_some_and(|i| i.a_codec.is_some());
                let r = ui.add_enabled(
                    audible,
                    // The drag itself is done below, from the mouse's own
                    // movement, exactly as the preview's volume box does: egui
                    // would move the number by the pointer's position, which
                    // stops at the edge of the screen mid-drag.
                    egui::DragValue::new(&mut self.music_volume)
                        .range(0.0..=200.0)
                        .speed(0.0)
                        .max_decimals(0)
                        .suffix(" %"),
                )
                .on_hover_text(
                    "How loud the added audio is in the mix, under each file's own percentage. \
                     Drag it, scroll over it for 5% a notch, or click and type a number.",
                )
                .on_disabled_hover_text("Open something with sound first.");
                let mut bed_moved = false;
                if audible && r.hovered() {
                    let notches = ui.input(|i| Self::volume_scroll_notches(&i.events));
                    let n = Self::whole_notches(&mut self.bed_notches, notches);
                    if n != 0.0 {
                        self.music_volume = (self.music_volume + n * 5.0).clamp(0.0, 200.0);
                        bed_moved = true;
                    }
                }
                if audible && r.dragged() {
                    // The same feel as the main volume box: a sixth of a
                    // percent per point of the mouse's travel, and it keeps
                    // going where the pointer cannot.
                    let moved = ui.input(|i| Self::volume_drag_points(&i.events, i.pointer.delta(), i.pixels_per_point));
                    if moved != 0.0 {
                        self.music_volume = (self.music_volume + moved * VOLUME_PER_POINT).clamp(0.0, 200.0);
                        bed_moved = true;
                    }
                }
                if r.drag_stopped() || r.lost_focus() {
                    // The drag moves in halves; what is shown, and saved, is
                    // the whole percent.
                    self.music_volume = self.music_volume.round();
                }
                if bed_moved {
                    // The sound plays the bed through a gain of its own, so the
                    // change is heard at once - no restart, exactly like the
                    // main volume box.
                    self.volume_changed();
                }
                // Fades, crossfade, loop and the bed's volume mean nothing
                // until there is a file under them, so they are dimmed until
                // the first is added - their values are kept for the next one.
                ui.checkbox(&mut self.fade_in_on, "fade in");
                Self::seconds_box(ui, &mut self.fade_in, &mut self.bed_notches, fadeable && self.fade_in_on, 600.0);
                ui.checkbox(&mut self.fade_out_on, "fade out");
                Self::seconds_box(ui, &mut self.fade_out, &mut self.bed_notches, fadeable && self.fade_out_on, 600.0);
                ui.add_enabled(xfade_usable, egui::Checkbox::new(&mut self.crossfade, "crossfade"))
                    .on_hover_text(
                        "Blends each file into the next instead of butting them together: the main \
                         sound when it is several audio files, otherwise the added audio.",
                    )
                    .on_disabled_hover_text("Open two or more sounds, or add two or more audio files.");
                Self::seconds_box(ui, &mut self.crossfade_secs, &mut self.bed_notches, self.crossfade && xfade_usable, 60.0);
                // The two loops pull the length in opposite directions, so
                // ticking one clears the other.
                // Repeating the audio only means something while the video is
                // the longer one - and while it is on, so it can be turned off.
                let clip_len = self
                    .base_len
                    .unwrap_or_else(|| self.info.as_ref().map(|i| i.duration).unwrap_or(0.0));
                let audio_loop_usable = has && (self.loop_music || self.bed_len() <= clip_len + 0.05);
                if ui
                    .add_enabled(audio_loop_usable, egui::Checkbox::new(&mut self.loop_music, "Loop audio and follow video length"))
                    .on_hover_text("On: the added audio repeats when the video is longer than it. Off: the rest is silent.")
                    .on_disabled_hover_text(if has {
                        "The audio is already longer than the video."
                    } else {
                        "Add a file first."
                    })
                    .changed()
                    && self.loop_music
                {
                    self.loop_video = false;
                }
                if ui
                    .add_enabled(
                        self.loop_video_usable(),
                        egui::Checkbox::new(&mut self.loop_video, "Loop video and follow audio length"),
                    )
                    .on_hover_text(
                        "The video repeats until the added audio has played once, and the clip becomes \
                         as long as that audio.",
                    )
                    .on_disabled_hover_text(if self.pictures_only() {
                        "A picture already follows the audio below."
                    } else {
                        "Add audio longer than the video first."
                    })
                    .changed()
                {
                    if self.loop_video {
                        self.loop_music = false;
                    }
                    // The length follows the loop, so the timeline is redrawn.
                    retime_later = true;
                }
                // A single picture can take the bed's length for its own clip -
                // or a list of them, when the audio is what sets the pace;
                // anything with a real duration has nothing to follow.
                let picture_open = self.pictures_only();
                ui.add_enabled(picture_open, egui::Checkbox::new(&mut self.follow_audio, "picture follows audio"))
                    .on_hover_text("The pictures' length is the added audio's instead of their own.")
                    .on_disabled_hover_text("Only pictures have a length to follow the audio with.");
            });
            if retime_later {
                self.retime(ctx);
            }
            // The file's own sound is entry 0, so every level sits in one
            // place: its percentage, and Mute to leave it out.
            if let Some(info) = self.info.clone() {
                if info.a_codec.is_some() {
                    ui.horizontal(|ui| {
                        ui.label(RichText::new("0.").monospace().weak());
                        let name = if self.joined() {
                            let first = self.entries.first().and_then(|e| e.path.file_name()).map(|x| x.to_string_lossy().to_string()).unwrap_or_default();
                            format!("{first} + {}", self.entries.len() - 1)
                        } else {
                            info.path.file_name().map(|x| x.to_string_lossy().to_string()).unwrap_or_default()
                        };
                        ui.label(RichText::new(name).strong());
                        ui.label(RichText::new(fmt_time(info.duration)).monospace().weak());
                        let typed = ui.add(
                            egui::DragValue::new(&mut self.volume)
                                .range(0.0..=200.0)
                                .suffix("%")
                                .max_decimals(0)
                                .speed(0.0),
                        )
                        .on_hover_text(
                            "The file's own sound in the mix. Drag it, scroll over it for 5% a notch, \
                             or click and type a number.",
                        );
                        self.volume_box = typed.rect;
                        if typed.dragged() {
                            let moved = ui.input(|i| Self::volume_drag_points(&i.events, i.pointer.delta(), i.pixels_per_point));
                            if moved != 0.0 {
                                self.volume = (self.volume + moved * VOLUME_PER_POINT).clamp(0.0, 200.0);
                                self.volume_changed();
                            }
                        }
                        if typed.hovered() {
                            let notches = ui.input(|i| Self::volume_scroll_notches(&i.events));
                            let steps = Self::whole_notches(&mut self.volume_notches, notches);
                            if steps != 0.0 {
                                self.nudge_volume(steps);
                            }
                        } else {
                            // Half a notch left behind is not owed to the next visit.
                            self.volume_notches = 0.0;
                        }
                        if typed.changed() {
                            self.volume_changed();
                        }
                        if typed.drag_stopped() || typed.lost_focus() {
                            self.volume = self.volume.round();
                            self.volume_changed();
                        }
                        let muted = !self.keep_audio;
                        let label = if muted { "Unmute" } else { "Mute" };
                        if ui
                            .add_enabled(info.has_video(), egui::Button::new(label).small())
                            .on_hover_text("Leaves the file's own sound out of the saved file; the added audio stays.")
                            .on_disabled_hover_text("A sound file is its own sound.")
                            .clicked()
                        {
                            self.keep_audio = !self.keep_audio;
                            if self.is_playing() {
                                self.start_sound(self.pos, true);
                            }
                        }
                    });
                }
            }
            let n = self.music.len();
            for i in 0..n {
                let name = self.music[i]
                    .path
                    .file_name()
                    .map(|x| x.to_string_lossy().to_string())
                    .unwrap_or_default();
                let dur = fmt_time(self.music[i].duration);
                let mut vol = self.music[i].volume;
                ui.horizontal(|ui| {
                    ui.label(RichText::new(format!("{}.", i + 1)).monospace().weak());
                    ui.label(RichText::new(name).strong());
                    ui.label(RichText::new(dur).monospace().weak());
                    // This file's own level; the row's volume above is the
                    // master over all of them.
                    let r = ui
                        .add(
                            egui::DragValue::new(&mut vol)
                                .range(0.0..=200.0)
                                .speed(0.0)
                                .max_decimals(0)
                                .suffix(" %"),
                        )
                        .on_hover_text("This file's level in the bed; the row's volume is the master over all of them.");
                    let mut moved = r.changed();
                    if r.hovered() {
                        let notches = ui.input(|i| Self::volume_scroll_notches(&i.events));
                        let steps = Self::whole_notches(&mut self.bed_notches, notches);
                        if steps != 0.0 {
                            vol = (vol + steps * 5.0).clamp(0.0, 200.0);
                            moved = true;
                        }
                    }
                    if r.dragged() {
                        let points = ui.input(|i| Self::volume_drag_points(&i.events, i.pointer.delta(), i.pixels_per_point));
                        if points != 0.0 {
                            vol = (vol + points * VOLUME_PER_POINT).clamp(0.0, 200.0);
                            moved = true;
                        }
                    }
                    if r.drag_stopped() || r.lost_focus() {
                        vol = vol.round();
                        // What is shown, and saved, is the whole percent.
                        resized_level = Some((i, vol));
                    }
                    if moved {
                        resized_level = Some((i, vol));
                        if r.dragged() {
                            // Heard at once: while the box is dragged the whole
                            // bed is scaled by the ratio to the level it was
                            // started with (exact while one file plays), and
                            // letting go restarts the exact per-file mix.
                            let baked = self.music_baked.get(i).copied().unwrap_or(100.0);
                            self.live_bed_ratio = if baked > 0.5 { vol / baked } else { 1.0 };
                            self.volume_changed();
                        }
                    }
                    if r.drag_stopped() || r.lost_focus() {
                        self.live_bed_ratio = 1.0;
                        self.volume_changed();
                    }
                    if ui
                        .add_enabled(true, egui::Button::new("Remove").small())
                        .on_hover_text("Take this file out")
                        .clicked()
                    {
                        remove = Some(i);
                    }
                });
            }
        });
        if let Some(ps) = add {
            self.add_audio(ctx, ps);
        } else if let Some(i) = remove {
            if i < self.music.len() {
                self.music.remove(i);
                // The bed changed under the running preview: start it again
                // from where the picture is.
                if self.is_playing() {
                    self.start_sound(self.pos, true);
                }
            }
        }
        if let Some((i, v)) = resized_level {
            if let Some(t) = self.music.get_mut(i) {
                t.volume = v.max(0.0);
            }
            // The level is inside the decoded bed, so it is heard when the
            // sound starts again - at once for the wheel, on release for a drag.
            self.bed_dirty = true;
        }
        // A fade, crossfade or loop change restructures the bed, so it is heard
        // when the sound starts again: at once for a click or a key, and when
        // the button is let go for a drag. The levels need no restart - they
        // reach the running sound itself (see `volume_changed`).
        let after = (self.fade_in, self.fade_out, self.fade_in_on, self.fade_out_on, self.crossfade, self.crossfade_secs, self.loop_music);
        if before != after {
            if ui.input(|i| i.pointer.any_down()) {
                self.bed_dirty = true;
            } else if self.is_playing() {
                self.start_sound(self.pos, true);
            }
        }
        if self.bed_dirty && ui.input(|i| !i.pointer.any_down()) {
            self.bed_dirty = false;
            if self.is_playing() {
                self.start_sound(self.pos, true);
            }
        }
        // The crossfade can change the joined sound's length, so the open
        // file is measured again when the switch or its seconds move.
        if (self.crossfade, self.crossfade_secs) != xf_before {
            self.retime(ctx);
        }
        // A picture told to follow the audio takes the bed's length whenever
        // the bed changes - and gives it back when the box is unticked.
        let bed_len = self.bed_len();
        if (bed_len - self.bed_len_seen).abs() > 0.001 {
            self.bed_len_seen = bed_len;
            self.retime(ctx);
        }
        if self.follow_audio != follow_before {
            self.retime(ctx);
        }
    }

    /// True when the open thing is nothing but pictures: a single one, or a
    /// list of them.
    fn pictures_only(&self) -> bool {
        self.info.as_ref().is_some_and(|i| i.still)
            || (!self.entries.is_empty() && self.entries.iter().all(|e| e.info.still))
    }

    /// The parts as they are played and saved. When a picture list follows the
    /// audio, the last picture that starts inside the clip holds to its end, so
    /// the pictures cover the timeline the audio sets instead of stopping short
    /// of it. The entries themselves are left as the user arranged them.
    fn played_parts(&self) -> Vec<VideoInfo> {
        let mut parts: Vec<VideoInfo> = self.entries.iter().map(|e| e.info.clone()).collect();
        if self.loop_video_active() {
            // Looping the video to the music's length is just its files again,
            // in order, as many times as the music needs: a range inside any
            // pass is then sliced by the join exactly as the first pass is.
            let pass = parts.clone();
            let pass_len: f64 = pass.iter().map(|p| p.duration).sum();
            if pass_len > 0.0 {
                let want = self.bed_len();
                let mut total = pass_len;
                while total < want - 0.001 && parts.len() < MAX_LOOP_PARTS {
                    parts.extend(pass.iter().cloned());
                    total += pass_len;
                }
            }
            return parts;
        }
        if !(self.follow_audio && self.pictures_only() && self.bed_len() > 0.0) {
            return parts;
        }
        let end = self.bed_len();
        let mut acc = 0.0;
        let mut last = None;
        for (i, p) in parts.iter().enumerate() {
            if acc >= end {
                break;
            }
            last = Some(i);
            acc += p.duration;
        }
        if let Some(i) = last {
            let start: f64 = parts[..i].iter().map(|p| p.duration).sum();
            if start + parts[i].duration < end {
                parts[i].duration = end - start;
            }
        }
        parts
    }

    /// One pass of the music bed, or zero when nothing was added.
    fn bed_len(&self) -> f64 {
        self.music_bed().map(|b| b.one_pass_len()).unwrap_or(0.0)
    }

    /// True while the video is looping to the music's length: the box is
    /// ticked, there is a bed, and the open thing is a video - not a picture,
    /// whose own box already follows the audio.
    fn loop_video_active(&self) -> bool {
        self.loop_video
            && !self.music.is_empty()
            && self.bed_len() > 0.0
            && !self.pictures_only()
            && self.info.as_ref().is_some_and(|i| i.has_video())
    }

    /// Whether the loop box may be ticked: a bed longer than the clip is what
    /// gives it something to do, and while it is on it stays usable so it can
    /// be turned off again.
    fn loop_video_usable(&self) -> bool {
        let Some(info) = self.info.as_ref() else { return false };
        if !info.has_video() || self.pictures_only() || self.music.is_empty() {
            return false;
        }
        if self.loop_video {
            return true;
        }
        self.bed_len() > self.base_len.unwrap_or(info.duration) + 0.05
    }

    /// True when what is played is not simply the entries: a merge, or a video
    /// looping to its music.
    fn virtual_parts(&self) -> bool {
        self.joined() || self.loop_video_active()
    }

    /// The open file's length from what it is made of: the parts added up
    /// (minus the crossfade between sounds), or the added audio's length when
    /// a picture is told to follow it. The timeline and the trim's end follow.
    fn retime(&mut self, ctx: &egui::Context) {
        let Some(info) = self.info.clone() else { return };
        let bed = self.bed_len();
        let looping = self.loop_video_active();
        // The length the clip had before the video started looping is kept for
        // when the loop is turned off again.
        if looping && self.base_len.is_none() {
            self.base_len = Some(info.duration);
        }
        let new_len = if looping {
            bed.max(0.1)
        } else if let Some(base) = self.base_len.take() {
            base
        } else if self.joined() {
            let sum: f64 = self.entries.iter().map(|e| e.info.duration).sum();
            let mut len = sum - (self.entries.len() - 1) as f64 * self.main_crossfade();
            if self.follow_audio && self.pictures_only() && bed > 0.0 {
                len = bed.max(ffmpeg::STILL_SECONDS);
            }
            len
        } else if info.still {
            if self.follow_audio && bed > 0.0 {
                bed.max(ffmpeg::STILL_SECONDS)
            } else {
                ffmpeg::STILL_SECONDS
            }
        } else {
            return;
        };
        let new_len = new_len.max(0.1);
        if (new_len - info.duration).abs() < 0.001 {
            return;
        }
        // An end at the very end follows the new length; a shorter one the
        // user set stays, only pulled back if the whole got shorter.
        let was_full = (self.end - info.duration).abs() < 0.02;
        if let Some(i) = self.info.as_mut() {
            i.duration = new_len;
        }
        if was_full {
            self.end = new_len;
        }
        self.end = self.end.min(new_len);
        self.start = self.start.min((self.end - 0.05).max(0.0));
        self.pos = self.pos.clamp(0.0, (new_len - 0.05).max(0.0));
        self.stop_playback();
        if info.has_video() {
            self.pending_t = Some(self.pos);
        } else {
            let parts: Vec<VideoInfo> = if self.joined() {
                self.entries.iter().map(|e| e.info.clone()).collect()
            } else {
                Vec::new()
            };
            self.start_waveform(ctx, &info, parts);
        }
    }

    /// One seconds box in the Audio row: the wheel moves it a tenth of a
    /// second a notch, and a drag follows the mouse's own travel rather than
    /// the pointer's position - the pointer stops at the edge of the screen,
    /// the mouse does not (see [`App::volume_drag_points`]).
    fn seconds_box(ui: &mut egui::Ui, value: &mut f64, notches: &mut f32, enabled: bool, max: f64) {
        let r = ui.add_enabled(
            enabled,
            egui::DragValue::new(value)
                .range(0.0..=max)
                .speed(0.0)
                .max_decimals(1)
                .suffix(" s"),
        );
        if enabled && r.hovered() {
            let wheel = ui.input(|i| Self::volume_scroll_notches(&i.events));
            let n = Self::whole_notches(notches, wheel);
            *value = (*value + n as f64 * 0.1).clamp(0.0, max);
        }
        if enabled && r.dragged() {
            let moved = ui.input(|i| Self::volume_drag_points(&i.events, i.pointer.delta(), i.pixels_per_point));
            if moved != 0.0 {
                *value = (*value + moved as f64 * 0.02).clamp(0.0, max);
            }
        }
        if r.drag_stopped() || r.lost_focus() {
            // What is shown, and saved, is a tenth of a second.
            *value = (*value * 10.0).round() / 10.0;
        }
    }

    // ------------------------------------------------------------- undo, redo

    /// The state as an undo step keeps it.
    fn snapshot(&self) -> Snapshot {
        Snapshot {
            info: self.info.clone(),
            entries: self.entries.clone(),
            music: self.music.clone(),
            start: self.start,
            end: self.end,
            crop: self.crop,
            aspect: self.aspect,
            format: self.format,
            quality: self.quality,
            keep_metadata: self.keep_metadata,
            keep_audio: self.keep_audio,
            volume: self.volume,
            disable_smoothing: self.disable_smoothing,
            fade_in: self.fade_in,
            fade_out: self.fade_out,
            fade_in_on: self.fade_in_on,
            fade_out_on: self.fade_out_on,
            crossfade: self.crossfade,
            crossfade_secs: self.crossfade_secs,
            loop_music: self.loop_music,
            loop_video: self.loop_video,
            base_len: self.base_len,
            music_volume: self.music_volume,
            follow_audio: self.follow_audio,
            out_height: self.out_height,
        }
    }

    /// Puts a step back on screen. The picture and the waveform are read again
    /// under a fresh generation, so nothing from before can land on them.
    fn restore(&mut self, s: Snapshot, ctx: &egui::Context) {
        self.stop_playback();
        self.confirm_discard = None;
        self.gen += 1;
        self.frame_in_flight = false;
        self.texture = None;
        self.waveform = None;
        self.keyframes.clear();
        self.pending_t = None;
        self.notice = None;

        self.entries = s.entries;
        self.info = s.info;
        self.music = s.music;
        self.start = s.start;
        self.end = s.end;
        self.crop = s.crop;
        self.aspect = s.aspect;
        self.format = s.format;
        self.quality = s.quality;
        self.keep_metadata = s.keep_metadata;
        self.keep_audio = s.keep_audio;
        self.volume = s.volume;
        self.disable_smoothing = s.disable_smoothing;
        self.fade_in = s.fade_in;
        self.fade_out = s.fade_out;
        self.fade_in_on = s.fade_in_on;
        self.fade_out_on = s.fade_out_on;
        self.crossfade = s.crossfade;
        self.crossfade_secs = s.crossfade_secs;
        self.loop_music = s.loop_music;
        self.loop_video = s.loop_video;
        self.base_len = s.base_len;
        self.music_volume = s.music_volume;
        self.follow_audio = s.follow_audio;
        self.out_height = s.out_height;

        // What the bed is now, so the next frame does not mistake the restore
        // for a bed change and retime what was just put back.
        self.bed_len_seen = self.bed_len();

        self.pos = self.pos.clamp(0.0, (self.end - 0.05).max(0.0));
        if let Some(info) = self.info.clone() {
            if info.has_video() {
                self.pending_t = Some(self.pos);
                self.request_keyframes(ctx);
            } else {
                let parts: Vec<VideoInfo> = if self.joined() {
                    self.entries.iter().map(|e| e.info.clone()).collect()
                } else {
                    Vec::new()
                };
                self.start_waveform(ctx, &info, parts);
            }
        }
    }

    /// Notices a change worth undoing once it has settled: not mid-drag, not
    /// while a file is being read, and not while the playhead is moving on its
    /// own during playback.
    fn track_undo(&mut self, ctx: &egui::Context) {
        if self.loading || self.is_playing() || ctx.input(|i| i.pointer.any_down()) {
            return;
        }
        let now = self.snapshot();
        match self.current.take() {
            None => self.current = Some(now),
            Some(prev) => {
                if now != prev {
                    self.undo.push(prev);
                    if self.undo.len() > UNDO_MAX {
                        self.undo.remove(0);
                    }
                    self.redo.clear();
                }
                self.current = Some(now);
            }
        }
    }

    fn undo_step(&mut self, ctx: &egui::Context) {
        if self.loading {
            return;
        }
        let Some(prev) = self.undo.pop() else { return };
        let now = self.snapshot();
        self.redo.push(now);
        self.current = Some(prev.clone());
        self.restore(prev, ctx);
    }

    fn redo_step(&mut self, ctx: &egui::Context) {
        if self.loading {
            return;
        }
        let Some(next) = self.redo.pop() else { return };
        let now = self.snapshot();
        self.undo.push(now);
        self.current = Some(next.clone());
        self.restore(next, ctx);
    }
}

impl eframe::App for App {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.frame(ctx);
    }
}

const LICENSE_TEXT: &str = include_str!("../LICENSE");

impl App {
    /// Asks before the open file is thrown away by *Open file...*, *Clear*, a
    /// drop or the picker, and does it (or not) when the question is answered.
    fn ui_discard_confirm(&mut self, ctx: &egui::Context) {
        let Some(what) = self.confirm_discard.clone() else { return };
        let name = self.shown_name().unwrap_or_default();
        let mut answer: Option<bool> = None;
        egui::Window::new("Discard this file?")
            .collapsible(false)
            .resizable(false)
            .anchor(egui::Align2::CENTER_CENTER, Vec2::ZERO)
            .show(ctx, |ui| {
                ui.label(RichText::new(name).strong());
                ui.label(
                    RichText::new("Its crop, trim, fades, format and added audio will be lost.").weak(),
                );
                ui.add_space(8.0);
                ui.horizontal(|ui| {
                    if ui.button("Discard").clicked() {
                        answer = Some(true);
                    }
                    if ui.button("Cancel").clicked() {
                        answer = Some(false);
                    }
                });
            });
        match answer {
            Some(true) => {
                self.confirm_discard = None;
                match what {
                    Discard::Clear => self.clear(),
                    Discard::Open => {
                        if let Some(p) = pick_video() {
                            self.open_all(ctx, vec![p]);
                        }
                    }
                    Discard::Files { paths, append } => self.take_files_now(ctx, paths, append),
                }
            }
            Some(false) => self.confirm_discard = None,
            None => {}
        }
    }

    fn ui_about(&mut self, ctx: &egui::Context) {
        let mut open = self.about_open;
        egui::Window::new("About")
            .open(&mut open)
            .collapsible(false)
            .resizable(true)
            .default_size(vec2(660.0, 560.0))
            .show(ctx, |ui| {
                ui.heading(version_line());
                ui.add_space(2.0);
                ui.label("Cutting and cropping for video files.");
                ui.label(RichText::new("Copyright 2026 finnuen. Apache License 2.0.").weak());

                ui.add_space(10.0);
                ui.separator();
                ui.add_space(6.0);
                ui.label(RichText::new("Updates").strong());
                // What the start-up question found, said plainly, including
                // when it found nothing or could not be asked.
                if !self.update_on {
                    ui.label(RichText::new("Update checks are off.").weak());
                } else {
                    match &self.update {
                        None => {
                            ui.horizontal(|ui| {
                                ui.spinner();
                                ui.label("Asking GitHub for the newest release...");
                            });
                        }
                        Some(update::Checked::Current) => {
                            ui.label("No newer release is published.");
                        }
                        Some(update::Checked::Newer(release)) => {
                            ui.horizontal(|ui| {
                                ui.label(format!("v{} is available.", release.tag));
                                if ui.link("Open the release page").clicked() {
                                    update::open_in_browser(&release.url);
                                }
                            });
                            ui.label(
                                RichText::new(
                                    "Nothing is downloaded: the new finnCrop.exe goes over the old \
                                     one, so the name, the shortcut and the icon stay as they are.",
                                )
                                .weak(),
                            );
                        }
                        Some(update::Checked::Failed(why)) => {
                            ui.label("Could not check for a newer release.");
                            ui.label(RichText::new(why.clone()).weak());
                        }
                    }
                }
                let mut on = self.update_on;
                if ui
                    .checkbox(&mut on, "Check for a newer release when finnCrop starts")
                    .on_hover_text(
                        "One request to api.github.com, with nothing about you or your file in it. \
                         Off: the program does not go on the network at all.",
                    )
                    .changed()
                {
                    self.update_on = on;
                    self.save_settings();
                    // Turning it back on answers the question straight away,
                    // rather than at the next start.
                    self.update = None;
                    if on {
                        self.start_update_check(ctx);
                    }
                }

                ui.add_space(10.0);
                ui.separator();
                ui.add_space(6.0);
                ui.label(RichText::new("FFmpeg").strong());
                ui.label(
                    "FFmpeg and ffprobe are packed inside this program and started as separate \
                     processes, which is what keeps finnCrop's own terms Apache 2.0. FFmpeg is \
                     licensed under the GNU General Public License v3; the version this build \
                     carries, and the source corresponding to it, are named in THIRD-PARTY.md, \
                     and the licence text is written beside the binaries in the folder below.",
                );
                // Selectable, so the address can be copied out of the window by
                // someone who has only the exe and cannot see the file itself.
                ui.add(
                    egui::Label::new(
                        RichText::new("github.com/finnuen/finnCrop/blob/main/THIRD-PARTY.md")
                            .monospace()
                            .weak(),
                    )
                    .selectable(true),
                );
                if let Some(bins) = self.bins() {
                    let dir = bins
                        .ffmpeg
                        .parent()
                        .map(|p| p.display().to_string())
                        .unwrap_or_default();
                    ui.label(RichText::new(dir).monospace().weak());
                }

                ui.add_space(10.0);
                ui.collapsing("Apache License 2.0 (full text)", |ui| {
                    egui::ScrollArea::vertical().max_height(300.0).show(ui, |ui| {
                        ui.label(RichText::new(LICENSE_TEXT).monospace().size(11.0));
                    });
                });
            });
        self.about_open = open;
    }

    fn frame(&mut self, ctx: &egui::Context) {
        self.handle_msgs(ctx);

        // Ctrl+Z undoes, Ctrl+Y or Ctrl+Shift+Z redoes. Not while a text box
        // has the keyboard: there the shortcut belongs to the text.
        if self.export.is_none() && ctx.memory(|m| m.focused()).is_none() {
            let (undo, redo) = ctx.input_mut(|i| {
                let redo = i.consume_key(egui::Modifiers::CTRL | egui::Modifiers::SHIFT, egui::Key::Z)
                    || i.consume_key(egui::Modifiers::CTRL, egui::Key::Y);
                let undo = i.consume_key(egui::Modifiers::CTRL, egui::Key::Z);
                (undo, redo)
            });
            if redo {
                self.redo_step(ctx);
            } else if undo {
                self.undo_step(ctx);
            }
        }

        // Space plays and pauses. The event is consumed here so that a button
        // holding keyboard focus does not act on the same press.
        if self.info.as_ref().is_some_and(|i| !i.still)
            && self.export.is_none()
            && ctx.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Space))
        {
            self.toggle_play(ctx);
        }

        // Left and right step one frame at a time, which is the only way to
        // land on an exact frame by hand.
        if self.info.is_some() && self.export.is_none() {
            let (back, forward) = ctx.input_mut(|i| {
                (
                    i.consume_key(egui::Modifiers::NONE, egui::Key::ArrowLeft),
                    i.consume_key(egui::Modifiers::NONE, egui::Key::ArrowRight),
                )
            });
            if back {
                self.step_frame(-1);
            }
            if forward {
                self.step_frame(1);
            }
        }

        // Up and down move the volume in whole steps of 5% - the same number
        // the box shows. The keyboard's own repeat drives this:
        // every repeat event is one step, so a held key runs at a steady speed
        // and never accelerates, and the ends of the range simply stop it.
        let has_sound = self.info.as_ref().is_some_and(|i| i.a_codec.is_some());
        if has_sound && self.export.is_none() {
            let (up, down) = ctx.input_mut(|i| {
                (
                    i.count_and_consume_key(egui::Modifiers::NONE, egui::Key::ArrowUp),
                    i.count_and_consume_key(egui::Modifiers::NONE, egui::Key::ArrowDown),
                )
            });
            if up != down {
                self.nudge_volume(up as f32 - down as f32);
            }
        }

        // Dropped files: a drop replaces what is open (or merges several), and
        // audio alone goes under the open file. See `take_files`.
        let dropped: Vec<PathBuf> =
            ctx.input(|i| i.raw.dropped_files.iter().filter_map(|f| f.path.clone()).collect());
        if !dropped.is_empty() && self.export.is_none() {
            self.take_files(ctx, dropped, false);
        }

        self.pump_playback(ctx);
        self.pump_frame(ctx);

        egui::TopBottomPanel::top("top").show(ctx, |ui| self.ui_top(ui, ctx));
        egui::TopBottomPanel::bottom("bottom").show(ctx, |ui| self.ui_bottom(ui, ctx));
        egui::CentralPanel::default().show(ctx, |ui| self.ui_center(ui, ctx));
        self.ui_about(ctx);
        self.ui_discard_confirm(ctx);

        // Make sure a pending frame request gets picked up promptly.
        if self.pending_t.is_some() {
            ctx.request_repaint_after(std::time::Duration::from_millis(30));
        }
        // The choices in the rows are remembered as soon as they settle.
        self.persist_if_changed(ctx);
        // A settled change is one undo step.
        self.track_undo(ctx);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use egui::{Event, Modifiers, PointerButton, RawInput};
    use std::process::Command;
    use std::time::{Duration, Instant};

    fn step(app: &mut App, ctx: &egui::Context, t: &mut f64, events: Vec<Event>) {
        let input = RawInput {
            screen_rect: Some(Rect::from_min_size(pos2(0.0, 0.0), vec2(1100.0, 780.0))),
            time: Some(*t),
            events,
            ..Default::default()
        };
        *t += 0.05;
        let _ = ctx.run(input, |c| app.frame(c));
    }

    fn wait_until(app: &mut App, ctx: &egui::Context, t: &mut f64, what: &str, mut cond: impl FnMut(&App) -> bool) {
        // Generous: a full test run has many ffmpeg processes at once, and a
        // loaded machine can take a while over a decode that is instant alone.
        let end = Instant::now() + Duration::from_secs(120);
        while !cond(app) {
            let why = match &app.notice {
                Some(Notice::Error(e)) => e.clone(),
                Some(Notice::Info(s)) => s.clone(),
                Some(Notice::Saved(p)) => p.display().to_string(),
                None => "no notice".to_string(),
            };
            assert!(Instant::now() < end, "timed out waiting for {what}: {why}");
            std::thread::sleep(Duration::from_millis(40));
            step(app, ctx, t, vec![]);
        }
    }

    fn make_src() -> PathBuf {
        static SRC: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();
        SRC.get_or_init(|| {
            let dir = std::env::temp_dir().join("vc_ui_tests");
            std::fs::create_dir_all(&dir).unwrap();
            let p = dir.join("ui_src.mp4");
            let b = ffmpeg::find_bins().unwrap();
            let st = Command::new(&b.ffmpeg)
                .args(["-v", "error", "-y", "-f", "lavfi", "-i", "testsrc2=size=640x360:rate=30", "-f", "lavfi", "-i", "sine=frequency=440"])
                .args(["-t", "8", "-c:v", "libx264", "-g", "30", "-keyint_min", "30", "-sc_threshold", "0", "-pix_fmt", "yuv420p", "-c:a", "aac"])
                .arg(&p)
                .status()
                .unwrap();
            assert!(st.success());
            p
        })
        .clone()
    }

    fn make_silent_src() -> PathBuf {
        static SRC: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();
        SRC.get_or_init(|| {
            let dir = std::env::temp_dir().join("vc_ui_tests");
            std::fs::create_dir_all(&dir).unwrap();
            let p = dir.join("ui_silent.mp4");
            let b = ffmpeg::find_bins().unwrap();
            let st = Command::new(&b.ffmpeg)
                .args(["-v", "error", "-y", "-f", "lavfi", "-i", "testsrc2=size=640x360:rate=30"])
                .args(["-t", "2", "-c:v", "libx264", "-pix_fmt", "yuv420p", "-an"])
                .arg(&p)
                .status()
                .unwrap();
            assert!(st.success());
            p
        })
        .clone()
    }

    /// The picture half of the app: one frame, no sound, half a second long.
    fn make_still() -> PathBuf {
        static SRC: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();
        SRC.get_or_init(|| {
            let dir = std::env::temp_dir().join("vc_ui_tests");
            std::fs::create_dir_all(&dir).unwrap();
            let p = dir.join("ui_still.png");
            let b = ffmpeg::find_bins().unwrap();
            let st = Command::new(&b.ffmpeg)
                .args(["-v", "error", "-y", "-f", "lavfi", "-i", "testsrc2=size=640x360:rate=30", "-frames:v", "1"])
                .arg(&p)
                .status()
                .unwrap();
            assert!(st.success());
            p
        })
        .clone()
    }

    /// A three-second sound, for the audio trimmer.
    fn make_audio_src() -> PathBuf {
        static SRC: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();
        SRC.get_or_init(|| {
            let dir = std::env::temp_dir().join("vc_ui_tests");
            std::fs::create_dir_all(&dir).unwrap();
            let p = dir.join("ui_sound.mp3");
            let b = ffmpeg::find_bins().unwrap();
            let st = Command::new(&b.ffmpeg)
                .args(["-v", "error", "-y", "-f", "lavfi", "-i", "sine=frequency=440"])
                .args(["-t", "3", "-c:a", "libmp3lame"])
                .arg(&p)
                .status()
                .unwrap();
            assert!(st.success());
            p
        })
        .clone()
    }

    /// A source in a container finnCrop would not write itself: asking for a
    /// volume change on it has to move the file somewhere the re-encoded
    /// sound fits.
    fn make_avi() -> PathBuf {
        static SRC: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();
        SRC.get_or_init(|| {
            let dir = std::env::temp_dir().join("vc_ui_tests");
            std::fs::create_dir_all(&dir).unwrap();
            let p = dir.join("ui_src.avi");
            let b = ffmpeg::find_bins().unwrap();
            let st = Command::new(&b.ffmpeg)
                .args(["-v", "error", "-y", "-f", "lavfi", "-i", "testsrc2=size=320x180:rate=30", "-f", "lavfi", "-i", "sine=frequency=440"])
                .args(["-t", "2", "-c:v", "mpeg4", "-c:a", "libmp3lame"])
                .arg(&p)
                .status()
                .unwrap();
            assert!(st.success());
            p
        })
        .clone()
    }

    /// ffprobe's stream text, for the audio exports `probe` cannot read back:
    /// it insists on a video stream, which these files deliberately lack.
    fn probe_raw(p: &Path) -> String {
        let b = ffmpeg::find_bins().unwrap();
        let o = Command::new(&b.ffprobe)
            .args(["-v", "error", "-show_streams", "-show_format", "-of", "default"])
            .arg(p)
            .output()
            .unwrap();
        String::from_utf8_lossy(&o.stdout).to_string()
    }

    #[test]
    fn empty_and_missing_ffmpeg_states_render() {
        let ctx = egui::Context::default();
        let mut app = App::with_ctx(&ctx);
        let mut t = 0.0;
        step(&mut app, &ctx, &mut t, vec![]);
        app.bins = BinsState::Failed("not found".into());
        step(&mut app, &ctx, &mut t, vec![]);
    }

    #[test]
    fn playback_advances_the_playhead_and_stops_at_the_trim_end() {
        let ctx = egui::Context::default();
        let mut app = App::with_ctx(&ctx);
        let mut t = 0.0;
        step(&mut app, &ctx, &mut t, vec![]);
        wait_until(&mut app, &ctx, &mut t, "ffmpeg", |a| a.bins().is_some());

        let src = make_src();
        app.open(&ctx, src);
        wait_until(&mut app, &ctx, &mut t, "preview + keyframes", |a| a.texture.is_some() && !a.keyframes.is_empty());

        // A one-second trim keeps the test short: playback must stop at its end.
        app.start = 1.0;
        app.end = 2.0;
        app.pos = 1.0;
        app.start_playback(&ctx);
        assert!(app.is_playing());
        assert!(!app.frame_in_flight, "single-frame grabbing must stay off during playback");

        wait_until(&mut app, &ctx, &mut t, "playback to finish", |a| !a.is_playing());
        assert!(app.play_frames > 10, "only {} frames were shown", app.play_frames);
        assert!((app.pos - 2.0).abs() < 0.2, "stopped at {}", app.pos);

        // Play from the end: the trim starts over rather than playing nothing.
        app.start_playback(&ctx);
        assert!(app.is_playing());
        assert!((app.pos - 1.0).abs() < 0.001, "restarted at {}", app.pos);
        app.stop_playback();
        assert!(!app.is_playing());
    }

    #[test]
    fn a_file_opens_with_the_playhead_at_the_start() {
        let ctx = egui::Context::default();
        let mut app = App::with_ctx(&ctx);
        let mut t = 0.0;
        step(&mut app, &ctx, &mut t, vec![]);
        wait_until(&mut app, &ctx, &mut t, "ffmpeg", |a| a.bins().is_some());

        app.open(&ctx, make_src());
        wait_until(&mut app, &ctx, &mut t, "preview", |a| a.info.is_some() && a.texture.is_some());

        assert_eq!(app.pos, 0.0, "the playhead should sit at the start, not ten percent in");
        assert_eq!(app.start, 0.0);
        assert!(app.end > 1.0);
    }

    #[test]
    fn a_picture_opens_as_a_half_second_clip_ready_to_save() {
        let ctx = egui::Context::default();
        let mut app = App::with_ctx(&ctx);
        let mut t = 0.0;
        step(&mut app, &ctx, &mut t, vec![]);
        wait_until(&mut app, &ctx, &mut t, "ffmpeg", |a| a.bins().is_some());

        // A format left over from the last file cannot apply: an audio format
        // asks for a stream a picture does not have, and "Same as source" asks
        // for a container it does not have either. Both become MP4.
        app.format = OutFormat::Mp3;
        app.open(&ctx, make_still());
        wait_until(&mut app, &ctx, &mut t, "picture", |a| a.info.is_some() && a.texture.is_some());

        let info = app.info.as_ref().unwrap().clone();
        assert!(info.still);
        assert_eq!((info.width, info.height), (640, 360));
        assert_eq!(app.format, OutFormat::Mp4, "a picture opens with MP4 chosen");
        assert_eq!(app.start, 0.0);
        assert_eq!(app.end, ffmpeg::STILL_SECONDS);

        let p = app.plan().unwrap();
        assert_eq!(p.mode, Mode::Video, "a picture has to be encoded, never copied");
        assert_eq!(p.out_ext, "mp4", "same as source is an MP4 clip for a picture");
        assert!(p.can_save, "the half-second clip is already a new file");

        // Playing a still would show the same picture and then stop.
        app.start_playback(&ctx);
        assert!(!app.is_playing());

        // The end of the trim is the clip's length, and shorter is allowed.
        app.end = 0.2;
        let p = app.plan().unwrap();
        assert!((p.dur - 0.2).abs() < 0.001, "{}", p.dur);
    }

    /// Looping the video to its music: the parts repeat, the clip becomes the
    /// music's length, and turning it off puts the length back.
    #[test]
    fn a_video_loops_to_the_music_and_gets_its_length_back() {
        let ctx = egui::Context::default();
        let mut app = App::with_ctx(&ctx);
        let mut t = 0.0;
        step(&mut app, &ctx, &mut t, vec![]);
        wait_until(&mut app, &ctx, &mut t, "ffmpeg", |a| a.bins().is_some());

        app.open(&ctx, make_silent_src()); // 2 s
        wait_until(&mut app, &ctx, &mut t, "video", |a| a.info.is_some() && a.texture.is_some());
        let song = ffmpeg::probe_audio(&ffmpeg::find_bins().unwrap(), &make_audio_src()).unwrap(); // 3 s
        app.music.push(song);
        // Let the music settle as its own undo step, so the next one is the
        // loop switch alone.
        step(&mut app, &ctx, &mut t, vec![]);
        app.loop_video = true;
        app.retime(&ctx);

        let info = app.info.as_ref().unwrap().clone();
        assert!((info.duration - 3.0).abs() < 0.05, "the clip is the music's length: {}", info.duration);
        assert!((app.end - 3.0).abs() < 0.05);
        assert_eq!(app.played_parts().len(), 2, "the 2 s clip twice covers 3 s");

        // A playhead in the second pass still shows the file - the entries only
        // hold it once.
        app.pos = 2.5;
        app.pending_t = Some(2.5);
        step(&mut app, &ctx, &mut t, vec![]);
        step(&mut app, &ctx, &mut t, vec![]);

        // Playback runs over the repeated parts, from the pass it is in.
        app.pos = 2.5;
        app.start_playback(&ctx);
        assert!(app.is_playing(), "playback starts in the second pass");
        wait_until(&mut app, &ctx, &mut t, "a few frames", |a| a.play_frames >= 3);
        app.stop_playback();

        // The switch is part of the work, so undo puts it back - and the length
        // with it.
        step(&mut app, &ctx, &mut t, vec![]);
        let key = |k, mods| Event::Key { key: k, physical_key: None, pressed: true, repeat: false, modifiers: mods };
        step(&mut app, &ctx, &mut t, vec![key(egui::Key::Z, Modifiers::CTRL)]);
        assert!(!app.loop_video, "undo put the loop switch back off");
        assert!((app.info.as_ref().unwrap().duration - 2.0).abs() < 0.05, "and the length with it");
        assert_eq!(app.music.len(), 1, "the music is not part of that step");
        app.loop_video = true;
        app.retime(&ctx);

        // It is written that long: the second pass fills the rest.
        let out = std::env::temp_dir().join("vc_ui_tests").join("ui_looped.mp4");
        let _ = std::fs::remove_file(&out);
        app.begin_export(&ctx, out.clone());
        step(&mut app, &ctx, &mut t, vec![]);
        wait_until(&mut app, &ctx, &mut t, "export", |a| a.export.is_none());
        assert!(matches!(app.notice, Some(Notice::Saved(_))), "the export failed: {:?}", match &app.notice {
            Some(Notice::Error(e)) => e.clone(),
            _ => String::new(),
        });
        let got = ffmpeg::probe(&ffmpeg::find_bins().unwrap(), &out).unwrap();
        assert!((got.duration - 3.0).abs() < 0.3, "duration {}", got.duration);

        // Off: the length is the video's again.
        app.loop_video = false;
        app.retime(&ctx);
        assert!((app.info.as_ref().unwrap().duration - 2.0).abs() < 0.05);
        assert!(app.base_len.is_none());
        let _ = std::fs::remove_file(&out);
    }

    /// The crossfade belongs to the main sound list when there is no added
    /// audio, and to the added audio once there is.
    #[test]
    fn the_crossfade_belongs_to_the_main_list_or_the_bed() {
        let ctx = egui::Context::default();
        let mut app = App::with_ctx(&ctx);
        let mut t = 0.0;
        step(&mut app, &ctx, &mut t, vec![]);
        wait_until(&mut app, &ctx, &mut t, "ffmpeg", |a| a.bins().is_some());
        app.crossfade = true;
        app.crossfade_secs = 1.0;

        // One file: nothing to blend.
        app.open(&ctx, make_audio_src());
        wait_until(&mut app, &ctx, &mut t, "sound", |a| a.info.is_some() && !a.loading);
        assert_eq!(app.main_crossfade(), 0.0);

        // Two main sounds: it is theirs, and the joined length loses it.
        let sum = app.info.as_ref().unwrap().duration;
        app.add_paths(&ctx, vec![make_audio_src()]);
        wait_until(&mut app, &ctx, &mut t, "joined", |a| a.entries.len() == 2 && a.info.is_some() && !a.loading);
        assert_eq!(app.main_crossfade(), 1.0);
        let len = app.info.as_ref().unwrap().duration;
        assert!((len - (sum * 2.0 - 1.0)).abs() < 0.05, "joined length {len}");

        // A bed takes the crossfade over.
        app.music.push(MusicTrack { path: PathBuf::from("song.mp3"), duration: 20.0, codec: "mp3".into(), volume: 100.0 });
        assert_eq!(app.main_crossfade(), 0.0);

        // A video never crossfades its own sound.
        app.music.clear();
        app.open(&ctx, make_silent_src());
        wait_until(&mut app, &ctx, &mut t, "video", |a| a.info.is_some() && a.texture.is_some());
        assert_eq!(app.main_crossfade(), 0.0);
    }

    /// With the GPU box ticked, a plain open is already an encode, and the
    /// container is one HEVC fits.
    #[test]
    fn the_gpu_box_makes_a_plain_open_something_to_save() {
        let ctx = egui::Context::default();
        let mut app = App::with_ctx(&ctx);
        let mut t = 0.0;
        step(&mut app, &ctx, &mut t, vec![]);
        wait_until(&mut app, &ctx, &mut t, "ffmpeg", |a| a.bins().is_some());

        app.open(&ctx, make_silent_src());
        wait_until(&mut app, &ctx, &mut t, "video", |a| a.info.is_some() && a.texture.is_some());
        app.format = OutFormat::Mp4;
        app.gpu = true;
        let p = app.plan().unwrap();
        assert_eq!(p.mode, Mode::Video, "the GPU re-encodes even with nothing cut");
        assert!(p.can_save);
        assert_eq!(p.out_ext, "mp4");
        assert_eq!(app.export_suffix(&p, app.info.as_ref().unwrap()), "_gpu");

        // A format the GPU cannot write is not a GPU encode.
        app.format = OutFormat::Gif;
        assert!(!app.gpu_encode());
        app.format = OutFormat::Audio;
        assert!(!app.gpu_encode());
    }

    /// The output size is the crop's, lowered to the height asked for - never
    /// raised - with the ratio kept.
    #[test]
    fn the_output_size_only_ever_goes_down_and_keeps_the_ratio() {
        let ctx = egui::Context::default();
        let mut app = App::with_ctx(&ctx);
        let info = VideoInfo {
            path: PathBuf::from("v.mp4"),
            width: 1000,
            height: 500,
            duration: 4.0,
            fps: 30.0,
            v_codec: "h264".into(),
            a_codec: None,
            ext: "mp4".into(),
            still: false,
        };
        app.crop = CropRect::full(1000.0, 500.0);
        assert_eq!(app.output_size(&info), (1000, 500), "nothing asked for");
        app.out_height = Some(100);
        assert_eq!(app.output_size(&info), (200, 100), "ratio kept");
        // Never larger than the source.
        app.out_height = Some(5000);
        assert_eq!(app.output_size(&info), (1000, 500));
        // The crop is what the ratio is kept from.
        app.crop = CropRect { x0: 0.0, y0: 0.0, x1: 300.0, y1: 300.0 };
        app.out_height = Some(150);
        assert_eq!(app.output_size(&info), (150, 150));
        // An odd height is made even, since the encoders need that.
        app.crop = CropRect::full(1000.0, 501.0);
        app.out_height = Some(101);
        assert_eq!(app.output_size(&info), (200, 100));
        // A sound has no size.
        let sound = VideoInfo { width: 0, height: 0, ..info };
        assert_eq!(app.output_size(&sound), (0, 0));
    }

    #[test]
    fn a_picture_can_follow_the_audio_length() {
        let ctx = egui::Context::default();
        let mut app = App::with_ctx(&ctx);
        let mut t = 0.0;
        step(&mut app, &ctx, &mut t, vec![]);
        wait_until(&mut app, &ctx, &mut t, "ffmpeg", |a| a.bins().is_some());

        app.open(&ctx, make_still());
        wait_until(&mut app, &ctx, &mut t, "picture", |a| a.info.is_some() && a.texture.is_some());
        assert!((app.info.as_ref().unwrap().duration - ffmpeg::STILL_SECONDS).abs() < 0.01);

        app.music.push(MusicTrack { path: PathBuf::from("song.mp3"), duration: 5.0, codec: "mp3".into(), volume: 100.0 });
        app.follow_audio = true;
        app.retime(&ctx);
        assert!((app.info.as_ref().unwrap().duration - 5.0).abs() < 0.01, "the clip is the audio's length");
        assert!((app.end - 5.0).abs() < 0.01);

        app.follow_audio = false;
        app.retime(&ctx);
        assert!((app.info.as_ref().unwrap().duration - ffmpeg::STILL_SECONDS).abs() < 0.01, "and back to half a second");
    }

    /// A picture list following its audio covers the whole clip: the last
    /// picture holds to the end, while the entries keep the times the user set.
    #[test]
    fn a_slideshow_following_its_audio_holds_the_last_picture() {
        let ctx = egui::Context::default();
        let mut app = App::with_ctx(&ctx);
        let mut t = 0.0;
        step(&mut app, &ctx, &mut t, vec![]);
        wait_until(&mut app, &ctx, &mut t, "ffmpeg", |a| a.bins().is_some());

        app.open(&ctx, make_still());
        wait_until(&mut app, &ctx, &mut t, "picture", |a| a.info.is_some() && a.texture.is_some());
        app.add_paths(&ctx, vec![make_still()]);
        wait_until(&mut app, &ctx, &mut t, "two pictures", |a| a.entries.len() == 2 && a.info.is_some() && !a.loading && a.texture.is_some());

        let plain = app.played_parts();
        let own: f64 = plain.iter().map(|p| p.duration).sum();
        assert!((own - 2.0).abs() < 0.01, "two slides of one second: {own}");

        app.music.push(MusicTrack { path: PathBuf::from("song.mp3"), duration: 10.0, codec: "mp3".into(), volume: 100.0 });
        app.follow_audio = true;
        let parts = app.played_parts();
        let total: f64 = parts.iter().map(|p| p.duration).sum();
        assert!((total - 10.0).abs() < 0.01, "the pictures cover the audio: {total}");
        assert_eq!(parts.len(), 2);
        assert!((parts[1].duration - 9.0).abs() < 0.01, "the last one holds: {}", parts[1].duration);
        let entries: f64 = app.entries.iter().map(|e| e.info.duration).sum();
        assert!((entries - 2.0).abs() < 0.01, "the entries themselves are not stretched: {entries}");
    }

    /// Ctrl+Z puts the trim back and Ctrl+Y (or Ctrl+Shift+Z) takes it away
    /// again.
    #[test]
    fn a_typed_time_reads_in_every_shape_the_box_writes() {
        assert_eq!(parse_time("12.5"), Some(12.5));
        assert_eq!(parse_time("1:02.5"), Some(62.5));
        assert_eq!(parse_time("00:00:00.500"), Some(0.5));
        assert_eq!(parse_time("1:02:03.250"), Some(3723.25));
        assert_eq!(parse_time(" 2 "), Some(2.0));
        assert_eq!(parse_time("abc"), None);
        assert_eq!(parse_time(""), None);
    }

    /// A slide's end moves the switch point: the slide after it gives or takes
    /// the difference, so its own end stays.
    #[test]
    fn a_slides_end_moves_the_switch_without_moving_the_end_after_it() {
        // Lengths as the list shows them, to the millisecond.
        let got = |v: Vec<(usize, f64)>| -> Vec<(usize, f64)> {
            v.into_iter().map(|(i, d)| (i, (d * 1000.0).round() / 1000.0)).collect()
        };
        // Two slides of 10 s: the first ends at 10, the second at 20.
        // Moving the first's end to 15 leaves the second 5 s: still ending at 20.
        assert_eq!(got(end_edit(&[10.0, 10.0], 0, 15.0, true)), vec![(0, 15.0), (1, 5.0)]);
        // Moving it back gives the time back.
        assert_eq!(got(end_edit(&[15.0, 5.0], 0, 10.0, true)), vec![(0, 10.0), (1, 10.0)]);
        // It cannot take the last moment of the next slide.
        assert_eq!(got(end_edit(&[10.0, 10.0], 0, 99.0, true)), vec![(0, 19.95), (1, 0.05)]);
        // The last slide has no next: its own end simply moves.
        assert_eq!(got(end_edit(&[10.0, 10.0], 1, 25.0, false)), vec![(1, 15.0)]);
        // A video after it cannot give time: the edit stops at its start.
        assert_eq!(got(end_edit(&[10.0, 10.0], 0, 15.0, false)), vec![(0, 10.0)]);
        // Nothing before the start.
        assert_eq!(got(end_edit(&[10.0, 10.0], 0, -5.0, true)), vec![(0, 0.05), (1, 19.95)]);
    }

    #[test]
    fn undo_and_redo_walk_the_trim_back_and_forth() {
        let ctx = egui::Context::default();
        let mut app = App::with_ctx(&ctx);
        let mut t = 0.0;
        step(&mut app, &ctx, &mut t, vec![]);
        wait_until(&mut app, &ctx, &mut t, "ffmpeg", |a| a.bins().is_some());

        app.open(&ctx, make_src());
        wait_until(&mut app, &ctx, &mut t, "preview", |a| a.info.is_some() && a.texture.is_some());
        // Let the open settle so its own step is behind us.
        step(&mut app, &ctx, &mut t, vec![]);

        app.start = 1.0;
        step(&mut app, &ctx, &mut t, vec![]);
        assert_eq!(app.start, 1.0);

        let key = |k, mods| Event::Key { key: k, physical_key: None, pressed: true, repeat: false, modifiers: mods };
        step(&mut app, &ctx, &mut t, vec![key(egui::Key::Z, Modifiers::CTRL)]);
        assert_eq!(app.start, 0.0, "undo put the trim back");

        step(&mut app, &ctx, &mut t, vec![key(egui::Key::Y, Modifiers::CTRL)]);
        assert_eq!(app.start, 1.0, "redo took it away again");

        // Ctrl+Shift+Z is redo too.
        step(&mut app, &ctx, &mut t, vec![key(egui::Key::Z, Modifiers::CTRL)]);
        assert_eq!(app.start, 0.0);
        step(&mut app, &ctx, &mut t, vec![key(egui::Key::Z, Modifiers::CTRL | Modifiers::SHIFT)]);
        assert_eq!(app.start, 1.0);
    }

    /// Adding files to the open list keeps the music bed under it; opening
    /// something new starts without one.
    #[test]
    fn adding_files_keeps_the_music_bed() {
        let ctx = egui::Context::default();
        let mut app = App::with_ctx(&ctx);
        let mut t = 0.0;
        step(&mut app, &ctx, &mut t, vec![]);
        wait_until(&mut app, &ctx, &mut t, "ffmpeg", |a| a.bins().is_some());

        app.open(&ctx, make_silent_src());
        wait_until(&mut app, &ctx, &mut t, "video", |a| a.info.is_some() && a.texture.is_some());
        app.music.push(MusicTrack { path: PathBuf::from("song.mp3"), duration: 10.0, codec: "mp3".into(), volume: 100.0 });

        app.take_files(&ctx, vec![make_silent_src()], true);
        wait_until(&mut app, &ctx, &mut t, "joined", |a| a.entries.len() == 2 && a.info.is_some() && !a.loading);
        assert_eq!(app.music.len(), 1, "adding to the list keeps the music");

        // Taking one file out keeps it too; only an empty list lets it go.
        app.remove_entry(&ctx, 0);
        wait_until(&mut app, &ctx, &mut t, "one left", |a| a.entries.len() == 1 && a.info.is_some() && !a.loading);
        assert_eq!(app.music.len(), 1, "removing a file is not removing the music");
        app.remove_entry(&ctx, 0);
        assert!(app.info.is_none(), "the last file closes the window");
        assert!(app.music.is_empty(), "with nothing left the music goes too");

        // A plain open is a new project: it starts without one.
        app.open(&ctx, make_silent_src());
        wait_until(&mut app, &ctx, &mut t, "reopened", |a| a.entries.len() == 1 && a.info.is_some() && !a.loading);
        assert!(app.music.is_empty(), "a new file starts without the old music");
    }

    /// Add files with a sound under an open video is the bed, not a merge;
    /// with a sound open it extends that sound's own list.
    #[test]
    fn adding_audio_goes_under_a_video_and_into_a_sounds_list() {
        let ctx = egui::Context::default();
        let mut app = App::with_ctx(&ctx);
        let mut t = 0.0;
        step(&mut app, &ctx, &mut t, vec![]);
        wait_until(&mut app, &ctx, &mut t, "ffmpeg", |a| a.bins().is_some());
        let sound = make_audio_src();

        app.open(&ctx, make_silent_src());
        wait_until(&mut app, &ctx, &mut t, "video", |a| a.info.is_some() && a.texture.is_some());
        app.take_files(&ctx, vec![sound.clone()], true);
        wait_until(&mut app, &ctx, &mut t, "bed", |a| !a.music.is_empty());
        assert!(!app.joined(), "the video is still one file");
        assert_eq!(app.music.len(), 1);

        app.clear();
        app.open(&ctx, sound.clone());
        wait_until(&mut app, &ctx, &mut t, "sound", |a| a.info.is_some() && !a.loading);
        app.take_files(&ctx, vec![sound], true);
        wait_until(&mut app, &ctx, &mut t, "joined sounds", |a| {
            a.entries.len() == 2 && a.info.is_some() && !a.loading
        });
        assert!(app.joined(), "two sounds are one longer sound");
        assert!(app.music.is_empty(), "no bed was made for a sound");
    }

    /// An open file asks before it is closed - a sound as much as a video,
    /// since its trim, fades and added audio would go too.
    #[test]
    fn an_open_file_asks_before_it_is_discarded() {
        let ctx = egui::Context::default();
        let mut app = App::with_ctx(&ctx);
        let mut t = 0.0;
        step(&mut app, &ctx, &mut t, vec![]);
        wait_until(&mut app, &ctx, &mut t, "ffmpeg", |a| a.bins().is_some());
        assert!(!app.wants_discard_confirm(), "nothing is open");

        app.open(&ctx, make_silent_src());
        wait_until(&mut app, &ctx, &mut t, "video", |a| a.info.is_some() && a.texture.is_some());
        assert!(app.wants_discard_confirm(), "a video is open");

        app.clear();
        app.open(&ctx, make_audio_src());
        wait_until(&mut app, &ctx, &mut t, "sound", |a| a.info.is_some() && !a.loading);
        assert!(app.wants_discard_confirm(), "a sound is open too");

        app.clear();
        assert!(!app.wants_discard_confirm(), "and nothing after it");
    }

    /// A sound file opens as a trimmer: no picture, its own format, a
    /// waveform, and the trim is what makes it something to save.
    #[test]
    fn a_sound_file_opens_as_a_trimmer() {        let ctx = egui::Context::default();
        let mut app = App::with_ctx(&ctx);
        let mut t = 0.0;
        step(&mut app, &ctx, &mut t, vec![]);
        wait_until(&mut app, &ctx, &mut t, "ffmpeg", |a| a.bins().is_some());

        // A format left over from a video does not apply to a sound.
        app.format = OutFormat::Gif;
        app.open(&ctx, make_audio_src());
        wait_until(&mut app, &ctx, &mut t, "sound", |a| a.info.is_some() && !a.loading);
        wait_until(&mut app, &ctx, &mut t, "waveform", |a| a.waveform.is_some());

        let info = app.info.as_ref().unwrap().clone();
        assert!(!info.has_video(), "a sound has no picture");
        assert_eq!(app.format, OutFormat::Same, "a sound opens in its own format");
        assert!(app.pending_t.is_none(), "no frame is grabbed for a sound");
        assert!(app.keyframes.is_empty(), "a sound has no keyframes");
        assert_eq!(app.waveform.as_ref().unwrap().len(), WAVE_BINS);

        // Nothing changed yet: there is nothing to save. A trim is the change.
        assert!(!app.plan().unwrap().can_save);
        app.start = 0.5;
        app.end = 2.5;
        let p = app.plan().unwrap();
        assert_eq!(p.mode, Mode::Audio, "a sound is exported as sound");
        assert_eq!(p.out_ext, "mp3", "same as source keeps the container");
        assert!((p.dur - 2.0).abs() < 0.001);
        assert!(p.can_save);

        // A fade alone is a change too: it is the sound file's own, and it
        // works with no bed added.
        app.start = 0.0;
        app.end = info.duration;
        app.fade_in = 1.0;
        assert!(app.plan().unwrap().can_save, "a fade is something to save");

        // A sound keeps its own container when it is re-written: a volume
        // change used to turn an .mp3 into .mkv.
        app.volume = 50.0;
        assert_eq!(app.plan().unwrap().out_ext, "mp3", "a sound is re-written into its own container");
        app.volume = 100.0;

        // A frame is never asked for, so the grabber stays idle.
        step(&mut app, &ctx, &mut t, vec![]);
        assert!(!app.frame_in_flight);
    }

    /// A silent video with music added is hearable: the bed counts as sound
    /// even when the file has no track of its own.
    #[test]
    fn adding_audio_to_a_silent_video_makes_the_preview_hearable() {
        let ctx = egui::Context::default();
        let mut app = App::with_ctx(&ctx);
        let mut t = 0.0;
        step(&mut app, &ctx, &mut t, vec![]);
        wait_until(&mut app, &ctx, &mut t, "ffmpeg", |a| a.bins().is_some());

        app.open(&ctx, make_silent_src());
        wait_until(&mut app, &ctx, &mut t, "preview", |a| a.info.is_some() && a.texture.is_some());
        assert!(!app.preview_has_sound(), "a silent video alone has nothing to play");

        let song = MusicTrack { path: PathBuf::from("song.mp3"), duration: 30.0, codec: "mp3".into(), volume: 100.0 };
        app.tx.send(Msg::AudioProbed(app.gen, Ok(vec![song]))).unwrap();
        step(&mut app, &ctx, &mut t, vec![]);
        assert_eq!(app.music.len(), 1);
        assert!(app.preview_has_sound(), "the bed is sound too");
    }

    /// Several files become one whole video: the timeline, the crop box, the
    /// trim and playback treat the merge exactly as they treat a single file,
    /// and nothing is joined to disk for it.
    #[test]
    fn two_files_merge_into_one_video_that_trims_as_a_whole() {
        let ctx = egui::Context::default();
        let mut app = App::with_ctx(&ctx);
        let mut t = 0.0;
        step(&mut app, &ctx, &mut t, vec![]);
        wait_until(&mut app, &ctx, &mut t, "ffmpeg", |a| a.bins().is_some());

        let a = make_src(); // 8 s, 640x360, AAC sound
        let b = make_silent_src(); // 2 s, 640x360, no sound
        app.format = OutFormat::Same;
        app.open_all(&ctx, vec![a.clone(), b.clone()]);
        assert!(app.loading, "the files are probed on a worker thread");
        wait_until(&mut app, &ctx, &mut t, "merged preview", |a| {
            a.info.is_some() && a.texture.is_some() && !a.loading && !a.keyframes.is_empty()
        });

        let info = app.info.as_ref().unwrap().clone();
        assert!(app.joined(), "two entries make a merged video");
        assert_eq!(app.entries.iter().map(|e| e.path.clone()).collect::<Vec<_>>(), vec![a.clone(), b.clone()]);
        assert_eq!(app.format, OutFormat::Mp4, "a merge has no single source container; it opens as MP4");
        assert!(!info.still);
        assert_eq!((info.width, info.height), (640, 360));
        assert!((info.duration - 10.0).abs() < 0.5, "8 s + 2 s: {}", info.duration);
        assert!(app.keyframes.iter().any(|&k| k >= 7.9), "the second part's keyframes move onto the joined timeline: {:?}", app.keyframes);
        assert_eq!(app.shown_name().as_deref(), Some("ui_src.mp4 + 1 more"));

        // Untouched, the merge is already something to save; it goes through
        // the re-encoding path because the parts are joined in one pass there.
        let p = app.plan().unwrap();
        assert!(p.can_save, "a merge is already a new file");
        assert_eq!(p.out_ext, "mp4");
        assert_eq!(p.mode, Mode::Video);
        assert!((p.dur - info.duration).abs() < 0.001);

        // Trim works across the join like on any single file: a range that
        // starts in the first clip and runs into the second is cut as asked.
        app.start = 6.0;
        app.end = info.duration;
        let p = app.plan().unwrap();
        let want = info.duration - 6.0;
        assert_eq!(p.mode, Mode::Video, "a cut re-encodes");
        assert!((p.dur - want).abs() < 0.001, "{} vs {want}", p.dur);
        let out = std::env::temp_dir().join("vc_ui_tests").join("ui_merged_cut.mp4");
        let _ = std::fs::remove_file(&out);
        app.begin_export(&ctx, out.clone());
        step(&mut app, &ctx, &mut t, vec![]);
        wait_until(&mut app, &ctx, &mut t, "merged export", |a| a.export.is_none());
        assert!(
            matches!(app.notice, Some(Notice::Saved(_))),
            "notice: {:?}",
            match &app.notice {
                Some(Notice::Error(e)) => e.clone(),
                _ => String::new(),
            }
        );
        let cut = ffmpeg::probe(&ffmpeg::find_bins().unwrap(), &out).unwrap();
        assert!((cut.duration - want).abs() < 0.3, "trimmed the last {want} s: {}", cut.duration);
        assert_eq!((cut.width, cut.height), (640, 360));
        assert!(cut.a_codec.is_some(), "the merged sound is kept in the cut");

        // Playback crosses the join without a seam: one second from 7.5 s,
        // half of it in each part, plays to its end at the canvas rate.
        app.start = 7.5;
        app.end = 8.5;
        app.pos = 7.5;
        app.start_playback(&ctx);
        assert!(app.is_playing());
        wait_until(&mut app, &ctx, &mut t, "merged playback to finish", |a| !a.is_playing());
        assert!(app.play_frames > 20, "only {} frames played", app.play_frames);
        assert!((app.pos - 8.5).abs() < 0.25, "stopped at {}", app.pos);

        app.clear();
        step(&mut app, &ctx, &mut t, vec![]);
        assert!(app.entries.is_empty());
        assert!(app.info.is_none());
        let _ = std::fs::remove_file(&out);
    }

    /// Add, reorder and remove change the order the files are merged in; a
    /// list back down to one file is that plain file again.
    #[test]
    fn entries_can_be_added_reordered_and_removed() {
        let ctx = egui::Context::default();
        let mut app = App::with_ctx(&ctx);
        let mut t = 0.0;
        step(&mut app, &ctx, &mut t, vec![]);
        wait_until(&mut app, &ctx, &mut t, "ffmpeg", |a| a.bins().is_some());

        let v = make_silent_src(); // 2 s
        let pic = make_still(); // 0.5 s
        app.open(&ctx, v.clone());
        wait_until(&mut app, &ctx, &mut t, "one file", |a| a.info.is_some() && a.texture.is_some());
        assert!(!app.joined());

        let merged_ready = |a: &App| a.info.is_some() && a.texture.is_some() && !a.loading;

        // Adding a picture to the open clip merges the two, in order.
        app.add_paths(&ctx, vec![pic.clone()]);
        wait_until(&mut app, &ctx, &mut t, "merged", merged_ready);
        assert!(app.joined());
        assert_eq!(app.entries.iter().map(|e| e.path.clone()).collect::<Vec<_>>(), vec![v.clone(), pic.clone()]);
        let info = app.info.as_ref().unwrap().clone();
        assert!((info.duration - 3.0).abs() < 0.3, "2 s + 1 s (a slide): {}", info.duration);
        assert_eq!(app.shown_name().as_deref(), Some("ui_silent.mp4 + 1 more"));

        // Moving the picture to the front changes the merge order.
        app.move_entry(&ctx, 1, 0);
        wait_until(&mut app, &ctx, &mut t, "reordered merge", merged_ready);
        assert_eq!(app.entries.iter().map(|e| e.path.clone()).collect::<Vec<_>>(), vec![pic.clone(), v.clone()]);
        assert_eq!(app.shown_name().as_deref(), Some("ui_still.png + 1 more"));
        assert!((app.info.as_ref().unwrap().duration - 3.0).abs() < 0.4);

        // Removing the picture leaves the clip alone, not a one-part merge.
        app.remove_entry(&ctx, 0);
        wait_until(&mut app, &ctx, &mut t, "back to one file", |a| {
            a.info.is_some() && a.texture.is_some() && !a.loading && !a.joined()
        });
        assert_eq!(app.entries.iter().map(|e| e.path.clone()).collect::<Vec<_>>(), vec![v.clone()]);
        assert_eq!(app.info.as_ref().unwrap().path, v, "a single entry is opened directly");
        assert!(!app.joined(), "one entry is not a merge");
        assert_eq!(app.shown_name().as_deref(), Some("ui_silent.mp4"));
    }

    #[test]
    fn added_audio_makes_the_file_saveable_and_names_it() {
        let ctx = egui::Context::default();
        let mut app = App::with_ctx(&ctx);
        let mut t = 0.0;
        step(&mut app, &ctx, &mut t, vec![]);
        wait_until(&mut app, &ctx, &mut t, "ffmpeg", |a| a.bins().is_some());

        app.open(&ctx, make_silent_src());
        wait_until(&mut app, &ctx, &mut t, "preview", |a| a.info.is_some() && a.texture.is_some());
        assert!(!app.plan().unwrap().can_save, "nothing changed yet");

        app.music.push(MusicTrack { path: PathBuf::from("song.mp3"), duration: 120.0, codec: "mp3".into(), volume: 100.0 });
        let plan = app.plan().unwrap();
        assert!(plan.can_save, "a bed is already something to save");
        assert_eq!(app.export_suffix(&plan, app.info.as_ref().unwrap()), "_music");
        assert!(app.music_bed().is_some());

        // Keeping no original audio still leaves the bed, and still saves.
        app.keep_audio = false;
        let plan = app.plan().unwrap();
        assert!(plan.can_save);
        assert!(plan.warn.is_none(), "a silent video with a bed is not warned about");

        // A cut with music says both.
        app.start = 0.2;
        let plan = app.plan().unwrap();
        assert_eq!(app.export_suffix(&plan, app.info.as_ref().unwrap()), "_cut_music");

        // Extracting the sound of the mix is a mix, not just the sound.
        app.format = OutFormat::Audio;
        let plan = app.plan().unwrap();
        assert_eq!(app.export_suffix(&plan, app.info.as_ref().unwrap()), "_mix");

        // A container that cannot hold the AAC the mix is written as moves to
        // MKV, exactly as a volume change already did.
        app.clear();
        app.open(&ctx, make_avi());
        wait_until(&mut app, &ctx, &mut t, "avi", |a| a.info.is_some() && a.texture.is_some());
        app.format = OutFormat::Same;
        app.music.push(MusicTrack { path: PathBuf::from("song.mp3"), duration: 5.0, codec: "mp3".into(), volume: 100.0 });
        assert_eq!(app.plan().unwrap().out_ext, "mkv", "AVI cannot hold the AAC of the mix");

        // Clear closes the file and the bed with it; the row's numbers stay,
        // like format and quality.
        app.fade_in = 1.5;
        app.clear();
        assert!(app.music.is_empty());
        assert_eq!(app.fade_in, 1.5);
    }

    #[test]
    fn the_suggested_save_name_counts_up_from_the_second_export() {        let ctx = egui::Context::default();
        let mut app = App::with_ctx(&ctx);
        app.export_count = 1;
        assert_eq!(app.export_file_name("clip", "_cut", "mp4"), "clip_cut.mp4");
        app.export_count = 2;
        assert_eq!(app.export_file_name("clip", "_cut", "mp4"), "clip_cut_2.mp4");
        app.export_count = 4;
        assert_eq!(app.export_file_name("clip", "_cut", "mp4"), "clip_cut_4.mp4");
        assert_eq!(app.export_file_name("picture", "_clip", "mov"), "picture_clip_4.mov");
        // A zero or odd count never loses the first name.
        app.export_count = 0;
        assert_eq!(app.export_file_name("clip", "_cut", "mp4"), "clip_cut.mp4");
    }

    /// The number moves when a save finishes and only then: a failed or
    /// cancelled export leaves the next suggestion where it was.
    #[test]
    fn a_finished_export_moves_the_export_count_and_others_do_not() {
        let ctx = egui::Context::default();
        let mut app = App::with_ctx(&ctx);
        let mut t = 0.0;
        step(&mut app, &ctx, &mut t, vec![]);
        wait_until(&mut app, &ctx, &mut t, "ffmpeg", |a| a.bins().is_some());

        app.open(&ctx, make_silent_src()); // 2 s
        wait_until(&mut app, &ctx, &mut t, "preview", |a| a.info.is_some() && a.texture.is_some());
        app.end = 1.0; // a cut, so there is something to save
        let out = std::env::temp_dir().join("vc_ui_tests").join("ui_counted_cut.mp4");
        let _ = std::fs::remove_file(&out);
        assert_eq!(app.export_count, 1, "a fresh window starts at the first name");

        app.begin_export(&ctx, out.clone());
        step(&mut app, &ctx, &mut t, vec![]);
        wait_until(&mut app, &ctx, &mut t, "export", |a| a.export.is_none());
        assert!(matches!(app.notice, Some(Notice::Saved(_))), "the save finished");
        assert_eq!(app.export_count, 2, "a finished save takes the next number");

        app.tx.send(Msg::Done(Err("the encoder failed".into()))).unwrap();
        step(&mut app, &ctx, &mut t, vec![]);
        assert_eq!(app.export_count, 2, "a failed save must not move the count");
        app.tx.send(Msg::Done(Err(ffmpeg::CANCELLED.into()))).unwrap();
        step(&mut app, &ctx, &mut t, vec![]);
        assert_eq!(app.export_count, 2, "a cancelled save must not move the count");
        let _ = std::fs::remove_file(&out);
    }

    #[test]
    fn arrow_keys_step_exactly_one_frame() {
        let ctx = egui::Context::default();
        let mut app = App::with_ctx(&ctx);
        let mut t = 0.0;
        step(&mut app, &ctx, &mut t, vec![]);
        wait_until(&mut app, &ctx, &mut t, "ffmpeg", |a| a.bins().is_some());

        app.open(&ctx, make_src());
        wait_until(&mut app, &ctx, &mut t, "preview", |a| a.info.is_some() && a.texture.is_some());
        let fps = app.info.as_ref().unwrap().fps;
        assert!((fps - 30.0).abs() < 0.01, "fps {fps}");
        assert_eq!(app.pos, 0.0);

        let key = |k| Event::Key {
            key: k,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: Modifiers::NONE,
        };
        step(&mut app, &ctx, &mut t, vec![key(egui::Key::ArrowRight)]);
        assert!((app.pos - 1.0 / 30.0).abs() < 1e-9, "pos {}", app.pos);
        step(&mut app, &ctx, &mut t, vec![key(egui::Key::ArrowRight)]);
        assert!((app.pos - 2.0 / 30.0).abs() < 1e-9, "pos {}", app.pos);
        step(&mut app, &ctx, &mut t, vec![key(egui::Key::ArrowLeft)]);
        assert!((app.pos - 1.0 / 30.0).abs() < 1e-9, "pos {}", app.pos);

        // It cannot step back past the first frame.
        for _ in 0..4 {
            step(&mut app, &ctx, &mut t, vec![key(egui::Key::ArrowLeft)]);
        }
        assert_eq!(app.pos, 0.0);
    }

    /// The keyboard's own repeat is what carries a held arrow key: each repeat
    /// is one step, so the speed stays the same however long it is held.
    #[test]
    fn the_up_and_down_arrows_step_the_volume() {
        let ctx = egui::Context::default();
        let mut app = App::with_ctx(&ctx);
        let mut t = 0.0;
        step(&mut app, &ctx, &mut t, vec![]);
        wait_until(&mut app, &ctx, &mut t, "ffmpeg", |a| a.bins().is_some());

        app.open(&ctx, make_src());
        wait_until(&mut app, &ctx, &mut t, "preview", |a| a.info.is_some() && a.texture.is_some());
        assert_eq!(app.volume, 100.0);

        let key = |k, repeat| Event::Key {
            key: k,
            physical_key: None,
            pressed: true,
            repeat,
            modifiers: Modifiers::NONE,
        };
        let (up, down) = (egui::Key::ArrowUp, egui::Key::ArrowDown);

        step(&mut app, &ctx, &mut t, vec![key(up, false)]);
        assert_eq!(app.volume, 105.0);
        step(&mut app, &ctx, &mut t, vec![key(up, true)]);
        assert_eq!(app.volume, 110.0, "a repeat is a step like any other");
        // Two repeats caught in one frame are two steps, not one.
        step(&mut app, &ctx, &mut t, vec![key(up, true), key(up, true)]);
        assert_eq!(app.volume, 120.0);
        step(&mut app, &ctx, &mut t, vec![key(down, false)]);
        assert_eq!(app.volume, 115.0);

        // The ends of the range stop it, and the number stays whole.
        for _ in 0..30 {
            step(&mut app, &ctx, &mut t, vec![key(up, true)]);
        }
        assert_eq!(app.volume, 200.0);
        for _ in 0..50 {
            step(&mut app, &ctx, &mut t, vec![key(down, true)]);
        }
        assert_eq!(app.volume, 0.0);

        // The keys move the level, which now always reaches the save.
        assert_eq!(app.plan().unwrap().volume, Some(0.0));
    }

    #[test]
    fn a_drag_uses_the_mouses_own_travel() {
        let m = |x: f32, y: f32| Event::MouseMoved(vec2(x, y));
        // Right and up both turn it up: x minus y, as egui's own drag does.
        assert_eq!(App::volume_drag_points(&[m(12.0, 0.0)], Vec2::ZERO, 1.0), 12.0);
        assert_eq!(App::volume_drag_points(&[m(0.0, -8.0)], Vec2::ZERO, 1.0), 8.0);
        // Raw motion is in pixels; the window is in points.
        assert_eq!(App::volume_drag_points(&[m(15.0, 0.0)], Vec2::ZERO, 1.5), 10.0);
        // No raw motion this frame: the pointer's own movement stands in.
        assert_eq!(App::volume_drag_points(&[], vec2(6.0, 2.0), 1.0), 4.0);
        // Neither, on a backend that reports neither: the drag goes nowhere,
        // rather than jumping by a guess.
        assert_eq!(App::volume_drag_points(&[], Vec2::ZERO, 1.0), 0.0);
    }

    #[test]
    fn half_a_notch_waits_for_the_other_half() {
        let mut left = 0.0;
        assert_eq!(App::whole_notches(&mut left, 0.5), 0.0, "half a notch is no step yet");
        assert_eq!(App::whole_notches(&mut left, 0.5), 1.0, "two halves are one step");
        assert_eq!(left, 0.0);
        assert_eq!(App::whole_notches(&mut left, 2.0), 2.0);
        assert_eq!(App::whole_notches(&mut left, -1.0), -1.0);
        assert_eq!(left, 0.0);
        // A slow wheel's leftover is a fraction, never a step of its own.
        assert_eq!(App::whole_notches(&mut left, 0.4), 0.0);
        assert!((left - 0.4).abs() < 1e-6, "left {left}");
    }

    #[test]
    fn the_wheel_over_the_volume_box_steps_the_volume() {
        let ctx = egui::Context::default();
        let mut app = App::with_ctx(&ctx);
        let mut t = 0.0;
        step(&mut app, &ctx, &mut t, vec![]);
        wait_until(&mut app, &ctx, &mut t, "ffmpeg", |a| a.bins().is_some());

        app.open(&ctx, make_src());
        wait_until(&mut app, &ctx, &mut t, "preview", |a| a.info.is_some() && a.texture.is_some());
        assert_eq!(app.volume, 100.0);
        assert!(app.volume_box.width() > 0.0, "the box should have been drawn");

        let notch = |n: f32| Event::MouseWheel {
            unit: egui::MouseWheelUnit::Line,
            delta: vec2(0.0, n),
            modifiers: Modifiers::NONE,
        };
        let points = |n: f32| Event::MouseWheel {
            unit: egui::MouseWheelUnit::Point,
            delta: vec2(0.0, n),
            modifiers: Modifiers::NONE,
        };

        // The wheel only counts over the box, and the row can relayout as the
        // number changes width, so the box is found again each time.
        for (ev, want) in [
            (notch(1.0), 105.0),
            (notch(-3.0), 90.0),
            // A smooth wheel sends points, and half a notch is not a step.
            (points(25.0), 90.0),
            (points(25.0), 95.0),
        ] {
            let centre = app.volume_box.center();
            step(&mut app, &ctx, &mut t, vec![Event::PointerMoved(centre)]);
            step(&mut app, &ctx, &mut t, vec![ev]);
            assert_eq!(app.volume, want);
        }

        // Away from the box the wheel is somebody else's, and leaves it be.
        step(&mut app, &ctx, &mut t, vec![Event::PointerMoved(pos2(5.0, 5.0))]);
        step(&mut app, &ctx, &mut t, vec![notch(2.0)]);
        assert_eq!(app.volume, 95.0);

        // The wheel moved the level, and the level reaches the save.
        let g = app.plan().unwrap().volume.unwrap();
        assert!((g - 0.95).abs() < 1e-6, "{g}");
    }

    /// A pointer held at the edge of the screen stops moving, and a volume that
    /// follows the pointer would stop with it. The mouse itself keeps moving,
    /// so that is what the drag follows.
    #[test]
    fn the_drag_keeps_going_where_the_pointer_cannot() {
        let ctx = egui::Context::default();
        let mut app = App::with_ctx(&ctx);
        let mut t = 0.0;
        step(&mut app, &ctx, &mut t, vec![]);
        wait_until(&mut app, &ctx, &mut t, "ffmpeg", |a| a.bins().is_some());

        app.open(&ctx, make_src());
        wait_until(&mut app, &ctx, &mut t, "preview", |a| a.info.is_some() && a.texture.is_some());

        let m = Modifiers::NONE;
        let start = app.volume_box.center();
        step(&mut app, &ctx, &mut t, vec![Event::PointerMoved(start)]);
        step(
            &mut app,
            &ctx,
            &mut t,
            vec![Event::PointerButton { pos: start, button: PointerButton::Primary, pressed: true, modifiers: m }],
        );
        // Thirty points right: the drag starts, and the mouse reports the same
        // thirty points of its own movement, because it really did move.
        step(
            &mut app,
            &ctx,
            &mut t,
            vec![Event::PointerMoved(start + vec2(30.0, 0.0)), Event::MouseMoved(vec2(30.0, 0.0))],
        );
        assert!((app.volume - 105.0).abs() < 0.01, "volume {}", app.volume);

        // Now the pointer is against the edge of the screen and cannot move any
        // further, while the mouse under the hand keeps going right.
        step(&mut app, &ctx, &mut t, vec![Event::MouseMoved(vec2(60.0, 0.0))]);
        assert!((app.volume - 115.0).abs() < 0.01, "volume {}", app.volume);
        step(&mut app, &ctx, &mut t, vec![Event::MouseMoved(vec2(60.0, 0.0))]);
        assert!((app.volume - 125.0).abs() < 0.01, "volume {}", app.volume);

        // Letting go lands on a whole percent, and leaves the save alone.
        step(
            &mut app,
            &ctx,
            &mut t,
            vec![Event::PointerButton { pos: start, button: PointerButton::Primary, pressed: false, modifiers: m }],
        );
        assert_eq!(app.volume, 125.0);
    }

    #[test]
    fn the_wheel_zooms_the_preview() {
        let ctx = egui::Context::default();
        let mut app = App::with_ctx(&ctx);
        let mut t = 0.0;
        step(&mut app, &ctx, &mut t, vec![]);
        wait_until(&mut app, &ctx, &mut t, "ffmpeg", |a| a.bins().is_some());

        app.open(&ctx, make_src());
        wait_until(&mut app, &ctx, &mut t, "preview", |a| a.info.is_some() && a.texture.is_some());
        assert_eq!(app.zoom, 1.0);

        let wheel = |dy: f32| Event::MouseWheel {
            unit: egui::MouseWheelUnit::Point,
            delta: vec2(0.0, dy),
            modifiers: Modifiers::NONE,
        };
        // The pointer has to be over the picture: the wheel is only a zoom there.
        let centre = app.disp.center();
        step(&mut app, &ctx, &mut t, vec![Event::PointerMoved(centre)]);
        step(&mut app, &ctx, &mut t, vec![wheel(60.0)]);
        assert!(app.zoom > 1.0, "the wheel did not zoom: {}", app.zoom);
        let zoomed = app.zoom;

        // Zooming out stops at the fitted picture, with nothing panned away.
        for _ in 0..40 {
            step(&mut app, &ctx, &mut t, vec![wheel(-60.0)]);
        }
        assert_eq!(app.zoom, 1.0, "zoom {}", app.zoom);
        assert_eq!(app.pan, Vec2::ZERO, "a fitted picture cannot be off centre");
        assert!(zoomed > 1.1);
    }

    /// egui reports a drag for every button, so a right-drag over the box used
    /// to move the box while it panned. The right button is the picture's.
    #[test]
    fn a_right_drag_pans_without_moving_the_box() {
        let ctx = egui::Context::default();
        let mut app = App::with_ctx(&ctx);
        let mut t = 0.0;
        step(&mut app, &ctx, &mut t, vec![]);
        wait_until(&mut app, &ctx, &mut t, "ffmpeg", |a| a.bins().is_some());

        app.open(&ctx, make_src());
        wait_until(&mut app, &ctx, &mut t, "preview", |a| a.info.is_some() && a.texture.is_some());

        app.zoom = 2.0;
        step(&mut app, &ctx, &mut t, vec![]);
        let before = app.crop;
        let m = Modifiers::NONE;
        let start = app.disp.center();
        let end = start + vec2(30.0, 20.0);
        step(&mut app, &ctx, &mut t, vec![Event::PointerMoved(start)]);
        step(
            &mut app,
            &ctx,
            &mut t,
            vec![Event::PointerButton { pos: start, button: PointerButton::Secondary, pressed: true, modifiers: m }],
        );
        step(&mut app, &ctx, &mut t, vec![Event::PointerMoved(end)]);
        step(
            &mut app,
            &ctx,
            &mut t,
            vec![Event::PointerButton { pos: end, button: PointerButton::Secondary, pressed: false, modifiers: m }],
        );

        assert_eq!(app.crop, before, "the right button moved the crop box");
        assert!(app.pan.x > 0.0 && app.pan.y > 0.0, "the picture did not pan: {:?}", app.pan);
    }

    /// Whole pixels to start with: the picture is drawn as it is, and the crop
    /// edges land on the grid.
    #[test]
    fn the_pixelated_preview_is_the_default() {
        let ctx = egui::Context::default();
        assert!(App::with_ctx(&ctx).disable_smoothing);
    }

    /// The player is told to cut out the crop, so the picture on screen while
    /// a cropped clip plays is the selection and nothing else.
    #[test]
    fn playing_a_cropped_clip_shows_only_the_crop() {
        let ctx = egui::Context::default();
        let mut app = App::with_ctx(&ctx);
        let mut t = 0.0;
        step(&mut app, &ctx, &mut t, vec![]);
        wait_until(&mut app, &ctx, &mut t, "ffmpeg", |a| a.bins().is_some());

        app.open(&ctx, make_src());
        wait_until(&mut app, &ctx, &mut t, "preview", |a| a.info.is_some() && a.texture.is_some());

        app.crop = CropRect { x0: 100.0, y0: 50.0, x1: 420.0, y1: 230.0 };
        app.end = 6.0;
        app.pos = 0.0;
        app.start_playback(&ctx);
        wait_until(&mut app, &ctx, &mut t, "cropped playback", |a| {
            a.texture.as_ref().is_some_and(|t| t.size() == [320, 180])
        });

        // Pausing goes back to a still of the whole frame.
        app.stop_playback();
        wait_until(&mut app, &ctx, &mut t, "the whole frame again", |a| {
            a.texture.as_ref().is_some_and(|t| t.size() == [640, 360])
        });
    }

    /// Drags the bottom-right crop handle by a screen-space offset.
    fn drag_se(app: &mut App, ctx: &egui::Context, t: &mut f64, by: Vec2) {
        let m = Modifiers::default();
        let corner = pos2(app.disp.left() + app.crop.x1 * app.scale - 1.0, app.disp.top() + app.crop.y1 * app.scale - 1.0);
        step(app, ctx, t, vec![Event::PointerMoved(corner)]);
        step(
            app,
            ctx,
            t,
            vec![Event::PointerButton { pos: corner, button: PointerButton::Primary, pressed: true, modifiers: m }],
        );
        step(app, ctx, t, vec![Event::PointerMoved(corner + by)]);
        step(
            app,
            ctx,
            t,
            vec![Event::PointerButton { pos: corner + by, button: PointerButton::Primary, pressed: false, modifiers: m }],
        );
        step(app, ctx, t, vec![]);
    }

    #[test]
    fn without_smoothing_the_crop_snaps_to_whole_pixels() {
        let ctx = egui::Context::default();
        let mut app = App::with_ctx(&ctx);
        let mut t = 0.0;
        step(&mut app, &ctx, &mut t, vec![]);
        wait_until(&mut app, &ctx, &mut t, "ffmpeg", |a| a.bins().is_some());

        app.open(&ctx, make_src());
        wait_until(&mut app, &ctx, &mut t, "preview", |a| a.info.is_some() && a.texture.is_some());

        app.disable_smoothing = true;
        drag_se(&mut app, &ctx, &mut t, vec2(-97.3, -61.7));
        assert_eq!(app.crop.x1, app.crop.x1.round(), "x1 {}", app.crop.x1);
        assert_eq!(app.crop.y1, app.crop.y1.round(), "y1 {}", app.crop.y1);
        assert_eq!(app.crop.x0, 0.0);
        assert!(app.crop.x1 < 600.0 && app.crop.x1 > 300.0, "x1 {}", app.crop.x1);

        // With smoothing kept on the box is continuous, not snapped.
        app.crop = CropRect::full(640.0, 360.0);
        app.disable_smoothing = false;
        drag_se(&mut app, &ctx, &mut t, vec2(-97.3, -61.7));
        assert!(
            app.crop.x1.fract() != 0.0 || app.crop.y1.fract() != 0.0,
            "a smoothed preview should not snap: {:?}",
            app.crop
        );
    }

    #[test]
    fn clear_returns_the_window_to_the_drop_area() {
        let ctx = egui::Context::default();
        let mut app = App::with_ctx(&ctx);
        let mut t = 0.0;
        step(&mut app, &ctx, &mut t, vec![]);
        wait_until(&mut app, &ctx, &mut t, "ffmpeg", |a| a.bins().is_some());

        let src = make_src();
        app.open(&ctx, src.clone());
        wait_until(&mut app, &ctx, &mut t, "preview", |a| a.info.is_some() && a.texture.is_some());

        // Something to clear: a crop, a trim, a playhead.
        app.crop = CropRect { x0: 10.0, y0: 10.0, x1: 320.0, y1: 180.0 };
        app.start = 1.0;
        app.end = 2.0;
        app.pos = 1.5;

        app.clear();
        step(&mut app, &ctx, &mut t, vec![]);
        assert!(app.info.is_none(), "the file is gone");
        assert!(app.texture.is_none(), "the picture is gone");
        assert!(!app.loading, "clearing is not a load");
        assert!(app.keyframes.is_empty());
        assert!(app.pending_t.is_none());
        assert!(app.plan().is_none(), "with no file there is nothing to export");
        assert_eq!(app.title, version_line(), "the title bar drops the file name");

        // Clearing must leave nothing stuck behind: opening again still works.
        app.open(&ctx, src);
        wait_until(&mut app, &ctx, &mut t, "preview after reopening", |a| a.info.is_some() && a.texture.is_some());
    }

    #[test]
    fn clear_while_loading_drops_the_late_probe() {
        let ctx = egui::Context::default();
        let mut app = App::with_ctx(&ctx);
        let mut t = 0.0;
        step(&mut app, &ctx, &mut t, vec![]);
        wait_until(&mut app, &ctx, &mut t, "ffmpeg", |a| a.bins().is_some());

        app.open(&ctx, make_src());
        assert!(app.loading);
        app.clear();

        // The probe started before Clear is still running; its answer must be
        // thrown away when it arrives rather than reopening the file.
        std::thread::sleep(Duration::from_secs(3));
        for _ in 0..20 {
            step(&mut app, &ctx, &mut t, vec![]);
            assert!(!app.loading, "a cleared window must not show a spinner");
        }
        assert!(app.info.is_none(), "a probe from before Clear reopened the file");
        assert!(app.texture.is_none(), "a frame from before Clear was drawn");
    }

    #[test]
    fn about_window_renders() {
        let ctx = egui::Context::default();
        let mut app = App::with_ctx(&ctx);
        let mut t = 0.0;
        step(&mut app, &ctx, &mut t, vec![]);
        app.about_open = true;
        step(&mut app, &ctx, &mut t, vec![]);
        step(&mut app, &ctx, &mut t, vec![]);
        assert!(app.about_open);
    }

    /// The update check belongs to the real program: a test run builds its
    /// window through `with_ctx`, and must not go asking GitHub anything.
    #[test]
    fn a_test_window_asks_github_nothing() {
        let ctx = egui::Context::default();
        let mut app = App::with_ctx(&ctx);
        let mut t = 0.0;
        step(&mut app, &ctx, &mut t, vec![]);
        assert!(app.update.is_none(), "a check was started, or an answer arrived");
        assert!(app.update_on, "the switch starts on");
    }

    /// Each answer the check can give draws, in the window and in About. What
    /// is being guarded is the drawing: a state that cannot be laid out is a
    /// window that does not open.
    #[test]
    fn every_answer_the_check_can_give_draws() {
        let ctx = egui::Context::default();
        let mut app = App::with_ctx(&ctx);
        let mut t = 0.0;
        step(&mut app, &ctx, &mut t, vec![]);
        app.about_open = true;
        let release = update::Release {
            tag: "9.9".to_string(),
            url: "https://github.com/finnuen/finnCrop/releases/tag/9.9".to_string(),
        };
        for answer in [
            update::Checked::Current,
            update::Checked::Newer(release),
            update::Checked::Failed("GitHub answered 403".to_string()),
        ] {
            app.update = Some(answer);
            step(&mut app, &ctx, &mut t, vec![]);
        }
        // The switch off draws too, with nothing offered beside *About*.
        app.update_on = false;
        step(&mut app, &ctx, &mut t, vec![]);
        assert!(app.about_open);
    }

    #[test]
    fn gif_plan_is_always_saveable_and_capped() {
        let ctx = egui::Context::default();
        let mut app = App::with_ctx(&ctx);
        let mut t = 0.0;
        step(&mut app, &ctx, &mut t, vec![]);
        wait_until(&mut app, &ctx, &mut t, "ffmpeg", |a| a.bins().is_some());

        let src = make_src();
        app.open(&ctx, src);
        wait_until(&mut app, &ctx, &mut t, "preview", |a| a.texture.is_some());

        app.format = OutFormat::Gif;
        let p = app.plan().unwrap();
        assert_eq!(p.mode, Mode::Gif);
        assert_eq!(p.out_ext, "gif");
        assert!(p.can_save, "choosing GIF is itself a change, so Save must be enabled");
        let g = p.gif.unwrap();
        assert_eq!((g.width, g.height), (640, 360), "a picture under the cap is not scaled");
        assert_eq!((g.fps, g.colors), (15, 256));

        app.quality = Quality::Small;
        let g = app.plan().unwrap().gif.unwrap();
        assert_eq!((g.width, g.height), (480, 270), "the smaller quality steps the size down");
        assert_eq!((g.fps, g.colors), (10, 128));

        // And it really comes out as a GIF.
        app.quality = Quality::Medium;
        app.start = 1.0;
        app.end = 3.0;
        let out = std::env::temp_dir().join("vc_ui_tests").join("ui_anim.gif");
        let _ = std::fs::remove_file(&out);
        app.begin_export(&ctx, out.clone());
        step(&mut app, &ctx, &mut t, vec![]);
        wait_until(&mut app, &ctx, &mut t, "gif export", |a| a.export.is_none());
        assert!(
            matches!(app.notice, Some(Notice::Saved(_))),
            "notice: {:?}",
            match &app.notice {
                Some(Notice::Error(e)) => e.clone(),
                _ => String::new(),
            }
        );
        assert!(out.exists());
    }

    #[test]
    fn the_audio_formats_write_the_sound_and_no_picture() {
        let ctx = egui::Context::default();
        let mut app = App::with_ctx(&ctx);
        let mut t = 0.0;
        step(&mut app, &ctx, &mut t, vec![]);
        wait_until(&mut app, &ctx, &mut t, "ffmpeg", |a| a.bins().is_some());

        app.open(&ctx, make_src());
        wait_until(&mut app, &ctx, &mut t, "preview", |a| a.texture.is_some());

        // A box on the picture means nothing to the sound, and picking an audio
        // format is itself something to save.
        app.crop = crop::fit_aspect(640.0, 360.0, 1.0);
        app.format = OutFormat::Audio;
        let p = app.plan().unwrap();
        assert_eq!(p.mode, Mode::Audio);
        assert_eq!(p.out_ext, "m4a", "AAC is copied into .m4a");
        assert!(p.crop_px.is_none(), "a crop must not follow the sound out");
        assert!(p.can_save, "choosing an audio format is a change");
        assert!(p.warn.is_none(), "{:?}", p.warn);

        app.start = 1.0;
        app.end = 3.0;
        let out = std::env::temp_dir().join("vc_ui_tests").join("ui_sound.m4a");
        let _ = std::fs::remove_file(&out);
        app.begin_export(&ctx, out.clone());
        step(&mut app, &ctx, &mut t, vec![]);
        wait_until(&mut app, &ctx, &mut t, "audio export", |a| a.export.is_none());
        assert!(
            matches!(app.notice, Some(Notice::Saved(_))),
            "notice: {:?}",
            match &app.notice {
                Some(Notice::Error(e)) => e.clone(),
                _ => String::new(),
            }
        );
        let d = probe_raw(&out);
        assert!(d.contains("codec_name=aac"), "{d}");
        assert!(d.contains("codec_type=audio"), "{d}");
        assert!(!d.contains("codec_type=video"), "the export kept the picture:\n{d}");

        // MP3 re-encodes, and the quality step is its bitrate.
        app.format = OutFormat::Mp3;
        app.quality = Quality::Small;
        let p = app.plan().unwrap();
        assert_eq!((p.mode, p.out_ext.as_str()), (Mode::Audio, "mp3"));
        // Not ui_sound.mp3: that is the shared fixture other tests probe, and
        // writing over it mid-run makes their openings fail at random.
        let out2 = std::env::temp_dir().join("vc_ui_tests").join("ui_export.mp3");
        let _ = std::fs::remove_file(&out2);
        app.begin_export(&ctx, out2.clone());
        step(&mut app, &ctx, &mut t, vec![]);
        wait_until(&mut app, &ctx, &mut t, "mp3 export", |a| a.export.is_none());
        let d = probe_raw(&out2);
        assert!(d.contains("codec_name=mp3"), "{d}");
        assert!(!d.contains("codec_type=video"), "{d}");
    }

    #[test]
    fn extracting_audio_from_a_silent_video_is_refused() {
        let ctx = egui::Context::default();
        let mut app = App::with_ctx(&ctx);
        let mut t = 0.0;
        step(&mut app, &ctx, &mut t, vec![]);
        wait_until(&mut app, &ctx, &mut t, "ffmpeg", |a| a.bins().is_some());

        app.open(&ctx, make_silent_src());
        wait_until(&mut app, &ctx, &mut t, "preview", |a| a.info.is_some() && a.texture.is_some());
        assert!(app.info.as_ref().unwrap().a_codec.is_none());

        app.format = OutFormat::Audio;
        let p = app.plan().unwrap();
        assert!(!(p.can_save && p.warn.is_none()), "there is no sound to save");
        assert_eq!(p.warn.as_deref(), Some("This video has no audio track to extract."));
    }

    #[test]
    fn full_flow_drag_crop_export_and_cut() {
        let ctx = egui::Context::default();
        let mut app = App::with_ctx(&ctx);
        let mut t = 0.0;
        step(&mut app, &ctx, &mut t, vec![]);
        wait_until(&mut app, &ctx, &mut t, "ffmpeg", |a| a.bins().is_some());

        let src = make_src();
        app.open(&ctx, src.clone());
        wait_until(&mut app, &ctx, &mut t, "preview + keyframes", |a| a.texture.is_some() && !a.keyframes.is_empty());
        let info = app.info.clone().unwrap();
        assert_eq!((info.width, info.height), (640, 360));
        assert!(app.disp.width() > 100.0 && app.scale > 0.0);

        // Nothing changed: nothing to save (metadata kept).
        let p = app.plan().unwrap();
        assert_eq!(p.mode, Mode::Remux, "with no cut and no crop only the tags could change");
        assert!(!p.can_save);
        app.keep_metadata = false;
        assert!(app.plan().unwrap().can_save, "stripping metadata alone is a valid save");
        assert_eq!(app.plan().unwrap().mode, Mode::Remux, "stripping tags does not need a re-encode");
        app.keep_metadata = true;

        // Drag the bottom-right crop handle up-left with the real pointer events.
        let (disp, scale) = (app.disp, app.scale);
        let corner = pos2(disp.left() + app.crop.x1 * scale - 1.0, disp.top() + app.crop.y1 * scale - 1.0);
        let m = Modifiers::default();
        step(&mut app, &ctx, &mut t, vec![Event::PointerMoved(corner)]);
        step(&mut app, &ctx, &mut t, vec![Event::PointerButton { pos: corner, button: PointerButton::Primary, pressed: true, modifiers: m }]);
        for d in [20.0, 60.0, 100.0, 140.0] {
            step(&mut app, &ctx, &mut t, vec![Event::PointerMoved(corner - vec2(d, d * 0.6))]);
        }
        step(&mut app, &ctx, &mut t, vec![Event::PointerButton { pos: corner - vec2(140.0, 84.0), button: PointerButton::Primary, pressed: false, modifiers: m }]);
        step(&mut app, &ctx, &mut t, vec![]);
        assert!(app.crop.x1 < 640.0 - 100.0 / scale * 0.9, "crop did not move: {:?}", app.crop);
        assert!(app.crop.y1 < 360.0 - 50.0 / scale * 0.9, "crop did not move: {:?}", app.crop);
        assert!(app.crop.x0 == 0.0 && app.crop.y0 == 0.0);
        let p = app.plan().unwrap();
        assert_eq!(p.mode, Mode::Video);
        let (cw, ch, _, _) = p.crop_px.unwrap();

        // Aspect preset snaps the box (then put the dragged box back).
        let dragged = app.crop;
        app.aspect = Aspect::Square;
        app.crop = crop::fit_aspect(640.0, 360.0, 1.0);
        let (sw, sh, _, _) = app.plan().unwrap().crop_px.unwrap();
        assert_eq!((sw, sh), (360, 360));
        app.aspect = Aspect::Free;
        app.crop = dragged;

        // Export the dragged crop (re-encode).
        let out = std::env::temp_dir().join("vc_ui_tests").join("ui_cropped.mp4");
        let _ = std::fs::remove_file(&out);
        app.begin_export(&ctx, out.clone());
        assert!(app.export.is_some());
        step(&mut app, &ctx, &mut t, vec![]); // renders progress UI
        wait_until(&mut app, &ctx, &mut t, "crop export", |a| a.export.is_none());
        assert!(matches!(app.notice, Some(Notice::Saved(_))), "notice: {:?}", match &app.notice { Some(Notice::Error(e)) => e.clone(), _ => String::new() });
        let b = ffmpeg::find_bins().unwrap();
        let oi = ffmpeg::probe(&b, &out).unwrap();
        assert_eq!((oi.width, oi.height), (cw, ch));
        step(&mut app, &ctx, &mut t, vec![]); // renders the "Saved" notice

        // Reset crop and trim 2.4 .. 6.0. A cut always re-encodes, and it starts
        // exactly where the trim says - no keyframe shifting.
        app.crop = CropRect::full(640.0, 360.0);
        app.start = 2.4;
        app.end = 6.0;
        let p = app.plan().unwrap();
        assert_eq!(p.mode, Mode::Video);
        assert!((p.eff_start - 2.4).abs() < 0.001, "eff_start {}", p.eff_start);
        assert!((p.dur - 3.6).abs() < 0.01, "dur {}", p.dur);
        let out2 = std::env::temp_dir().join("vc_ui_tests").join("ui_cut.mp4");
        let _ = std::fs::remove_file(&out2);
        app.begin_export(&ctx, out2.clone());
        wait_until(&mut app, &ctx, &mut t, "cut export", |a| a.export.is_none());
        let oi = ffmpeg::probe(&b, &out2).unwrap();
        assert_eq!((oi.width, oi.height, oi.v_codec.as_str()), (640, 360, "h264"));
        assert!((oi.duration - 3.6).abs() < 0.2, "dur {}", oi.duration);

        // Opening a second file mid-session resets state.
        app.open(&ctx, src);
        wait_until(&mut app, &ctx, &mut t, "reopen", |a| a.texture.is_some() && a.info.is_some());
        assert!(app.crop.is_full(640.0, 360.0) && app.start == 0.0);
    }

    /// The output volume is opted into, and only for a sound that is kept:
    /// unticked, at 100%, with the track dropped, or for a GIF it changes
    /// nothing at all.
    #[test]
    fn the_output_volume_is_opted_into_and_only_for_kept_sound() {
        let ctx = egui::Context::default();
        let mut app = App::with_ctx(&ctx);
        let mut t = 0.0;
        step(&mut app, &ctx, &mut t, vec![]);
        wait_until(&mut app, &ctx, &mut t, "ffmpeg", |a| a.bins().is_some());

        app.open(&ctx, make_src());
        wait_until(&mut app, &ctx, &mut t, "preview", |a| a.info.is_some() && a.texture.is_some());

        app.volume = 150.0;
        let p = app.plan().unwrap();
        assert_eq!(p.volume, Some(1.5));
        assert!(p.can_save, "a volume change alone is something to save");
        assert_eq!(p.mode, Mode::Remux, "the picture is copied, only the sound is re-encoded");
        assert_eq!(p.out_ext, "mp4");

        app.volume = 100.0;
        assert!(app.plan().unwrap().volume.is_none(), "100% is no change");
        app.volume = 150.0;

        app.keep_audio = false;
        assert!(app.plan().unwrap().volume.is_none(), "a muted track has no volume");
        app.keep_audio = true;

        app.format = OutFormat::Audio;
        assert_eq!(app.plan().unwrap().volume, Some(1.5), "an audio export takes it too");

        app.format = OutFormat::Gif;
        assert!(app.plan().unwrap().volume.is_none(), "a GIF has no sound to turn");

        // A cut carries it too, and the sound is encoded into the video file.
        app.format = OutFormat::Same;
        app.start = 1.0;
        app.end = 2.0;
        let p = app.plan().unwrap();
        assert_eq!((p.mode, p.volume), (Mode::Video, Some(1.5)));

        // A container that cannot hold AAC becomes MKV rather than failing.
        app.open(&ctx, make_avi());
        wait_until(&mut app, &ctx, &mut t, "avi preview", |a| {
            a.info.as_ref().map(|i| i.ext == "avi").unwrap_or(false) && a.texture.is_some()
        });
        let p = app.plan().unwrap();
        assert_eq!((p.mode, p.out_ext.as_str()), (Mode::Remux, "mkv"), "AAC does not fit in AVI");
        assert!(p.warn.is_none(), "{:?}", p.warn);
        assert!(p.can_save, "the volume is the change being saved");
    }
}
