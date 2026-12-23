//! Peaks for the waveform an audio file is drawn as.
//!
//! A sound file has no picture to show, so the window shows its shape instead:
//! one column per pixel of width, each holding the quietest and loudest sample
//! in that slice. The samples come from ffmpeg at a low rate (see
//! `ffmpeg::wave_args`), which is all a drawing needs and keeps a long file's
//! decode small.

/// Turns mono 16-bit PCM into `bins` pairs of (lowest, highest) sample, each
/// in -1..1, for one column of the drawn waveform.
pub fn from_pcm(bytes: &[u8], bins: usize) -> Vec<(f32, f32)> {
    let bins = bins.max(1);
    let mut out = vec![(0.0f32, 0.0f32); bins];
    let n = bytes.len() / 2;
    if n == 0 {
        return out;
    }
    for i in 0..n {
        let s = i16::from_le_bytes([bytes[i * 2], bytes[i * 2 + 1]]) as f32 / 32768.0;
        let b = (i * bins / n).min(bins - 1);
        let e = &mut out[b];
        if s < e.0 {
            e.0 = s;
        }
        if s > e.1 {
            e.1 = s;
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pcm(samples: &[i16]) -> Vec<u8> {
        samples.iter().flat_map(|s| s.to_le_bytes()).collect()
    }

    #[test]
    fn silence_is_a_flat_line() {
        let w = from_pcm(&pcm(&[0; 100]), 10);
        assert_eq!(w.len(), 10);
        assert!(w.iter().all(|&(lo, hi)| lo == 0.0 && hi == 0.0));
        // Nothing to read is still the asked-for number of columns.
        assert_eq!(from_pcm(&[], 4), vec![(0.0, 0.0); 4]);
    }

    #[test]
    fn each_column_keeps_the_quietest_and_loudest_sample() {
        // Ten samples into five columns: each column is a pair.
        let w = from_pcm(&pcm(&[-1000, 2000, -3000, 4000, 0, 0, -32768, 32767, 100, -100]), 5);
        assert_eq!(w.len(), 5);
        assert!((w[0].0 - (-1000.0 / 32768.0)).abs() < 1e-6);
        assert!((w[0].1 - (2000.0 / 32768.0)).abs() < 1e-6);
        assert!((w[1].0 - (-3000.0 / 32768.0)).abs() < 1e-6);
        assert!((w[3].0 - (-1.0)).abs() < 1e-6);
        assert!((w[3].1 - (32767.0 / 32768.0)).abs() < 1e-6);
        for (lo, hi) in w {
            assert!(lo <= hi, "a column is upside down: {lo} > {hi}");
            assert!((-1.0..=1.0).contains(&lo) && (-1.0..=1.0).contains(&hi));
        }
    }
}
