//! The sound that plays with the preview.
//!
//! The picture comes from `ffmpeg::Player`, which decodes video and nothing
//! else. This is the other half: one or two ffmpeg processes turn the open
//! file's sound and the added music into 16-bit stereo PCM, a thread mixes
//! them with a gain each, and waveOut plays the result.
//!
//! Two streams rather than one mixed file is what makes both volume boxes
//! live: the original's gain and the bed's gain are applied in software as the
//! buffers are handed to the card, exactly as the main volume box always was.
//! The export bakes the same mix into its filter graph instead.
//!
//! No crates are involved. waveOut is a handful of functions in winmm.dll, and
//! a preview needs nothing richer than "play these bytes, from here, now": no
//! mixer, no filters, no seeking. The card paces the thread, so the sound
//! cannot drift away from the clock the picture is paced by.

use crate::ffmpeg::{self, Bins, Res, VideoInfo};
use crate::music::{self, MusicBed};
use std::ffi::OsString;
use std::io::Read;
use std::path::Path;
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// What the sound is decoded to. Windows resamples to whatever the card runs
/// at, so one rate covers every device; 44.1 kHz is the fallback for a card
/// that will not take it.
const RATE: u32 = 48_000;
const FALLBACK_RATE: u32 = 44_100;
const CHANNELS: u16 = 2;
const BITS: u16 = 16;
/// Bytes in one sample frame: all channels, one sample each.
const BLOCK: usize = CHANNELS as usize * (BITS / 8) as usize;

/// One hand-over to the device: about 43 ms of sound. Big enough that the
/// thread is not woken constantly, small enough that a pause happens now.
const CHUNK: usize = 8192;
/// Buffers kept in flight, so one slow read does not leave a gap in the sound.
const BUFFERS: usize = 4;

/// The preview's loudness, held in thousandths so the window and the sound
/// thread can share it without a lock: 1000 is the source as it is, 2000 is
/// twice as loud.
const GAIN_ONE: u32 = 1000;
/// 200%: the top of the volume box. waveOutSetVolume cannot go past 100%, which is
/// why the scaling happens to the samples before the card sees them.
const GAIN_MAX: u32 = 2000;

/// A fade over the clip being played, applied in software to the mix: the two
/// fade lengths, the whole clip's length, and where this playback starts in it.
/// Used when a sound file is open - its fades cover the whole sound - and not
/// under a video, where the bed carries its own fades in its decoded stream.
#[derive(Clone, Copy)]
pub struct Fade {
    pub fade_in: f64,
    pub fade_out: f64,
    pub out_len: f64,
    pub t0: f64,
}

/// Which of the decoded streams is the music bed, if any: none, the only one
/// (a bed with no original sound), or the second (both).
#[derive(Clone, Copy, PartialEq, Debug)]
enum BedPos {
    None,
    First,
    Second,
}

/// Which stream is the bed: none without a bed, the only one without an
/// original, the second with both.
fn bed_pos(has_original: bool, has_bed: bool) -> BedPos {
    match (has_original, has_bed) {
        (_, false) => BedPos::None,
        (true, true) => BedPos::Second,
        (false, true) => BedPos::First,
    }
}

/// The sound for one playback: from `from` to `until`, 16-bit stereo, from
/// one source or two.
///
/// Created when playback starts, dropped when it stops. The thread waits for
/// `begin` before it plays anything, because the decoders seek from scratch
/// and the picture is the slower of them: sound that started at its own first
/// byte would run ahead of the video.
pub struct Sound {
    begun: Arc<AtomicBool>,
    cancel: Arc<AtomicBool>,
    /// One per decoding process, so stopping kills every one of them.
    children: Vec<Arc<Mutex<Option<std::process::Child>>>>,
    /// Level of the file's own sound (its percentage under the master), and
    /// of the added audio (the master itself), in thousandths. Read afresh for
    /// every buffer.
    main: Arc<AtomicU32>,
    bed: Arc<AtomicU32>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Sound {
    /// Starts the preview's sound for what is open: the original track (when
    /// asked for) and the music bed (when there is one), each decoded by its
    /// own ffmpeg process so their volumes can move independently while they
    /// play. `gain` is the level of the file's own sound and `bed_gain` the
    /// added audio's master level, both as factors.
    #[allow(clippy::too_many_arguments)]
    pub fn start_preview(
        bins: &Bins,
        parts: Option<&[VideoInfo]>,
        input: &Path,
        has_original: bool,
        from: f64,
        until: f64,
        bed_from: f64,
        bed_out_len: f64,
        music: Option<&MusicBed>,
        gain: f32,
        bed_gain: f32,
        fade: Option<Fade>,
        main_xfade: f64,
    ) -> Res<Self> {
        #[cfg(not(windows))]
        {
            let _ = (bins, parts, input, has_original, from, until, bed_from, bed_out_len, music, gain, bed_gain, fade, main_xfade);
            return Err("Sound is played on Windows only".to_string());
        }

        #[cfg(windows)]
        {
            // The device is opened first: its rate decides what ffmpeg is asked
            // for, and a machine with no working output stops here rather than
            // decoding into nothing.
            let device = Device::open().ok_or_else(no_device)?;
            let mut commands: Vec<Vec<OsString>> = Vec::new();
            if has_original {
                commands.push(ffmpeg::pcm_source_args(parts, input, from, until, device.rate, main_xfade)?);
            }
            if let Some(m) = music {
                commands.push(ffmpeg::bed_pcm_args(m, bed_from, bed_out_len, device.rate));
            }
            // Which of the streams is the bed: the second when there is an
            // original too, the only one when there is not, and none when no
            // bed was added - the bed's volume must not touch the file's own
            // sound then.
            let bed_pos = bed_pos(has_original, music.is_some());
            if commands.is_empty() {
                return Err("There is no sound to play.".to_string());
            }
            Self::spawn(bins, commands, device, gain, bed_gain, fade, bed_pos)
        }
    }

    #[cfg(windows)]
    fn spawn(
        bins: &Bins,
        commands: Vec<Vec<OsString>>,
        device: Device,
        gain: f32,
        bed_gain: f32,
        fade: Option<Fade>,
        bed_pos: BedPos,
    ) -> Res<Self> {
        let mut children = Vec::new();
        let mut readers = Vec::new();
        for args in commands {
            let mut child = ffmpeg::command(&bins.ffmpeg)
                .args(&args)
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .spawn()
                .map_err(|e| format!("Could not start the sound: {e}"))?;
            readers.push(child.stdout.take().ok_or("ffmpeg gave no sound to read")?);
            children.push(Arc::new(Mutex::new(Some(child))));
        }

        let begun = Arc::new(AtomicBool::new(false));
        let cancel = Arc::new(AtomicBool::new(false));
        let main = Arc::new(AtomicU32::new(to_milli(gain)));
        let bed = Arc::new(AtomicU32::new(to_milli(bed_gain)));
        let thread = {
            let (b, c, m, g) = (begun.clone(), cancel.clone(), main.clone(), bed.clone());
            let mut it = readers.into_iter();
            let first = it.next().ok_or("There is no sound to play.")?;
            let second = it.next();
            std::thread::spawn(move || sink(first, second, device, b, c, m, g, fade, bed_pos))
        };
        Ok(Self { begun, cancel, children, main, bed, thread: Some(thread) })
    }

    /// The first picture is on screen: let the sound follow it.
    pub fn begin(&self) {
        self.begun.store(true, Ordering::Relaxed);
    }

    /// Sets the two levels: the file's own sound (its percentage under the
    /// master) and the added audio's master, both as factors (1.0 is as it is).
    /// The next buffer is filled at the new levels, ramped across its ~43 ms so
    /// a drag glides instead of clicking.
    pub fn set_gains(&self, main: f32, bed: f32) {
        self.main.store(to_milli(main), Ordering::Relaxed);
        self.bed.store(to_milli(bed), Ordering::Relaxed);
    }

    /// Stops the sound now. Safe to call more than once; also runs on drop.
    ///
    /// The decoders have to be killed before the thread is joined: that thread
    /// is blocked reading a pipe, and only a dead ffmpeg closes it.
    pub fn stop(&mut self) {
        self.cancel.store(true, Ordering::Relaxed);
        for child in &self.children {
            if let Ok(mut slot) = child.lock() {
                if let Some(mut c) = slot.take() {
                    let _ = c.kill();
                    let _ = c.wait();
                }
            }
        }
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

impl Drop for Sound {
    fn drop(&mut self) {
        self.stop();
    }
}

fn no_device() -> String {
    "No sound device would open".to_string()
}

/// Fills `buf` as far as the decoder has data for. A short read is the end of
/// the range: the last hand-over of a clip is normally shorter than a buffer.
fn read_upto(r: &mut impl Read, buf: &mut [u8]) -> usize {
    let mut n = 0;
    while n < buf.len() {
        match r.read(&mut buf[n..]) {
            Ok(0) => break,
            Ok(k) => n += k,
            Err(_) => break,
        }
    }
    n
}

/// A gain as thousandths, clamped to what the volume box offers.
fn to_milli(gain: f32) -> u32 {
    ((gain as f64 * GAIN_ONE as f64).round() as i64).clamp(0, GAIN_MAX as i64) as u32
}

/// One sample at one gain. Rounded to the nearest step and clipped rather than
/// wrapped: a boosted sample that runs out of range becomes the loudest the
/// format can hold, which is what a volume control should do.
#[cfg_attr(not(windows), allow(dead_code))]
fn scaled(v: i16, milli: u32) -> i16 {
    if milli == GAIN_ONE {
        return v;
    }
    let x = v as i32 * milli as i32;
    let half = GAIN_ONE as i32 / 2;
    let r = if x >= 0 { (x + half) / GAIN_ONE as i32 } else { (x - half) / GAIN_ONE as i32 };
    r.clamp(i16::MIN as i32, i16::MAX as i32) as i16
}

/// Scales a whole buffer, ramping from the level it last had to the one asked
/// for, so a moving box glides instead of stepping at buffer boundaries.
/// Both channels of a frame always get the same gain. Returns the level the
/// next buffer starts from.
#[cfg_attr(not(windows), allow(dead_code))]
fn apply_gain(buf: &mut [u8], from: u32, to: u32) -> u32 {
    let frames = buf.len() / BLOCK;
    if frames == 0 {
        return to;
    }
    if from == to && from == GAIN_ONE {
        return to;
    }
    let span = to as i64 - from as i64;
    for f in 0..frames {
        let milli = if frames == 1 {
            to
        } else {
            // The last frame lands exactly on the new level.
            (from as i64 + span * f as i64 / (frames as i64 - 1)) as u32
        };
        let o = f * BLOCK;
        for ch in 0..CHANNELS as usize {
            let i = o + ch * 2;
            let v = i16::from_le_bytes([buf[i], buf[i + 1]]);
            buf[i..i + 2].copy_from_slice(&scaled(v, milli).to_le_bytes());
        }
    }
    to
}

/// The gain at frame `f` of `frames`, on the way from `from` to `to`.
fn ramp(from: u32, to: u32, f: usize, frames: usize) -> u32 {
    if frames <= 1 {
        return to;
    }
    (from as i64 + (to as i64 - from as i64) * f as i64 / (frames as i64 - 1)) as u32
}

/// Adds `b` onto `a` with a gain for each, both ramped across the buffer from
/// the levels they last had to the ones asked for, so a drag glides instead
/// of stepping. A sum past what 16 bits hold is clipped, not wrapped.
#[cfg_attr(not(windows), allow(dead_code))]
fn mix(a: &mut [u8], b: &[u8], a_from: u32, a_to: u32, b_from: u32, b_to: u32) {
    let frames = a.len() / BLOCK;
    for f in 0..frames {
        let (ga, gb) = (ramp(a_from, a_to, f, frames), ramp(b_from, b_to, f, frames));
        let o = f * BLOCK;
        for ch in 0..CHANNELS as usize {
            let i = o + ch * 2;
            let va = i16::from_le_bytes([a[i], a[i + 1]]);
            let vb = i16::from_le_bytes([b[i], b[i + 1]]);
            let s = scaled(va, ga) as i32 + scaled(vb, gb) as i32;
            let s = s.clamp(i16::MIN as i32, i16::MAX as i32) as i16;
            a[i..i + 2].copy_from_slice(&s.to_le_bytes());
        }
    }
}

#[cfg(windows)]
mod sys {
    //! The calls in winmm this needs, and the two structures they take.

    #[repr(C)]
    pub struct WaveFormatEx {
        pub format_tag: u16,
        pub channels: u16,
        pub samples_per_sec: u32,
        pub avg_bytes_per_sec: u32,
        pub block_align: u16,
        pub bits: u16,
        pub extra: u16,
    }

    /// Field offsets are what matter to winmm; the trailing padding of the
    /// Rust struct is never read.
    #[repr(C)]
    pub struct WaveHdr {
        pub data: *mut u8,
        pub length: u32,
        pub recorded: u32,
        pub user: usize,
        pub flags: u32,
        pub loops: u32,
        pub next: *mut WaveHdr,
        pub reserved: usize,
    }

    /// Where the device has got to: the kind of count, then the count. The C
    /// structure is 12 bytes, because its union is as wide as the MIDI member;
    /// a short size is refused outright.
    #[cfg(test)]
    #[repr(C)]
    pub struct MmTime {
        pub kind: u32,
        pub value: u32,
        pub extra: u32,
    }

    pub const WAVE_MAPPER: usize = usize::MAX;
    pub const CALLBACK_NULL: u32 = 0;
    pub const WHDR_DONE: u32 = 0x0000_0001;
    #[cfg(test)]
    pub const TIME_SAMPLES: u32 = 0x0002;
    #[cfg(test)]
    pub const TIME_BYTES: u32 = 0x0004;

    #[link(name = "winmm")]
    extern "system" {
        pub fn waveOutOpen(
            handle: *mut isize,
            device: usize,
            format: *const WaveFormatEx,
            callback: usize,
            instance: usize,
            flags: u32,
        ) -> u32;
        pub fn waveOutPrepareHeader(handle: isize, hdr: *mut WaveHdr, size: u32) -> u32;
        pub fn waveOutWrite(handle: isize, hdr: *mut WaveHdr, size: u32) -> u32;
        pub fn waveOutReset(handle: isize) -> u32;
        #[cfg(test)]
        pub fn waveOutGetPosition(handle: isize, time: *mut MmTime, size: u32) -> u32;
        pub fn waveOutUnprepareHeader(handle: isize, hdr: *mut WaveHdr, size: u32) -> u32;
        pub fn waveOutClose(handle: isize) -> u32;
    }
}

#[cfg(windows)]
struct Slot {
    hdr: Box<sys::WaveHdr>,
    data: Vec<u8>,
    /// Written to the device and not yet finished with.
    busy: bool,
}

#[cfg(windows)]
struct Device {
    handle: isize,
    /// The rate the device accepted, in Hz.
    rate: u32,
    slots: Vec<Slot>,
}

// The device handle and its buffers travel together and are only ever touched
// by the thread that owns them; the raw pointers inside WAVEHDR are what makes
// the compiler unwilling.
#[cfg(windows)]
unsafe impl Send for Slot {}
#[cfg(windows)]
unsafe impl Send for Device {}

#[cfg(windows)]
impl Device {
    /// Opens the default output at 48 kHz, or 44.1 kHz if it insists.
    fn open() -> Option<Device> {
        for rate in [RATE, FALLBACK_RATE] {
            let format = sys::WaveFormatEx {
                format_tag: 1, // WAVE_FORMAT_PCM
                channels: CHANNELS,
                samples_per_sec: rate,
                avg_bytes_per_sec: rate * BLOCK as u32,
                block_align: BLOCK as u16,
                bits: BITS,
                extra: 0,
            };
            let mut handle: isize = 0;
            let opened =
                unsafe { sys::waveOutOpen(&mut handle, sys::WAVE_MAPPER, &format, 0, 0, sys::CALLBACK_NULL) };
            if opened != 0 {
                continue;
            }
            let mut device = Device { handle, rate, slots: Vec::new() };
            let size = std::mem::size_of::<sys::WaveHdr>() as u32;
            let mut ok = true;
            for _ in 0..BUFFERS {
                let mut data = vec![0u8; CHUNK];
                let mut hdr = Box::new(sys::WaveHdr {
                    data: data.as_mut_ptr(),
                    length: CHUNK as u32,
                    recorded: 0,
                    user: 0,
                    flags: 0,
                    loops: 0,
                    next: std::ptr::null_mut(),
                    reserved: 0,
                });
                if unsafe { sys::waveOutPrepareHeader(handle, hdr.as_mut(), size) } != 0 {
                    ok = false;
                    break;
                }
                device.slots.push(Slot { hdr, data, busy: false });
            }
            if ok {
                return Some(device);
            }
            // Dropping closes the device and puts back whatever was prepared.
        }
        None
    }

    fn done(slot: &Slot) -> bool {
        let flags = unsafe { std::ptr::read_volatile::<u32>(&slot.hdr.flags) };
        flags & sys::WHDR_DONE != 0
    }

    /// A buffer the device has finished with, waiting for one if every buffer
    /// is still ahead of the playhead.
    fn free(&self, cancel: &AtomicBool) -> Option<usize> {
        loop {
            if cancel.load(Ordering::Relaxed) {
                return None;
            }
            if let Some(i) = self.slots.iter().position(|s| !s.busy || Device::done(s)) {
                return Some(i);
            }
            std::thread::sleep(Duration::from_millis(2));
        }
    }

    fn play(&mut self, bytes: &[u8], cancel: &AtomicBool) -> bool {
        let Some(i) = self.free(cancel) else { return false };
        let slot = &mut self.slots[i];
        let n = bytes.len().min(slot.data.len());
        slot.data[..n].copy_from_slice(&bytes[..n]);
        slot.hdr.length = n as u32;
        slot.hdr.flags &= !sys::WHDR_DONE;
        slot.busy = true;
        let size = std::mem::size_of::<sys::WaveHdr>() as u32;
        unsafe { sys::waveOutWrite(self.handle, slot.hdr.as_mut(), size) == 0 }
    }

    fn idle(&self) -> bool {
        self.slots.iter().all(|s| !s.busy || Device::done(s))
    }

    /// Sample frames the device has played since it was opened. Drivers may
    /// answer in bytes instead, which is the same count in another unit.
    #[cfg(test)]
    fn played_samples(&self) -> u32 {
        let mut t = sys::MmTime { kind: sys::TIME_SAMPLES, value: 0, extra: 0 };
        let size = std::mem::size_of::<sys::MmTime>() as u32;
        if unsafe { sys::waveOutGetPosition(self.handle, &mut t, size) } != 0 {
            return 0;
        }
        match t.kind {
            sys::TIME_SAMPLES => t.value,
            sys::TIME_BYTES => t.value / BLOCK as u32,
            _ => 0,
        }
    }
}

#[cfg(windows)]
impl Drop for Device {
    fn drop(&mut self) {
        let handle = self.handle;
        let size = std::mem::size_of::<sys::WaveHdr>() as u32;
        unsafe {
            sys::waveOutReset(handle);
            for slot in &mut self.slots {
                sys::waveOutUnprepareHeader(handle, slot.hdr.as_mut(), size);
            }
            sys::waveOutClose(handle);
        }
    }
}

/// The thread: waits for the picture, then feeds the card from the pipes.
///
/// `a` is the original track and `b` the music bed, either of which may be
/// missing. A buffer is read from each per hand-over, mixed with their own
/// gains, and written once, so the two decoders stay in step by construction:
/// neither can run ahead of the other by more than a pipe's worth.
///
/// `fade`, when set, is applied to the mix in software - the fade of a sound
/// file covers the whole of it, bed or no bed - so it is heard while playing
/// and while the numbers are being changed.
#[cfg(windows)]
#[allow(clippy::too_many_arguments)]
fn sink(
    mut a: impl Read,
    mut b: Option<impl Read>,
    mut device: Device,
    begun: Arc<AtomicBool>,
    cancel: Arc<AtomicBool>,
    main: Arc<AtomicU32>,
    bed: Arc<AtomicU32>,
    fade: Option<Fade>,
    bed_pos: BedPos,
) {
    let rate = device.rate.max(1) as f64;
    let mut last_main = main.load(Ordering::Relaxed);
    let mut last_bed = bed.load(Ordering::Relaxed);
    let mut last_fade = fade.map(|f| music::fade_gain(f.fade_in, f.fade_out, f.out_len, f.t0)).unwrap_or(1.0);
    let mut played: u64 = 0;
    let mut started = false;
    let mut buf_a = vec![0u8; CHUNK];
    let mut buf_b = vec![0u8; CHUNK];
    loop {
        if cancel.load(Ordering::Relaxed) {
            return;
        }
        let n = read_upto(&mut a, &mut buf_a);
        let m = match b.as_mut() {
            Some(r) => read_upto(r, &mut buf_b),
            None => 0,
        };
        if n == 0 && m == 0 {
            break; // end of the trimmed range
        }
        if !started {
            // The first buffer of each decoder is read before the picture is
            // waited for, so a slow seek in the sound is spent while the video
            // is still finding its own frame: the sound then begins with the
            // picture instead of after it.
            while !begun.load(Ordering::Relaxed) {
                if cancel.load(Ordering::Relaxed) {
                    return;
                }
                std::thread::sleep(Duration::from_millis(2));
            }
            started = true;
        }
        let len = n.max(m);
        let frames = len / BLOCK;
        // A source that has ended leaves silence, so the other keeps its place.
        for x in &mut buf_a[n..len] {
            *x = 0;
        }
        for x in &mut buf_b[m..len] {
            *x = 0;
        }
        // Read the volumes once per buffer: the ramps then cover the whole
        // hand-over, and a fast drag makes one smooth step per 43 ms.
        //
        // The file's own sound plays at its percentage under the master; the
        // added audio plays at the master, with each file's level already in
        // its decoded stream. Which stream is the bed decides where each gain
        // goes, and the fade, if any, multiplies both.
        let now_main = main.load(Ordering::Relaxed);
        let now_bed = bed.load(Ordering::Relaxed);
        let next_fade = match fade {
            Some(f) => music::fade_gain(f.fade_in, f.fade_out, f.out_len, f.t0 + (played + frames as u64) as f64 / rate),
            None => 1.0,
        };
        let faded = |g: u32, f: f64| (g as f64 * f).round() as u32;
        let two = b.is_some();
        let levels = |main: u32, bed: u32| -> (u32, u32) {
            match bed_pos {
                BedPos::None => (main, 0),
                // The bed is the only stream, and the master level is already
                // in `bed`.
                BedPos::First => (bed, 0),
                // `main` is the file's sound at its own level under the master,
                // `bed` the master itself.
                BedPos::Second => (main, bed),
            }
        };
        let (a_from, b_from) = levels(last_main, last_bed);
        let (a_to, b_to) = levels(now_main, now_bed);
        let (a_from, b_from) = (faded(a_from, last_fade), faded(b_from, last_fade));
        let (a_to, b_to) = (faded(a_to, next_fade), faded(b_to, next_fade));
        if two {
            mix(&mut buf_a[..len], &buf_b[..len], a_from, a_to, b_from, b_to);
        } else {
            apply_gain(&mut buf_a[..len], a_from, a_to);
        }
        last_main = now_main;
        last_bed = now_bed;
        last_fade = next_fade;
        played += frames as u64;
        if !device.play(&buf_a[..len], &cancel) {
            return;
        }
    }

    // Whatever is queued still has to play, or the last word of the clip is cut.
    while !device.idle() {
        if cancel.load(Ordering::Relaxed) {
            return;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;
    use std::time::Instant;

    fn bins() -> Bins {
        ffmpeg::find_bins().expect("ffmpeg/ffprobe needed for tests")
    }

    /// 3 s of a 440 Hz tone over a test pattern, built once and shared.
    fn make_source() -> std::path::PathBuf {
        static SRC: std::sync::OnceLock<std::path::PathBuf> = std::sync::OnceLock::new();
        SRC.get_or_init(|| {
            let dir = std::env::temp_dir().join("vc_audio_tests");
            std::fs::create_dir_all(&dir).unwrap();
            let p = dir.join("tone.mp4");
            let b = bins();
            let st = Command::new(&b.ffmpeg)
                .args(["-v", "error", "-y", "-f", "lavfi", "-i", "testsrc2=size=320x180:rate=30"])
                .args(["-f", "lavfi", "-i", "sine=frequency=440"])
                .args(["-t", "3", "-c:v", "libx264", "-pix_fmt", "yuv420p", "-c:a", "aac"])
                .arg(&p)
                .status()
                .unwrap();
            assert!(st.success());
            p
        })
        .clone()
    }

    /// The sound half of playback: ffmpeg must produce 16-bit stereo at the
    /// rate asked for, for exactly the trimmed range, with the tone in it.
    #[test]
    fn the_sound_is_pcm_for_the_trimmed_range_only() {
        let b = bins();
        let src = make_source();
        let mut child = ffmpeg::command(&b.ffmpeg)
            .args(ffmpeg::pcm_source_args(None, &src, 1.0, 2.0, RATE, 0.0).unwrap())
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let mut out = Vec::new();
        child.stdout.take().unwrap().read_to_end(&mut out).unwrap();
        assert!(child.wait().unwrap().success());

        let want = RATE as f64 * BLOCK as f64; // one second of sound
        let got = out.len() as f64;
        assert!((got - want).abs() < (CHUNK * 2) as f64, "got {got} bytes, wanted about {want}");
        assert!(out.iter().any(|b| *b != 0), "the sound came out as silence");
    }

    /// What the preview's original-source command asks for: the first audio
    /// track, no picture, the trimmed range, and the device's shape.
    #[test]
    fn pcm_args_take_the_first_audio_track_and_no_picture() {
        let args: Vec<String> = ffmpeg::pcm_source_args(None, Path::new("in.mp4"), 1.5, 4.25, RATE, 0.0)
            .unwrap()
            .iter()
            .map(|a| a.to_string_lossy().to_string())
            .collect();
        let joined = args.join(" ");
        assert!(joined.contains("-map 0:a:0"), "{joined}");
        assert!(joined.contains("-vn"), "{joined}");
        assert!(joined.contains("-ss 1.500"), "{joined}");
        assert!(joined.contains("-t 2.750"), "{joined}");
        assert!(joined.contains("-ac 2"), "{joined}");
        assert!(joined.contains("-ar 48000"), "{joined}");
        assert!(joined.ends_with("-f s16le -"), "{joined}");
    }

    /// The two gains of the mixer: a buffer of each source is added at its own
    /// level, the ramp lands on the level asked for, and a sum past 16 bits is
    /// clipped rather than wrapped.
    #[test]
    fn the_mixer_adds_two_sources_at_their_own_gains() {        let samples = |v: &[i16]| v.iter().flat_map(|s| s.to_le_bytes()).collect::<Vec<u8>>();
        let read = |b: &[u8]| (0..b.len() / 2).map(|i| i16::from_le_bytes([b[i * 2], b[i * 2 + 1]])).collect::<Vec<i16>>();

        // Four frames (stereo) of a tone, four of another.
        let mut a = samples(&[1000, 1000, 1000, 1000, 1000, 1000, 1000, 1000]);
        let b = samples(&[2000, 2000, 2000, 2000, 2000, 2000, 2000, 2000]);
        mix(&mut a, &b, GAIN_ONE, GAIN_ONE, GAIN_ONE / 2, GAIN_ONE / 2);
        // At full gain on a and half on b: 1000 + 1000 everywhere.
        assert!(read(&a).iter().all(|&s| s == 2000), "{:?}", read(&a));

        // A ramp from half to full: the first frame at half, the last at full.
        let mut a = samples(&[1000, 1000, 1000, 1000, 1000, 1000, 1000, 1000]);
        let b = samples(&[0; 8]);
        mix(&mut a, &b, GAIN_ONE / 2, GAIN_ONE, GAIN_ONE, GAIN_ONE);
        let out = read(&a);
        assert_eq!(out[0], 500, "the first frame is at the level it had");
        assert_eq!(out[6], 1000, "the last lands exactly on the new one");

        // Clipped, not wrapped: a loud pair stays at the format's edge.
        let mut a = samples(&[30000, 30000, 30000, 30000]);
        let b = samples(&[30000, 30000, 30000, 30000]);
        mix(&mut a, &b, GAIN_ONE, GAIN_ONE, GAIN_ONE, GAIN_ONE);
        assert!(read(&a).iter().all(|&s| s == i16::MAX), "{:?}", read(&a));
    }

    /// The bed's level is applied to the bed and only to it: to the second
    /// stream when there is an original, to the only one when there is not,
    /// and to nothing when no bed was added - a lone video must not be turned
    /// down by it.
    #[test]
    fn the_bed_gain_is_applied_where_the_bed_is() {
        assert_eq!(bed_pos(true, true), BedPos::Second);
        assert_eq!(bed_pos(false, true), BedPos::First);
        assert_eq!(bed_pos(true, false), BedPos::None);
        assert_eq!(bed_pos(false, false), BedPos::None);
    }

    /// The preview's volume is applied to the samples by hand: half is half,
    /// double is double, and a boosted sample that runs out of range clips at
    /// the top of the scale instead of wrapping round to noise. 100% must be
    /// bit-exact, or a video with the volume left alone would be altered.
    #[test]
    fn the_gain_scales_samples_and_clips() {
        assert_eq!(scaled(1000, 500), 500);
        assert_eq!(scaled(1000, 2000), 2000);
        assert_eq!(scaled(-1000, 500), -500);
        assert_eq!(scaled(20000, 2000), i16::MAX);
        assert_eq!(scaled(-20000, 2000), i16::MIN);
        assert_eq!(scaled(1234, GAIN_ONE), 1234);
        assert_eq!(scaled(-1234, GAIN_ONE), -1234);
        assert_eq!(scaled(1234, 0), 0);
        // Out-of-range requests are clamped to the box's range, not obeyed.
        assert_eq!(to_milli(2.5), GAIN_MAX);
        assert_eq!(to_milli(-1.0), 0);
        assert_eq!(to_milli(1.0), GAIN_ONE);
    }

    /// A moved volume box ramps across the buffer rather than stepping: the first
    /// frame at the level it had, the last at the level asked for, and both
    /// channels of a frame together so the picture does not wander between
    /// the speakers.
    #[test]
    fn the_gain_moves_along_the_buffer_without_a_step() {
        let frames = 4;
        let mut buf = vec![0u8; frames * BLOCK];
        for f in 0..frames {
            for ch in 0..CHANNELS as usize {
                let i = f * BLOCK + ch * 2;
                buf[i..i + 2].copy_from_slice(&1000i16.to_le_bytes());
            }
        }

        let next = apply_gain(&mut buf, 1000, 2000);
        assert_eq!(next, 2000, "the next buffer must start where this one ended");

        let at = |f: usize, ch: usize| {
            let i = f * BLOCK + ch * 2;
            i16::from_le_bytes([buf[i], buf[i + 1]])
        };
        let heard: Vec<i16> = (0..frames).map(|f| at(f, 0)).collect();
        assert_eq!(heard, vec![1000, 1333, 1666, 2000]);
        for f in 0..frames {
            assert_eq!(at(f, 0), at(f, 1), "frame {f} has a different gain on each channel");
        }

        // 100% is a copy: the samples come back untouched.
        let before = buf.clone();
        apply_gain(&mut buf, GAIN_ONE, GAIN_ONE);
        assert_eq!(buf, before);
    }

    /// The winmm half, as far as a machine without ears can check it: a short
    /// tone is handed to the device, and the device's own clock has to move by
    /// the length of it. A machine with no output device at all skips this;
    /// Windows mixes in software, so a box with no speakers still plays.
    #[test]
    #[cfg(windows)]
    fn the_device_plays_what_it_is_given() {
        let Some(mut device) = Device::open() else { return };
        let rate = device.rate as usize;
        let frames = rate / 5; // 0.2 s
        let mut pcm = Vec::with_capacity(frames * BLOCK);
        for i in 0..frames {
            let phase = i as f64 / rate as f64 * 440.0 * std::f64::consts::TAU;
            let v = (phase.sin() * 3000.0) as i16;
            for _ in 0..CHANNELS {
                pcm.extend_from_slice(&v.to_le_bytes());
            }
        }

        let cancel = AtomicBool::new(false);
        let began = Instant::now();
        for chunk in pcm.chunks(CHUNK) {
            assert!(device.play(chunk, &cancel), "the device refused a buffer");
        }
        // play() waits for a free buffer, so handing it over already took the
        // length of the tone; the clock is then checked until it catches up.
        let mut played = 0;
        while began.elapsed() < Duration::from_secs(5) {
            played = device.played_samples();
            if played as usize >= frames - rate / 50 {
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(played as usize >= frames / 2, "the device played {played} of {frames} sample frames");
    }
}
