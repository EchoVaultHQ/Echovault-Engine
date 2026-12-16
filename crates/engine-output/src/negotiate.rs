//! Choosing the format to open a device with when it cannot take the file's
//! format as is. Pure logic, shared by the cpal sink and the null sink's
//! "restricted device" mode, so it is tested without hardware.

use crate::StreamFormat;

/// One block of formats a device accepts: a channel count over a rate range.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FormatRange {
    pub channels: u16,
    pub min_rate: u32,
    pub max_rate: u32,
}

impl FormatRange {
    pub fn contains_rate(&self, rate: u32) -> bool {
        (self.min_rate..=self.max_rate).contains(&rate)
    }
}

/// Pick the range (by index) and format to open for `wanted`.
///
/// Rate first, because changing it costs a resampler: keep the file's rate if
/// any range has it, else the device's default rate, else the nearest rate on
/// offer. Then channels: the file's count, else stereo, else the nearest.
///
/// When several ranges fit equally, the earliest wins, so callers list their
/// preferred sample formats first.
pub fn choose(
    wanted: StreamFormat,
    device_default: Option<StreamFormat>,
    ranges: &[FormatRange],
) -> Option<(usize, StreamFormat)> {
    if ranges.is_empty() {
        return None;
    }

    let rate = if ranges.iter().any(|r| r.contains_rate(wanted.sample_rate)) {
        wanted.sample_rate
    } else if let Some(d) =
        device_default.filter(|d| ranges.iter().any(|r| r.contains_rate(d.sample_rate)))
    {
        d.sample_rate
    } else {
        // Nearest rate any range can do.
        ranges
            .iter()
            .map(|r| wanted.sample_rate.clamp(r.min_rate, r.max_rate))
            .min_by_key(|candidate| candidate.abs_diff(wanted.sample_rate))?
    };

    let at_rate = || {
        ranges
            .iter()
            .enumerate()
            .filter(move |(_, r)| r.contains_rate(rate))
    };

    let pick = |channels: u16| at_rate().find(|(_, r)| r.channels == channels);
    let (index, range) = pick(wanted.channels).or_else(|| pick(2)).or_else(|| {
        // Nearest channel count, preferring more (never lose channels needlessly).
        at_rate().min_by_key(|(_, r)| {
            (
                r.channels.abs_diff(wanted.channels),
                std::cmp::Reverse(r.channels),
            )
        })
    })?;

    Some((
        index,
        StreamFormat {
            sample_rate: rate,
            channels: range.channels,
        },
    ))
}

/// The ALSA PCM name to open exclusively for a cpal device id, or `None` when
/// the id is not a direct hardware device. Only `hw:` talks to the card with
/// no mixing or conversion; `default`, `pipewire`, `pulse`, `plughw:`, `front:`
/// and the rest go through a plugin, so they are shared mode only.
pub fn alsa_hw_name(device_id: &str) -> Option<&str> {
    let name = device_id.strip_prefix("alsa:").unwrap_or(device_id);
    name.starts_with("hw:").then_some(name)
}

/// One format an exclusive-mode device accepts. `bits` is the bit depth of
/// the samples (16, 24 or 32 integer); how it is packed is the sink's concern.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ExclusiveFormat {
    pub sample_rate: u32,
    pub channels: u16,
    pub bits: u16,
}

/// Pick the format to open an exclusive device with. Nothing resamples in the
/// device, so everything that differs from the file costs a conversion; the
/// order of preference follows what is audible.
///
/// 1. Rate: the file's own. Else the lowest offered multiple of it (44.1 kHz
///    on a device that only does 88.2: a clean 2x), else the lowest rate above
///    the file's, else the highest below.
/// 2. Channels: the file's, else stereo, else the nearest (more preferred).
/// 3. Depth: the smallest on offer that holds the file's (`wanted_bits`),
///    else the deepest on offer. When the depth is unknown, 24.
pub fn choose_exclusive(
    wanted: StreamFormat,
    wanted_bits: Option<u16>,
    offered: &[ExclusiveFormat],
) -> Option<ExclusiveFormat> {
    if offered.is_empty() {
        return None;
    }
    let mut rates: Vec<u32> = offered.iter().map(|f| f.sample_rate).collect();
    rates.sort_unstable();
    rates.dedup();
    let rate = if rates.contains(&wanted.sample_rate) {
        wanted.sample_rate
    } else if let Some(&r) = rates
        .iter()
        .find(|&&r| r > wanted.sample_rate && r % wanted.sample_rate == 0)
    {
        r
    } else if let Some(&r) = rates.iter().find(|&&r| r > wanted.sample_rate) {
        r
    } else {
        *rates.last()?
    };

    let at_rate: Vec<&ExclusiveFormat> = offered.iter().filter(|f| f.sample_rate == rate).collect();
    let has = |c: u16| at_rate.iter().any(|f| f.channels == c);
    let channels = if has(wanted.channels) {
        wanted.channels
    } else if has(2) {
        2
    } else {
        at_rate
            .iter()
            .map(|f| f.channels)
            .min_by_key(|&c| (c.abs_diff(wanted.channels), std::cmp::Reverse(c)))?
    };

    let mut depths: Vec<u16> = at_rate
        .iter()
        .filter(|f| f.channels == channels)
        .map(|f| f.bits)
        .collect();
    depths.sort_unstable();
    let want = wanted_bits.unwrap_or(24);
    let bits = depths
        .iter()
        .find(|&&b| b >= want)
        .or_else(|| depths.last())
        .copied()?;
    Some(ExclusiveFormat {
        sample_rate: rate,
        channels,
        bits,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ex(sample_rate: u32, channels: u16, bits: u16) -> ExclusiveFormat {
        ExclusiveFormat {
            sample_rate,
            channels,
            bits,
        }
    }

    /// A typical USB DAC: every common rate, stereo, 16/24/32.
    fn dac() -> Vec<ExclusiveFormat> {
        let mut v = Vec::new();
        for rate in [44_100, 48_000, 88_200, 96_000, 176_400, 192_000] {
            for bits in [16, 24, 32] {
                v.push(ex(rate, 2, bits));
            }
        }
        v
    }

    #[test]
    fn only_direct_hardware_names_can_be_opened_exclusively() {
        assert_eq!(
            alsa_hw_name("alsa:hw:CARD=PCH,DEV=0"),
            Some("hw:CARD=PCH,DEV=0")
        );
        assert_eq!(alsa_hw_name("hw:0,0"), Some("hw:0,0"));
        for shared_only in [
            "alsa:default",
            "alsa:pipewire",
            "alsa:pulse",
            "alsa:plughw:CARD=PCH,DEV=0",
            "alsa:front:CARD=PCH,DEV=0",
            "alsa:sysdefault:CARD=PCH",
            "wasapi:{0.0.0.00000000}.{abc}",
        ] {
            assert_eq!(alsa_hw_name(shared_only), None, "{shared_only}");
        }
    }

    #[test]
    fn exclusive_keeps_the_files_rate_and_depth_when_the_device_has_them() {
        let f = |r, c| StreamFormat {
            sample_rate: r,
            channels: c,
        };
        assert_eq!(
            choose_exclusive(f(96_000, 2), Some(24), &dac()),
            Some(ex(96_000, 2, 24))
        );
        assert_eq!(
            choose_exclusive(f(44_100, 2), Some(16), &dac()),
            Some(ex(44_100, 2, 16))
        );
    }

    #[test]
    fn exclusive_depth_rounds_up_never_down() {
        let f = StreamFormat {
            sample_rate: 48_000,
            channels: 2,
        };
        // A 20-bit file on a 16/24 device takes 24, not 16.
        let offered = [ex(48_000, 2, 16), ex(48_000, 2, 24)];
        assert_eq!(
            choose_exclusive(f, Some(20), &offered),
            Some(ex(48_000, 2, 24))
        );
        // A 24-bit file on a 16-bit-only device takes the deepest there is.
        assert_eq!(
            choose_exclusive(f, Some(24), &[ex(48_000, 2, 16)]),
            Some(ex(48_000, 2, 16))
        );
        // A 16-bit file prefers 16 over a deeper container.
        assert_eq!(
            choose_exclusive(f, Some(16), &offered),
            Some(ex(48_000, 2, 16))
        );
        // Unknown depth (lossy, float) is treated as 24.
        assert_eq!(choose_exclusive(f, None, &offered), Some(ex(48_000, 2, 24)));
    }

    #[test]
    fn exclusive_prefers_a_clean_multiple_when_the_rate_is_missing() {
        let f = StreamFormat {
            sample_rate: 44_100,
            channels: 2,
        };
        // 48k is nearer, but 88.2k is an exact 2x of 44.1k.
        let offered = [ex(48_000, 2, 24), ex(88_200, 2, 24), ex(96_000, 2, 24)];
        assert_eq!(
            choose_exclusive(f, Some(24), &offered),
            Some(ex(88_200, 2, 24))
        );
        // No multiple: the lowest rate above.
        let offered = [ex(48_000, 2, 24), ex(96_000, 2, 24)];
        assert_eq!(
            choose_exclusive(f, Some(24), &offered),
            Some(ex(48_000, 2, 24))
        );
        // Nothing above: the highest below.
        let hi = StreamFormat {
            sample_rate: 192_000,
            channels: 2,
        };
        assert_eq!(
            choose_exclusive(hi, Some(24), &[ex(44_100, 2, 24), ex(96_000, 2, 24)]),
            Some(ex(96_000, 2, 24))
        );
    }

    #[test]
    fn exclusive_channels_fall_back_to_stereo_then_nearest() {
        let f = StreamFormat {
            sample_rate: 48_000,
            channels: 6,
        };
        assert_eq!(
            choose_exclusive(f, Some(24), &dac()),
            Some(ex(48_000, 2, 24))
        );
        let offered = [ex(48_000, 1, 24), ex(48_000, 8, 24)];
        assert_eq!(
            choose_exclusive(f, Some(24), &offered),
            Some(ex(48_000, 8, 24))
        );
        // The depth is picked among the formats with the chosen channel count.
        let offered = [ex(48_000, 2, 16), ex(48_000, 6, 32)];
        assert_eq!(
            choose_exclusive(f, Some(16), &offered),
            Some(ex(48_000, 6, 32))
        );
    }

    #[test]
    fn exclusive_with_nothing_on_offer_is_none() {
        let f = StreamFormat {
            sample_rate: 48_000,
            channels: 2,
        };
        assert_eq!(choose_exclusive(f, Some(24), &[]), None);
    }

    fn fmt(sample_rate: u32, channels: u16) -> StreamFormat {
        StreamFormat {
            sample_rate,
            channels,
        }
    }

    fn range(channels: u16, min_rate: u32, max_rate: u32) -> FormatRange {
        FormatRange {
            channels,
            min_rate,
            max_rate,
        }
    }

    #[test]
    fn an_exact_match_is_kept() {
        let ranges = [range(2, 8000, 192_000), range(1, 8000, 48_000)];
        assert_eq!(
            choose(fmt(44_100, 1), None, &ranges),
            Some((1, fmt(44_100, 1)))
        );
    }

    #[test]
    fn mono_on_a_stereo_only_device_opens_stereo_at_the_same_rate() {
        let ranges = [range(2, 8000, 192_000)];
        assert_eq!(
            choose(fmt(44_100, 1), None, &ranges),
            Some((0, fmt(44_100, 2)))
        );
    }

    #[test]
    fn surround_on_a_stereo_device_opens_stereo() {
        let ranges = [range(2, 44_100, 96_000)];
        assert_eq!(
            choose(fmt(48_000, 6), None, &ranges),
            Some((0, fmt(48_000, 2)))
        );
    }

    #[test]
    fn an_unsupported_rate_falls_back_to_the_device_default() {
        let ranges = [range(2, 48_000, 48_000)];
        assert_eq!(
            choose(fmt(96_000, 2), Some(fmt(48_000, 2)), &ranges),
            Some((0, fmt(48_000, 2)))
        );
    }

    #[test]
    fn without_a_default_the_nearest_rate_is_used() {
        let ranges = [range(2, 44_100, 44_100), range(2, 48_000, 48_000)];
        assert_eq!(
            choose(fmt(96_000, 2), None, &ranges),
            Some((1, fmt(48_000, 2)))
        );
        assert_eq!(
            choose(fmt(22_050, 2), None, &ranges),
            Some((0, fmt(44_100, 2)))
        );
    }

    #[test]
    fn the_file_rate_beats_the_device_default() {
        let ranges = [range(2, 44_100, 48_000)];
        assert_eq!(
            choose(fmt(44_100, 2), Some(fmt(48_000, 2)), &ranges),
            Some((0, fmt(44_100, 2)))
        );
    }

    #[test]
    fn with_no_stereo_the_nearest_channel_count_wins_preferring_more() {
        let ranges = [range(1, 8000, 96_000), range(4, 8000, 96_000)];
        // 3 wanted: 4 and 1 are... 4 is nearer (diff 1 vs 2).
        assert_eq!(
            choose(fmt(48_000, 3), None, &ranges),
            Some((1, fmt(48_000, 4)))
        );
        // 6 wanted, only 1 and 8 on offer: 8 (diff 2) beats 1 (diff 5).
        let ranges = [range(1, 8000, 96_000), range(8, 8000, 96_000)];
        assert_eq!(
            choose(fmt(48_000, 6), None, &ranges),
            Some((1, fmt(48_000, 8)))
        );
    }

    #[test]
    fn earlier_ranges_win_ties_so_callers_can_rank_sample_formats() {
        let ranges = [range(2, 8000, 96_000), range(2, 8000, 96_000)];
        assert_eq!(choose(fmt(48_000, 2), None, &ranges).unwrap().0, 0);
    }

    #[test]
    fn a_device_with_nothing_to_offer_gives_none() {
        assert_eq!(choose(fmt(48_000, 2), None, &[]), None);
    }
}
