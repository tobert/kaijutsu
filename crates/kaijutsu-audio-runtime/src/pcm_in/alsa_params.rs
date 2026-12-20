//! What audiod asks of an ALSA capture PCM, decided from plain numbers.
//!
//! The choices take what the device offers (formats, a channel range, a rate
//! range) as values rather than live `HwParams`, so they are tested without a
//! device. The caller applies the result, reads the parameters back, and
//! passes the software parameters it reads back to `verify_sw_params`.

use alsa::pcm::{Format, Frames, TstampType};

/// The most channels audiod takes from a device that has no stereo or mono mode.
pub(crate) const MAX_CAPTURE_CHANNELS: u32 = 8;
/// A period is this fraction of a second: rate / 200 frames, 5 ms.
const PERIODS_PER_SECOND: u32 = 200;
/// The hardware buffer is this many periods: 200 ms. Capture latency is the
/// period, not the buffer, so the rest is slack for a late reader.
pub(crate) const BUFFER_PERIODS: i64 = 40;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct CaptureParams {
    pub format: Format,
    pub channels: u32,
    /// The device's native rate, requested without resampling.
    pub rate: u32,
    /// Requested period and buffer, in frames. The device may adjust them;
    /// the caller reads them back.
    pub period: Frames,
    pub buffer: Frames,
}

/// Pick the capture parameters from what the device offers: `formats` it
/// accepts, its inclusive `channels` and `rates` ranges, and the `native_rate`
/// audiod wants. The format is f32, else i16 (the plug layer converts from
/// anything else). Channels are 2, else 1, else the fewest the device has, up
/// to `MAX_CAPTURE_CHANNELS`. The rate must be the native one: a device
/// that cannot run at it is an error, never a resample.
pub(crate) fn choose_capture_params(
    formats: &[Format],
    channels: (u32, u32),
    rates: (u32, u32),
    native_rate: u32,
) -> Result<CaptureParams, String> {
    if native_rate == 0 {
        return Err("capture rate is 0 Hz: no native rate is known for this device".into());
    }
    if native_rate < rates.0 || native_rate > rates.1 {
        return Err(format!(
            "device cannot capture at its native {native_rate} Hz (offers {}-{} Hz); audiod will not resample",
            rates.0, rates.1
        ));
    }
    let format = [Format::float(), Format::s16()]
        .into_iter()
        .find(|wanted| formats.contains(wanted))
        .ok_or_else(|| format!("device offers neither f32 nor i16 capture (offers {formats:?})"))?;
    let (low, high) = channels;
    let channels = if low <= 2 && 2 <= high {
        2
    } else if low <= 1 && 1 <= high {
        1
    } else if (1..=MAX_CAPTURE_CHANNELS).contains(&low) && low <= high {
        low
    } else {
        return Err(format!(
            "device offers {low}-{high} capture channels; audiod takes at most {MAX_CAPTURE_CHANNELS}"
        ));
    };
    let period = Frames::from(native_rate / PERIODS_PER_SECOND);
    Ok(CaptureParams { format, channels, rate: native_rate, period, buffer: period * BUFFER_PERIODS })
}

/// The period and buffer of a playback stream already open on the card, read
/// from `/proc/asound/card<N>/pcm<D>p/sub0/hw_params`. `None` when the text
/// says "closed" or has no geometry.
pub(crate) fn parse_playback_geometry(hw_params: &str) -> Option<(Frames, Frames)> {
    let field = |key: &str| {
        hw_params.lines().find_map(|line| line.strip_prefix(key)?.trim().parse::<Frames>().ok()).filter(|v| *v > 0)
    };
    Some((field("period_size:")?, field("buffer_size:")?))
}

/// Capture next to a running playback stream takes the playback's period and
/// buffer. Live evidence: cpal's capture (period 241, buffer 482) coexists
/// with running playback on the bluebox, while a 240/9600 request wedged the
/// device until it was power-cycled.
pub(crate) fn match_running_playback(chosen: CaptureParams, playback: Option<(Frames, Frames)>) -> CaptureParams {
    match playback {
        Some((period, buffer)) => CaptureParams { period, buffer, ..chosen },
        None => chosen,
    }
}

/// Check the software parameters read back after setting them: capture
/// timestamps must be on and on CLOCK_MONOTONIC, the clock `observe` and the
/// store assume. Anything else would stamp blocks on a clock they are not
/// compared against.
pub(crate) fn verify_sw_params(tstamp_mode: bool, tstamp_type: TstampType) -> Result<(), String> {
    if !tstamp_mode {
        return Err("capture timestamps are disabled after enabling them; the PCM cannot stamp blocks".into());
    }
    if tstamp_type != TstampType::Monotonic {
        return Err(format!(
            "capture timestamp type reads back {tstamp_type:?}, not Monotonic; blocks would be stamped on a clock the store does not use"
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const ALL: [Format; 3] = [Format::S32LE, Format::s16(), Format::float()];

    #[test]
    fn f32_is_preferred_then_i16() {
        let chosen = choose_capture_params(&ALL, (1, 2), (8_000, 96_000), 48_000).unwrap();
        assert_eq!(chosen.format, Format::float());
        let chosen = choose_capture_params(&[Format::S32LE, Format::s16()], (1, 2), (8_000, 96_000), 48_000).unwrap();
        assert_eq!(chosen.format, Format::s16());
        let error = choose_capture_params(&[Format::S32LE], (1, 2), (8_000, 96_000), 48_000).unwrap_err();
        assert!(error.contains("f32") && error.contains("i16"), "{error}");
    }

    #[test]
    fn channels_are_two_then_one_then_the_fewest() {
        let channels = |range| choose_capture_params(&ALL, range, (48_000, 48_000), 48_000).map(|p| p.channels);
        assert_eq!(channels((1, 8)), Ok(2));
        assert_eq!(channels((2, 2)), Ok(2));
        assert_eq!(channels((1, 1)), Ok(1));
        assert_eq!(channels((4, 8)), Ok(4));
        assert_eq!(channels((8, 8)), Ok(8));
        assert!(channels((9, 32)).unwrap_err().contains("8"), "more than the most audiod takes");
        assert!(channels((0, 0)).is_err());
    }

    #[test]
    fn the_rate_is_the_native_one_or_an_error() {
        let chosen = choose_capture_params(&ALL, (2, 2), (44_100, 44_100), 44_100).unwrap();
        assert_eq!(chosen.rate, 44_100);
        let error = choose_capture_params(&ALL, (2, 2), (44_100, 44_100), 48_000).unwrap_err();
        assert!(error.contains("48000") && error.contains("resample"), "{error}");
        assert!(choose_capture_params(&ALL, (2, 2), (8_000, 96_000), 0).is_err());
    }

    #[test]
    fn a_period_is_five_milliseconds_and_the_buffer_forty_periods() {
        let at = |rate| choose_capture_params(&ALL, (2, 2), (8_000, 192_000), rate).unwrap();
        assert_eq!((at(48_000).period, at(48_000).buffer), (240, 9_600));
        assert_eq!((at(44_100).period, at(44_100).buffer), (220, 8_800));
        assert_eq!((at(96_000).period, at(96_000).buffer), (480, 19_200));
    }

    const PLAYBACK_OPEN: &str = "access: MMAP_INTERLEAVED\nformat: S32_LE\nsubformat: STD\nchannels: 2\nrate: 48000 (48000/1)\nperiod_size: 241\nbuffer_size: 482\n";

    #[test]
    fn a_running_playbacks_geometry_is_read_from_proc() {
        assert_eq!(parse_playback_geometry(PLAYBACK_OPEN), Some((241, 482)));
        assert_eq!(parse_playback_geometry("closed\n"), None);
        assert_eq!(parse_playback_geometry(""), None);
        assert_eq!(parse_playback_geometry("period_size: 241\n"), None, "both or neither");
    }

    #[test]
    fn capture_beside_running_playback_takes_its_period_and_buffer() {
        let chosen = choose_capture_params(&ALL, (2, 2), (8_000, 96_000), 48_000).unwrap();
        let beside = match_running_playback(chosen, Some((241, 482)));
        assert_eq!((beside.period, beside.buffer), (241, 482));
        assert_eq!((beside.format, beside.channels, beside.rate), (chosen.format, chosen.channels, chosen.rate));
        assert_eq!(match_running_playback(chosen, None), chosen, "alone, the requested geometry stands");
    }

    #[test]
    fn timestamps_must_be_enabled_and_monotonic() {
        assert_eq!(verify_sw_params(true, TstampType::Monotonic), Ok(()));
        let off = verify_sw_params(false, TstampType::Monotonic).unwrap_err();
        assert!(off.contains("disabled"), "{off}");
        let raw = verify_sw_params(true, TstampType::MonotonicRaw).unwrap_err();
        assert!(raw.contains("MonotonicRaw") && raw.contains("Monotonic"), "{raw}");
        let wall = verify_sw_params(true, TstampType::Gettimeofday).unwrap_err();
        assert!(wall.contains("Gettimeofday"), "{wall}");
        assert!(verify_sw_params(false, TstampType::Gettimeofday).is_err());
    }
}
