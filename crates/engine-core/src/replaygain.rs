//! ReplayGain: read the loudness tags a track carries and turn them into a gain.
//!
//! Tags are written by other tools, in many spellings: `REPLAYGAIN_TRACK_GAIN`
//! as a Vorbis comment (FLAC, Ogg), as an ID3v2 `TXXX` frame (MP3), as an iTunes
//! free-form atom (M4A), and `R128_TRACK_GAIN` for Opus. The engine reads them;
//! it does not measure anything here (that is the loudness scan's job).

/// Which tags to follow. Set by `set_replaygain`.
pub use echovault_protocol::ReplayGainMode as Mode;

/// What a file says about its loudness. Gains are in dB, peaks are linear
/// (1.0 is full scale), both as written by the tagger.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct Tags {
    pub track_gain_db: Option<f32>,
    pub track_peak: Option<f32>,
    pub album_gain_db: Option<f32>,
    pub album_peak: Option<f32>,
}

/// ReplayGain 2 aims at -18 LUFS; Opus's R128 tags aim at -23 LUFS, so they
/// are 5 dB lower than the same loudness expressed in ReplayGain terms.
const R128_TO_REPLAYGAIN_DB: f32 = 5.0;
/// A tag asking for more than this is a broken tag, not a loud track.
const MAX_TAG_GAIN_DB: f32 = 60.0;
/// A stated peak above this (+24 dB over full scale) is a broken tag.
const MAX_PEAK: f32 = 16.0;
/// `preamp_db` is limited to this either way.
pub const MAX_PREAMP_DB: f32 = 15.0;

impl Tags {
    pub fn is_empty(&self) -> bool {
        *self == Tags::default()
    }

    /// Collect the ReplayGain values from a file's raw tags, as (key, value)
    /// pairs. Keys are matched without regard to case and to how the format
    /// prefixes them (`TXXX:`, `com.apple.iTunes:`...). `REPLAYGAIN_*` wins
    /// over `R128_*` when a file has both.
    pub fn from_raw<'a>(pairs: impl IntoIterator<Item = (&'a str, String)>) -> Tags {
        let mut tags = Tags::default();
        let mut r128_track = None;
        let mut r128_album = None;
        for (key, value) in pairs {
            let key = key.to_ascii_lowercase();
            let key = key.rsplit(':').next().unwrap_or(&key);
            match key {
                "replaygain_track_gain" => tags.track_gain_db = parse_gain_db(&value),
                "replaygain_album_gain" => tags.album_gain_db = parse_gain_db(&value),
                "replaygain_track_peak" => tags.track_peak = parse_peak(&value),
                "replaygain_album_peak" => tags.album_peak = parse_peak(&value),
                "r128_track_gain" => r128_track = parse_r128(&value),
                "r128_album_gain" => r128_album = parse_r128(&value),
                _ => {}
            }
        }
        tags.track_gain_db = tags.track_gain_db.or(r128_track);
        tags.album_gain_db = tags.album_gain_db.or(r128_album);
        tags
    }

    /// These tags with the values the app supplied laid over them: any value
    /// given replaces the file's. Values that are not sane (not finite, a gain
    /// beyond ±60 dB, a peak that is not positive) are ignored, as they are
    /// when read from a file.
    pub fn with_overrides(mut self, v: &echovault_protocol::ReplayGainValues) -> Tags {
        let gain = |g: Option<f32>| g.filter(|g| g.is_finite() && g.abs() <= MAX_TAG_GAIN_DB);
        let peak = |p: Option<f32>| p.filter(|p| p.is_finite() && *p > 0.0 && *p <= MAX_PEAK);
        self.track_gain_db = gain(v.track_gain_db).or(self.track_gain_db);
        self.album_gain_db = gain(v.album_gain_db).or(self.album_gain_db);
        self.track_peak = peak(v.track_peak).or(self.track_peak);
        self.album_peak = peak(v.album_peak).or(self.album_peak);
        self
    }

    /// The gain to use for `mode`: (dB, the peak that goes with it). A track
    /// without the wanted tag falls back to the other one, so a half-tagged
    /// library still gets levelled.
    fn chosen(&self, mode: Mode) -> Option<(f32, Option<f32>)> {
        let track = self.track_gain_db.map(|g| (g, self.track_peak));
        let album = self.album_gain_db.map(|g| (g, self.album_peak));
        match mode {
            Mode::Off => None,
            Mode::Track => track.or(album),
            Mode::Album => album.or(track),
        }
    }

    /// Linear gain to multiply the audio by. 1.0 when the mode is off or the file
    /// has no tags (untagged files play unchanged, whatever the preamp).
    ///
    /// The preamp is added to the tagged gain. If the file states its peak and
    /// the gain times the peak would pass full scale, the gain is reduced until
    /// the peak just reaches it: ReplayGain's rule against clipping. (For a
    /// file whose peak is already above full scale, that can reduce a cut too.)
    pub fn linear_gain(&self, mode: Mode, preamp_db: f32) -> f32 {
        let Some((gain_db, peak)) = self.chosen(mode) else {
            return 1.0;
        };
        let preamp = preamp_db.clamp(-MAX_PREAMP_DB, MAX_PREAMP_DB);
        let mut gain = 10f32.powf((gain_db + preamp) / 20.0);
        if let Some(peak) = peak.filter(|&p| p > 0.0) {
            gain = gain.min(1.0 / peak);
        }
        gain
    }
}

/// "-6.54 dB", "+3.2dB", "-6.54", " 1,5 DB": a number with an optional unit.
fn parse_gain_db(text: &str) -> Option<f32> {
    let text = text.trim();
    let text = text
        .strip_suffix("dB")
        .or_else(|| text.strip_suffix("db"))
        .or_else(|| text.strip_suffix("DB"))
        .or_else(|| text.strip_suffix("Db"))
        .unwrap_or(text)
        .trim();
    // Some taggers write a decimal comma.
    let value: f32 = text.replace(',', ".").parse().ok()?;
    (value.is_finite() && value.abs() <= MAX_TAG_GAIN_DB).then_some(value)
}

fn parse_peak(text: &str) -> Option<f32> {
    let value: f32 = text.trim().replace(',', ".").parse().ok()?;
    (value.is_finite() && value > 0.0 && value <= MAX_PEAK).then_some(value)
}

/// Opus `R128_TRACK_GAIN`: an integer, Q7.8 dB, relative to -23 LUFS.
fn parse_r128(text: &str) -> Option<f32> {
    let q78: i32 = text.trim().parse().ok()?;
    let db = q78 as f32 / 256.0 + R128_TO_REPLAYGAIN_DB;
    (db.abs() <= MAX_TAG_GAIN_DB).then_some(db)
}

/// Frames over which a changed gain glides in (10 ms at 48 kHz). A step in
/// gain on a signal is a click.
const RAMP_FRAMES: usize = 480;

/// Multiply interleaved audio by `to`. If the previous chunk of this track was
/// scaled by `from` and that differs, glide from one to the other over the
/// first few milliseconds instead of stepping. `from` is `None` at the start
/// of a track and after a seek, where there is nothing to glide from.
pub fn apply_gain(samples: &mut [f32], channels: usize, from: Option<f32>, to: f32) {
    match from {
        Some(from) if from != to => {
            let ramp = RAMP_FRAMES.min(samples.len() / channels.max(1));
            for (n, frame) in samples.chunks_exact_mut(channels).enumerate() {
                let g = if n < ramp {
                    from + (to - from) * ((n + 1) as f32 / ramp as f32)
                } else {
                    to
                };
                for s in frame {
                    *s *= g;
                }
            }
        }
        _ if to != 1.0 => {
            for s in samples {
                *s *= to;
            }
        }
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tags(pairs: &[(&str, &str)]) -> Tags {
        Tags::from_raw(pairs.iter().map(|(k, v)| (*k, v.to_string())))
    }

    #[test]
    fn gains_are_read_in_the_spellings_taggers_write() {
        for text in [
            "-6.54 dB",
            "-6.54 db",
            "-6.54dB",
            "  -6.54 DB ",
            "-6.54",
            "-6,54 dB",
        ] {
            assert_eq!(parse_gain_db(text), Some(-6.54), "{text:?}");
        }
        assert_eq!(parse_gain_db("+3.2 dB"), Some(3.2));
        assert_eq!(parse_gain_db("0 dB"), Some(0.0));
    }

    #[test]
    fn broken_values_are_ignored() {
        for text in ["", "loud", "dB", "NaN dB", "inf", "-99 dB", "1e30"] {
            assert_eq!(parse_gain_db(text), None, "{text:?}");
        }
        for text in ["", "x", "0", "-0.5", "NaN", "inf", "99", "16.5"] {
            assert_eq!(parse_peak(text), None, "{text:?}");
        }
        assert_eq!(parse_peak("0.988553"), Some(0.988553));
        assert_eq!(parse_peak("1.2"), Some(1.2));
    }

    #[test]
    fn tag_keys_are_matched_whatever_the_prefix_and_case() {
        for key in [
            "REPLAYGAIN_TRACK_GAIN",
            "replaygain_track_gain",
            "TXXX:REPLAYGAIN_TRACK_GAIN",
            "com.apple.iTunes:replaygain_track_gain",
            "----:com.apple.iTunes:REPLAYGAIN_TRACK_GAIN",
        ] {
            assert_eq!(tags(&[(key, "-3 dB")]).track_gain_db, Some(-3.0), "{key}");
        }
        assert!(tags(&[("TITLE", "-3 dB"), ("ARTIST", "x")]).is_empty());
    }

    #[test]
    fn opus_r128_is_converted_to_the_replaygain_reference() {
        // -1536 / 256 = -6 dB re -23 LUFS, which is -1 dB re -18 LUFS.
        assert_eq!(
            tags(&[("R128_TRACK_GAIN", "-1536")]).track_gain_db,
            Some(-1.0)
        );
        assert_eq!(tags(&[("R128_ALBUM_GAIN", "256")]).album_gain_db, Some(6.0));
        // ReplayGain tags win when both are there.
        let both = tags(&[
            ("R128_TRACK_GAIN", "-1536"),
            ("REPLAYGAIN_TRACK_GAIN", "-9 dB"),
        ]);
        assert_eq!(both.track_gain_db, Some(-9.0));
    }

    #[test]
    fn modes_pick_their_tag_and_fall_back_to_the_other() {
        let all = Tags {
            track_gain_db: Some(-6.0),
            album_gain_db: Some(-3.0),
            ..Tags::default()
        };
        let db = |t: &Tags, m| 20.0 * t.linear_gain(m, 0.0).log10();
        assert!((db(&all, Mode::Track) + 6.0).abs() < 1e-4);
        assert!((db(&all, Mode::Album) + 3.0).abs() < 1e-4);
        assert_eq!(all.linear_gain(Mode::Off, 0.0), 1.0);

        let track_only = Tags {
            track_gain_db: Some(-6.0),
            ..Tags::default()
        };
        assert!(
            (db(&track_only, Mode::Album) + 6.0).abs() < 1e-4,
            "album falls back to track"
        );
        let album_only = Tags {
            album_gain_db: Some(-3.0),
            ..Tags::default()
        };
        assert!(
            (db(&album_only, Mode::Track) + 3.0).abs() < 1e-4,
            "track falls back to album"
        );
    }

    #[test]
    fn untagged_files_play_unchanged_whatever_the_preamp() {
        assert_eq!(Tags::default().linear_gain(Mode::Track, 6.0), 1.0);
    }

    #[test]
    fn the_preamp_adds_to_the_tagged_gain_and_is_limited() {
        let t = Tags {
            track_gain_db: Some(-6.0),
            ..Tags::default()
        };
        let db = |p| 20.0 * t.linear_gain(Mode::Track, p).log10();
        assert!((db(3.0) + 3.0).abs() < 1e-4);
        assert!((db(-2.0) + 8.0).abs() < 1e-4);
        assert!((db(100.0) - (-6.0 + MAX_PREAMP_DB)).abs() < 1e-4);
    }

    #[test]
    fn a_stated_peak_stops_the_gain_short_of_clipping() {
        // +12 dB on a track that peaks at 0.5 would reach 1.99: stop at 2.0x.
        let t = Tags {
            track_gain_db: Some(12.0),
            track_peak: Some(0.5),
            ..Tags::default()
        };
        assert!((t.linear_gain(Mode::Track, 0.0) - 2.0).abs() < 1e-6);
        // The preamp cannot push it past either.
        assert!((t.linear_gain(Mode::Track, 6.0) - 2.0).abs() < 1e-6);
        // A cut is never touched by the peak.
        let quiet = Tags {
            track_gain_db: Some(-6.0),
            track_peak: Some(0.5),
            ..Tags::default()
        };
        assert!((20.0 * quiet.linear_gain(Mode::Track, 0.0).log10() + 6.0).abs() < 1e-4);
        // Without a peak, the gain is applied as tagged.
        let no_peak = Tags {
            track_gain_db: Some(12.0),
            ..Tags::default()
        };
        assert!((20.0 * no_peak.linear_gain(Mode::Track, 0.0).log10() - 12.0).abs() < 1e-4);
    }

    #[test]
    fn apply_gain_scales_and_glides_a_change() {
        let mut flat = vec![0.5f32; 2000];
        apply_gain(&mut flat, 2, None, 0.5);
        assert!(
            flat.iter().all(|&s| s == 0.25),
            "from nothing: straight to the gain"
        );

        let mut unchanged = vec![0.5f32; 100];
        apply_gain(&mut unchanged, 2, Some(1.0), 1.0);
        assert!(unchanged.iter().all(|&s| s == 0.5), "gain 1.0 is a no-op");

        // A change from 1.0 to 0.5 glides over the first 480 frames, in step on
        // both channels, and then holds.
        let channels = 2;
        let mut ramp = vec![1.0f32; channels * 1000];
        apply_gain(&mut ramp, channels, Some(1.0), 0.5);
        assert!(
            ramp[0] > 0.99 && ramp[0] < 1.0,
            "starts next to the old gain: {}",
            ramp[0]
        );
        assert!(
            ramp.windows(2).step_by(2).all(|w| w[1] <= w[0] + 1e-7),
            "monotone"
        );
        assert_eq!(ramp[2 * 479], 0.5);
        assert!(ramp[2 * 480..].iter().all(|&s| s == 0.5));
        assert!(
            ramp.chunks_exact(channels).all(|f| f[0] == f[1]),
            "channels glide together"
        );
        let biggest_step = ramp
            .chunks_exact(channels)
            .map(|f| f[0])
            .collect::<Vec<_>>()
            .windows(2)
            .map(|w| (w[0] - w[1]).abs())
            .fold(0.0, f32::max);
        assert!(biggest_step < 0.002, "step {biggest_step}");
    }
}
