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

#[cfg(test)]
mod tests {
    use super::*;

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
