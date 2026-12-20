//! The real ALSA capture PCM: open, configure, and the `CapturePcm` calls the
//! reader makes on it.
//!
//! Opening happens on the owner thread, where a stall is covered by the open
//! timeout. Every parameter audiod depends on is read back after it is set and
//! a mismatch fails the open: a wrong rate, format or channel count would
//! mislabel every block, and a timestamp clock other than MONOTONIC would stamp
//! blocks on a clock the store does not use. Nothing here opens a fallback.

use alsa::pcm::{Access, AudioTstampType, Format, Frames, HwParams, Status, TstampType};
use alsa::{Direction, ValueOr, PCM};
use kaijutsu_audio::{PcmFormat, PcmSampleFormat};

use super::alsa_params::{choose_capture_params, match_running_playback, classify_playback, playback_proc_path, PlaybackState, verify_sw_params};
use super::alsa_status::{state_from_raw, MonotonicNs, StatusSnapshot};
use super::capture::OpenedCapture;
use super::reader::{CapturePcm, Errno};

/// Fewer periods than this in the hardware buffer leaves the reader little
/// slack; worth a warning, not a failure.
const MIN_BUFFER_PERIODS: Frames = 8;

pub(crate) struct AlsaPcm {
    pcm: PCM,
}

fn errno(error: alsa::Error) -> Errno {
    Errno(error.errno())
}

impl CapturePcm for AlsaPcm {
    fn wait(&mut self, timeout_ms: i32) -> Result<bool, Errno> {
        self.pcm.wait(Some(timeout_ms.max(0) as u32)).map_err(errno)
    }

    fn status(&mut self) -> Result<StatusSnapshot, Errno> {
        let status = self.pcm.status().map_err(errno)?;
        // alsa-rs `get_state` unwraps on a state it does not know, which
        // would panic the RT thread. Read the kernel's integer and map it.
        // `Status` is a single-field wrapper over alsa-lib's status buffer,
        // so its address is the `snd_pcm_status_t`; debug builds (the
        // hardware tests) check that against `get_avail`.
        let raw = unsafe { alsa_sys::snd_pcm_status_get_state(&status as *const Status as *const alsa_sys::snd_pcm_status_t) };
        debug_assert_eq!(
            unsafe { alsa_sys::snd_pcm_status_get_avail(&status as *const Status as *const alsa_sys::snd_pcm_status_t) } as i64,
            status.get_avail()
        );
        let state = state_from_raw(raw as i32).ok_or(Errno::EBADFD)?;
        let stamp = |ts| MonotonicNs::from_timespec(ts).unwrap_or(MonotonicNs::ZERO);
        Ok(StatusSnapshot {
            state,
            htstamp: stamp(status.get_htstamp()),
            trigger: stamp(status.get_trigger_htstamp()),
            avail: status.get_avail(),
            delay: status.get_delay(),
        })
    }

    /// Frames, not bytes: `readi` counts frames.
    fn read(&mut self, buf: &mut [u8]) -> Result<usize, Errno> {
        self.pcm.io_bytes().readi(buf).map_err(errno)
    }

    fn prepare(&mut self) -> Result<(), Errno> {
        self.pcm.prepare().map_err(errno)
    }

    fn start(&mut self) -> Result<(), Errno> {
        self.pcm.start().map_err(errno)
    }

    fn resume(&mut self) -> Result<(), Errno> {
        self.pcm.resume().map_err(errno)
    }
}

impl AlsaPcm {
    /// Everything the driver kept, for hardware-test output.
    #[cfg(test)]
    pub(crate) fn dump(&self) -> String {
        let hw = self.pcm.hw_params_current().map(|hw| {
            format!(
                "access={:?} format={:?} channels={:?} rate={:?} period={:?} buffer={:?} periods={:?}",
                hw.get_access(), hw.get_format(), hw.get_channels(), hw.get_rate(),
                hw.get_period_size(), hw.get_buffer_size(), hw.get_periods()
            )
        });
        let sw = self.pcm.sw_params_current().map(|sw| {
            format!(
                "avail_min={:?} start={:?} stop={:?} boundary={:?} tstamp_mode={:?} tstamp_type={:?}",
                sw.get_avail_min(), sw.get_start_threshold(), sw.get_stop_threshold(), sw.get_boundary(),
                sw.get_tstamp_mode(), sw.get_tstamp_type()
            )
        });
        format!("hw: {hw:?}\nsw: {sw:?}\nstate: {}", self.pcm.state_raw())
    }

    /// The timestamp mode and type the driver kept, for hardware tests.
    #[cfg(test)]
    pub(crate) fn tstamp(&self) -> Result<(bool, TstampType), String> {
        let sw = self.pcm.sw_params_current().map_err(|error| error.to_string())?;
        Ok((sw.get_tstamp_mode().map_err(|e| e.to_string())?, sw.get_tstamp_type().map_err(|e| e.to_string())?))
    }
}

/// The geometry of a playback stream already open beside the capture `name`,
/// from /proc (read-only: a read opens nothing). `Ok(None)` means playback is
/// closed or the device has none. A playback file that is present but is not
/// "closed" and cannot be parsed, or cannot be read, is an error: playback
/// may be running, and capture opened beside it with the wrong geometry
/// wedged the bluebox until it was power-cycled.
fn running_playback_geometry(name: &str) -> Result<Option<(Frames, Frames)>, String> {
    let resolve = |id: &str| {
        let target = std::fs::read_link(format!("/proc/asound/{id}")).ok()?;
        target.to_str()?.strip_prefix("card")?.parse::<u32>().ok()
    };
    let path = playback_proc_path(name, resolve).map_err(|error| format!("music input '{name}': {error}"))?;
    match std::fs::read_to_string(&path) {
        Ok(text) => match classify_playback(&text) {
            PlaybackState::Closed => Ok(None),
            PlaybackState::Open(period, buffer) => Ok(Some((period, buffer))),
            PlaybackState::Unparseable => {
                tracing::warn!(device = name, path, text, "playback is not closed and its geometry is unreadable; not opening capture beside it");
                Err(format!("music input '{name}': playback is open but {path} cannot be parsed; refusing to open capture beside it"))
            }
        },
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(format!("music input '{name}': cannot read {path}: {error}; refusing to open capture beside possible playback")),
    }
}

/// Open `name` for capture at its `native_rate` and configure it. The stream
/// is prepared, not started: the reader starts it.
pub(crate) fn open_capture(name: &str, native_rate: u32) -> Result<OpenedCapture<AlsaPcm>, String> {
    // Before the device is touched: playback beside capture decides the geometry.
    let playback = running_playback_geometry(name)?;
    // Non-blocking: a busy device fails at once with EBUSY.
    let pcm = PCM::new(name, Direction::Capture, true)
        .map_err(|error| format!("cannot open '{name}' for capture: {error}"))?;
    let (format, buffer) = configure(&pcm, name, native_rate, playback)?;
    pcm.prepare().map_err(|error| format!("cannot prepare '{name}' for capture: {error}"))?;
    // `configure` fails the open unless verify_sw_params passed on the read-back.
    Ok(OpenedCapture { pcm: AlsaPcm { pcm }, format, buffer, stamp_verified: true })
}

fn configure(pcm: &PCM, name: &str, native_rate: u32, playback: Option<(Frames, Frames)>) -> Result<(PcmFormat, Frames), String> {
    let fail = |what: &str| {
        let name = name.to_string();
        let what = what.to_string();
        move |error: alsa::Error| format!("music input '{name}': {what}: {error}")
    };
    let chosen = {
        let hw = HwParams::any(pcm).map_err(fail("cannot read the hardware parameters"))?;
        hw.set_access(Access::RWInterleaved).map_err(fail("no interleaved read access"))?;
        // Never the rate: a device that cannot run at its native rate is an
        // error, not a resample.
        hw.set_rate_resample(false).map_err(fail("cannot disable rate resampling"))?;
        let formats: Vec<Format> =
            [Format::float(), Format::s16()].into_iter().filter(|format| hw.test_format(*format).is_ok()).collect();
        let channels = (
            hw.get_channels_min().map_err(fail("cannot read the channel range"))?,
            hw.get_channels_max().map_err(fail("cannot read the channel range"))?,
        );
        let rates = (
            hw.get_rate_min().map_err(fail("cannot read the rate range"))?,
            hw.get_rate_max().map_err(fail("cannot read the rate range"))?,
        );
        let chosen = choose_capture_params(&formats, channels, rates, native_rate)
            .map_err(|error| format!("music input '{name}': {error}"))?;
        let chosen = match_running_playback(chosen, playback);
        if let Some((period, buffer)) = playback {
            tracing::info!(device = name, period, buffer, "playback is open on this card; capture takes its period and buffer");
        }
        hw.set_format(chosen.format).map_err(fail("cannot set the sample format"))?;
        hw.set_channels(chosen.channels).map_err(fail("cannot set the channel count"))?;
        hw.set_rate(chosen.rate, ValueOr::Nearest).map_err(fail("cannot set the rate"))?;
        hw.set_period_size_near(chosen.period, ValueOr::Nearest).map_err(fail("cannot set the period size"))?;
        hw.set_buffer_size_near(chosen.buffer).map_err(fail("cannot set the buffer size"))?;
        pcm.hw_params(&hw).map_err(fail("cannot apply the hardware parameters"))?;
        chosen
    };
    let (period, buffer) = {
        let hw = pcm.hw_params_current().map_err(fail("cannot read back the hardware parameters"))?;
        let rate = hw.get_rate().map_err(fail("cannot read back the rate"))?;
        if rate != native_rate {
            return Err(format!(
                "music input '{name}': the device runs at {rate} Hz, not its native {native_rate} Hz; audiod will not resample"
            ));
        }
        let format = hw.get_format().map_err(fail("cannot read back the sample format"))?;
        let channels = hw.get_channels().map_err(fail("cannot read back the channel count"))?;
        if format != chosen.format || channels != chosen.channels {
            return Err(format!(
                "music input '{name}': the device runs {channels} channels of {format:?}, not the {} of {:?} asked for",
                chosen.channels, chosen.format
            ));
        }
        let period = hw.get_period_size().map_err(fail("cannot read back the period size"))?;
        let buffer = hw.get_buffer_size().map_err(fail("cannot read back the buffer size"))?;
        // Evidence for a later choice of timestamp source; not used yet.
        let supported: Vec<AudioTstampType> =
            AudioTstampType::all().iter().copied().filter(|kind| hw.supports_audio_ts_type(*kind)).collect();
        tracing::info!(device = name, period, buffer, audio_ts_types = ?supported, "music input hardware parameters");
        (period, buffer)
    };
    if let Some((want_period, want_buffer)) = playback
        && (period, buffer) != (want_period, want_buffer)
    {
        // `_near` may adjust; capture beside playback must match it exactly.
        return Err(format!(
            "music input '{name}': playback is running at period {want_period} / buffer {want_buffer} but the driver gave capture {period} / {buffer}; refusing to run them mismatched"
        ));
    }
    if period <= 0 || buffer < period {
        return Err(format!("music input '{name}': the device reports a {period}-frame period in a {buffer}-frame buffer"));
    }
    if buffer < MIN_BUFFER_PERIODS * period {
        tracing::warn!(device = name, period, buffer, "music input hardware buffer is under {MIN_BUFFER_PERIODS} periods; a late reader has little slack");
    }
    {
        let sw = pcm.sw_params_current().map_err(fail("cannot read the software parameters"))?;
        sw.set_avail_min(period).map_err(fail("cannot set avail_min"))?;
        // We start the stream ourselves, so no read may start it.
        let boundary = sw.get_boundary().map_err(fail("cannot read the boundary"))?;
        sw.set_start_threshold(boundary).map_err(fail("cannot set the start threshold"))?;
        sw.set_stop_threshold(buffer).map_err(fail("cannot set the stop threshold"))?;
        sw.set_tstamp_mode(true).map_err(fail("cannot enable timestamps"))?;
        sw.set_tstamp_type(TstampType::Monotonic).map_err(fail("cannot select MONOTONIC timestamps"))?;
        pcm.sw_params(&sw).map_err(fail("cannot apply the software parameters"))?;
    }
    {
        // Read back what the driver kept: fail closed, no fallback clock.
        let sw = pcm.sw_params_current().map_err(fail("cannot read back the software parameters"))?;
        let mode = sw.get_tstamp_mode().map_err(fail("cannot read back the timestamp mode"))?;
        let kind = sw.get_tstamp_type().map_err(fail("cannot read back the timestamp type"))?;
        verify_sw_params(mode, kind).map_err(|error| format!("music input '{name}': {error}"))?;
    }
    let sample_format = if chosen.format == Format::float() { PcmSampleFormat::F32 } else { PcmSampleFormat::I16 };
    let format = PcmFormat {
        sample_rate: native_rate,
        channels: u16::try_from(chosen.channels).map_err(|_| format!("music input '{name}': {} channels", chosen.channels))?,
        sample_format,
    };
    format.validate().map_err(|error| format!("music input '{name}': {error}"))?;
    Ok((format, buffer))
}
