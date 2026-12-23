//! The music bed: extra audio files laid under the video.
//!
//! Nothing here touches ffmpeg or the window. It is the arithmetic of the
//! bed - where each file starts once crossfades overlap them, how many
//! repeats fill the clip when looping, where the fades fall - so the preview
//! and the export are both built from the same numbers and cannot disagree
//! about what the bed is.

use std::path::PathBuf;

/// One added audio file: where it is, how long it runs, what it holds, and how
/// loud it is in the bed - the row's own volume is the master level over all of
/// them.
#[derive(Clone, Debug, PartialEq)]
pub struct MusicTrack {
    pub path: PathBuf,
    pub duration: f64,
    pub codec: String,
    /// Percent of the file's own level, 0..=200, like the volume boxes.
    pub volume: f32,
}

/// Everything the audio row sets: the files in order and how they are laid
/// under the video.
#[derive(Clone, Debug)]
pub struct MusicBed {
    pub tracks: Vec<MusicTrack>,
    pub fade_in: f64,
    pub fade_out: f64,
    pub crossfade: bool,
    pub crossfade_secs: f64,
    /// Percent of the source level, like the volume box: 100 is as it is,
    /// 50 is half as loud.
    pub volume: f32,
    pub loop_on: bool,
}

/// One play of one file on the bed timeline. `start` is where it begins, and
/// it may begin before the one before it ends: that overlap is the crossfade.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Instance {
    pub track: usize,
    pub start: f64,
    pub len: f64,
    /// Crossfade with the instance before it, in seconds. Zero for the first.
    pub xfade_in: f64,
}

/// Where the fades fall on the finished bed.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Fades {
    pub fade_in: f64,
    pub fade_out: f64,
    pub fade_out_start: f64,
}

/// Where playback from a time in the middle of the bed begins.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct From {
    /// The time asked for.
    pub t0: f64,
    /// The first instance to read.
    pub first: usize,
    /// How far into that instance's file to start.
    pub local: f64,
    /// When it starts inside a crossfade, how much of that crossfade is left:
    /// the instance after `first` is read too, joined by this much acrossfade
    /// instead of a whole one.
    pub partial_xfade: f64,
}

/// Where the fades fall on a clip `out_len` seconds long, kept inside it: two
/// fades that together want more than the clip gets what is left after the
/// fade in, so the out never starts before the in ends.
pub fn fades(fade_in: f64, fade_out: f64, out_len: f64) -> Fades {
    let out_len = out_len.max(0.0);
    let fade_in = fade_in.max(0.0).min(out_len);
    let fade_out = fade_out.max(0.0).min((out_len - fade_in).max(0.0));
    Fades { fade_in, fade_out, fade_out_start: out_len - fade_out }
}

/// The gain of a fade at time `t` on the timeline it belongs to: linear, like
/// afade's own curve. 1.0 outside both fades.
pub fn fade_gain(fade_in: f64, fade_out: f64, out_len: f64, t: f64) -> f64 {
    let f = fades(fade_in, fade_out, out_len);
    let mut g = 1.0;
    if f.fade_in > 0.0 {
        g *= (t / f.fade_in).clamp(0.0, 1.0);
    }
    if f.fade_out > 0.0 {
        g *= ((out_len - t) / f.fade_out).clamp(0.0, 1.0);
    }
    g
}

/// The fade as an ffmpeg expression of `t`, for `volume=...:eval=frame`. A
/// segment beginning at `t0` is shifted so it is at the right place in the
/// curves, and `base` is the level the fade multiplies.
pub fn fade_expr(fade_in: f64, fade_out: f64, out_len: f64, t0: f64, base: f64) -> String {
    let f = fades(fade_in, fade_out, out_len);
    let mut e = num(base);
    if f.fade_in > 0.0 {
        e.push_str(&format!("*min(1,max(0,(t+{})/{}))", num(t0), num(f.fade_in)));
    }
    if f.fade_out > 0.0 {
        e.push_str(&format!(
            "*min(1,max(0,({}-(t+{}))/{}))",
            num(out_len),
            num(t0),
            num(f.fade_out)
        ));
    }
    e
}

impl MusicBed {
    /// The crossfade asked for, or zero when the switch is off.
    pub fn xfade(&self) -> f64 {
        if self.crossfade {
            self.crossfade_secs.max(0.0)
        } else {
            0.0
        }
    }

    /// True when there is nothing to mix.
    pub fn is_empty(&self) -> bool {
        self.tracks.is_empty()
    }

    /// The length of one pass of the list, crossfades included - what a
    /// picture follows when it is told to follow the audio.
    pub fn one_pass_len(&self) -> f64 {
        let mut len = 0.0;
        for (i, t) in self.tracks.iter().enumerate() {
            let d = t.duration.max(0.001);
            if i == 0 {
                len = d;
            } else {
                let xf = self.xfade().min(len / 2.0).min(d / 2.0);
                len += d - xf;
            }
        }
        len
    }

    /// The plays that fill `out_len` seconds, in order. Without looping this
    /// is the list once, even if it is shorter than the clip (the rest is
    /// silence); with looping the list repeats until the clip is covered.
    pub fn instances(&self, out_len: f64) -> Vec<Instance> {
        let out_len = out_len.max(0.0);
        let mut res: Vec<Instance> = Vec::new();
        if self.tracks.is_empty() || out_len <= 0.0 {
            return res;
        }
        let cf = self.xfade();
        let mut end = 0.0;
        let mut idx = 0;
        loop {
            let t = idx % self.tracks.len();
            let len = self.tracks[t].duration.max(0.001);
            // A crossfade takes half at most of either side, so it can never
            // outlast the material it is blending.
            let xf = if res.is_empty() { 0.0 } else { cf.min(end / 2.0).min(len / 2.0) };
            let start = end - xf;
            res.push(Instance { track: t, start, len, xfade_in: xf });
            end = start + len;
            idx += 1;
            if end >= out_len || (!self.loop_on && idx >= self.tracks.len()) {
                break;
            }
        }
        res
    }

    /// The fade in, the fade out and where the fade out begins, all kept
    /// inside the clip. The graph uses the free [`fades`] through
    /// [`MusicBed::gain_expr`]; this is for the tests.
    #[cfg(test)]
    pub fn fades(&self, out_len: f64) -> Fades {
        fades(self.fade_in, self.fade_out, out_len)
    }

    /// The bed's gain at time `t` on the bed timeline: the fades (linear, like
    /// afade's own curve) and the volume together. The graph uses
    /// [`MusicBed::gain_expr`] instead; this is the same curve written plainly,
    /// for the tests.
    #[cfg(test)]
    pub fn gain_at(&self, t: f64, out_len: f64) -> f64 {
        (self.volume / 100.0) as f64 * fade_gain(self.fade_in, self.fade_out, out_len, t)
    }

    /// The gain as an ffmpeg expression of `t`, shifted so that a segment
    /// beginning at `t0` is at the right place in the fade curves. Written for
    /// `volume=...:eval=frame`.
    pub fn gain_expr(&self, out_len: f64, t0: f64) -> String {
        fade_expr(self.fade_in, self.fade_out, out_len, t0, (self.volume / 100.0) as f64)
    }

    /// Where the bed is at `t0`: the instance under it, how far into that one,
    /// and the crossfade left when it lands inside one.
    pub fn from(&self, out_len: f64, t0: f64) -> Option<From> {
        let inst = self.instances(out_len);
        let last = inst.last()?;
        let t0 = t0.clamp(0.0, last.start + last.len);
        let mut i = 0;
        for (k, x) in inst.iter().enumerate() {
            if x.start <= t0 + 1e-9 {
                i = k;
            }
        }
        let x = inst[i];
        if i > 0 && t0 < x.start + x.xfade_in {
            let prev = inst[i - 1];
            Some(From {
                t0,
                first: i - 1,
                local: t0 - prev.start,
                partial_xfade: x.start + x.xfade_in - t0,
            })
        } else {
            Some(From { t0, first: i, local: t0 - x.start, partial_xfade: 0.0 })
        }
    }
}

/// A number as ffmpeg reads it: no exponent, no trailing zeros.
fn num(x: f64) -> String {
    let mut s = format!("{x:.4}");
    if s.contains('.') {
        s = s.trim_end_matches('0').trim_end_matches('.').to_string();
    }
    if s == "-0" {
        "0".to_string()
    } else {
        s
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tracks(durations: &[f64]) -> Vec<MusicTrack> {
        durations
            .iter()
            .enumerate()
            .map(|(i, d)| MusicTrack {
                path: PathBuf::from(format!("t{i}.mp3")),
                duration: *d,
                codec: "mp3".to_string(),
                volume: 100.0,
            })
            .collect()
    }

    fn bed(durations: &[f64]) -> MusicBed {
        MusicBed {
            tracks: tracks(durations),
            fade_in: 0.0,
            fade_out: 0.0,
            crossfade: false,
            crossfade_secs: 0.0,
            volume: 100.0,
            loop_on: false,
        }
    }

    #[test]
    fn the_list_plays_once_and_covers_the_clip_by_repeating_it() {
        let mut b = bed(&[2.0, 3.0]);
        assert!(!b.loop_on);
        // 4 s wanted, list is 5 s: one round is enough.
        let inst = b.instances(4.0);
        assert_eq!(inst.len(), 2);
        assert_eq!((inst[0].start, inst[1].start), (0.0, 2.0));
        // 7 s wanted: three more seconds needed, so the list repeats.
        b.loop_on = true;
        let inst = b.instances(7.0);
        assert_eq!(inst.len(), 3);
        assert_eq!(inst[2].track, 0, "the list starts over");
        assert_eq!(inst[2].start, 5.0);
        assert!(inst.last().unwrap().start + inst.last().unwrap().len >= 7.0);
    }

    #[test]
    fn one_pass_is_the_list_joined_with_its_crossfades() {
        let mut b = bed(&[2.0, 3.0, 1.0]);
        assert_eq!(b.one_pass_len(), 6.0, "no crossfade, just the parts");
        b.crossfade = true;
        b.crossfade_secs = 1.0;
        // 2 + (3-1) + (1-1) - the second join is capped at half of the 1 s part.
        assert_eq!(b.one_pass_len(), 2.0 + 2.0 + 0.5);
        // It agrees with what the instances cover.
        let inst = b.instances(1e9);
        assert!((inst.last().unwrap().start + inst.last().unwrap().len - b.one_pass_len()).abs() < 1e-9);
    }

    #[test]
    fn a_crossfade_overlaps_the_next_file_and_shortens_the_bed() {        let mut b = bed(&[2.0, 2.0]);
        b.crossfade = true;
        b.crossfade_secs = 1.0;
        let inst = b.instances(10.0);
        assert_eq!(inst.len(), 2);
        assert_eq!(inst[1].start, 1.0, "the second file starts one second before the first ends");
        assert_eq!(inst[1].xfade_in, 1.0);
        assert_eq!(inst.last().unwrap().start + inst.last().unwrap().len, 3.0, "10 s of bed is only 3 s");
        // Asking for more loops the pair, each join crossed.
        b.loop_on = true;
        let inst = b.instances(5.0);
        assert_eq!(inst[2].start, 2.0);
        assert_eq!(inst[2].xfade_in, 1.0);
        // A crossfade can never be longer than half of the shorter file.
        b.crossfade_secs = 9.0;
        let short = MusicBed { tracks: tracks(&[1.0, 1.0]), ..b };
        let inst = short.instances(5.0);
        assert_eq!(inst[1].xfade_in, 0.5);
    }

    #[test]
    fn a_fade_alone_rises_and_falls_around_one() {
        assert_eq!(fade_gain(0.0, 0.0, 10.0, 5.0), 1.0, "no fades is no change");
        assert_eq!(fade_gain(2.0, 0.0, 10.0, 0.0), 0.0);
        assert!((fade_gain(2.0, 0.0, 10.0, 1.0) - 0.5).abs() < 1e-9);
        assert_eq!(fade_gain(2.0, 0.0, 10.0, 3.0), 1.0, "past the fade in it is whole");
        assert!((fade_gain(0.0, 2.0, 10.0, 9.0) - 0.5).abs() < 1e-9);
        assert_eq!(fade_gain(0.0, 2.0, 10.0, 10.0), 0.0);
        // The expression says the same, shifted by where its segment starts.
        assert!(fade_expr(2.0, 2.0, 10.0, 4.0, 1.0).contains("(t+4)/2"));
    }

    #[test]
    fn fades_stay_inside_the_clip() {
        let mut b = bed(&[10.0]);
        b.fade_in = 2.0;
        b.fade_out = 2.0;
        let f = b.fades(10.0);
        assert_eq!(f, Fades { fade_in: 2.0, fade_out: 2.0, fade_out_start: 8.0 });
        // Both fades want 4 s of a 3 s clip: the out gets what the in leaves.
        let f = b.fades(3.0);
        assert_eq!(f, Fades { fade_in: 2.0, fade_out: 1.0, fade_out_start: 2.0 });
        // A fade longer than the clip is the clip.
        b.fade_in = 30.0;
        assert_eq!(b.fades(4.0).fade_in, 4.0);
    }

    #[test]
    fn the_gain_follows_the_fade_curves_and_the_volume() {
        let mut b = bed(&[10.0]);
        b.fade_in = 2.0;
        b.fade_out = 2.0;
        b.volume = 50.0;
        assert_eq!(b.gain_at(0.0, 10.0), 0.0);
        assert!((b.gain_at(1.0, 10.0) - 0.25).abs() < 1e-9, "half a fade at half volume");
        assert!((b.gain_at(5.0, 10.0) - 0.5).abs() < 1e-9, "the middle is the volume alone");
        assert!((b.gain_at(9.0, 10.0) - 0.25).abs() < 1e-9);
        assert_eq!(b.gain_at(10.0, 10.0), 0.0);

        // The expression says the same, shifted by where the segment starts.
        let e = b.gain_expr(10.0, 4.0);
        assert!(e.starts_with("0.5*min(1,max(0,(t+4)/2))"), "{e}");
        assert!(e.contains("*min(1,max(0,(10-(t+4))/2))"), "{e}");
    }

    #[test]
    fn playback_from_the_middle_starts_at_the_right_place() {
        let b = bed(&[2.0, 3.0]);
        let f = b.from(10.0, 2.5).unwrap();
        assert_eq!((f.first, f.partial_xfade), (1, 0.0));
        assert!((f.local - 0.5).abs() < 1e-9, "half a second into the second file: {}", f.local);
        // The first file covers the very start.
        let f = b.from(10.0, 0.0).unwrap();
        assert_eq!((f.first, f.local, f.partial_xfade), (0, 0.0, 0.0));
        // Past everything the bed has: the last moment of it.
        let f = b.from(10.0, 99.0).unwrap();
        assert_eq!(f.first, 1);
    }

    #[test]
    fn playback_inside_a_crossfade_keeps_the_rest_of_it() {
        let mut b = bed(&[2.0, 2.0]);
        b.crossfade = true;
        b.crossfade_secs = 1.0;
        // The join is 1.0..2.0 s; 1.25 s in, three quarters of it are left.
        let f = b.from(3.0, 1.25).unwrap();
        assert_eq!(f.first, 0, "the first file is still fading out");
        assert!((f.local - 1.25).abs() < 1e-9);
        assert!((f.partial_xfade - 0.75).abs() < 1e-9);
    }
}
