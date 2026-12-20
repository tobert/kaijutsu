//! The real ALSA capture PCM: open, configure, and the `CapturePcm` calls the
//! reader makes on it.
//!
//! This talks to alsa-lib through `alsa-sys` rather than through alsa-rs's
//! `PCM`, for one reason: alsa-rs 0.9 (and 0.12) read the stream status
//! through a `[u8; 152]` it owns and hands to C as `*mut` derived from `&self`.
//! Writing through that pointer is undefined behavior; in a release build the
//! optimizer treats the zero-initialized array as unmodified and every status
//! read is all zeros (state Open, avail 0, htstamp 0), which stopped every
//! capture on 2026-12-19 while debug builds, and every earlier hardware run,
//! worked. Here the status is a `snd_pcm_status_t` that alsa-lib allocates once
//! at open and that only raw pointers touch. alsa-rs keeps its `PCM` handle
//! private, so there is no sound way to reach it from alsa-rs; the parameter
//! calls (all on alsa-lib's own malloc'd handles) use alsa-sys too, and the
//! alsa-rs enum types stay in use for formats, states and timestamp types.
//!
//! Opening happens on the owner thread, where a stall is covered by the open
//! timeout. Every parameter audiod depends on is read back after it is set and
//! a mismatch fails the open: a wrong rate, format or channel count would
//! mislabel every block, and a timestamp clock other than MONOTONIC would stamp
//! blocks on a clock the store does not use. Nothing here opens a fallback.

use std::ffi::CString;
use std::os::raw::{c_int, c_uint};
use std::ptr;

use alsa::pcm::{AudioTstampType, Format, Frames, TstampType};
use alsa_sys as sys;
use kaijutsu_audio::{PcmFormat, PcmSampleFormat};

use super::alsa_params::{check_playback_geometry, choose_capture_params, classify_playback, match_running_playback_with, playback_proc_path, verify_sw_params, PlaybackState, MATCH_PLAYBACK_PERIOD_ONLY};
use super::alsa_status::{state_from_raw, MonotonicNs, StatusSnapshot};
use super::capture::OpenedCapture;
use super::reader::{CapturePcm, Errno};

/// Fewer periods than this in the hardware buffer leaves the reader little
/// slack; worth a warning, not a failure.
const MIN_BUFFER_PERIODS: Frames = 8;

/// An open capture handle and its status buffer, both alsa-lib allocations
/// touched only through raw pointers.
pub(crate) struct AlsaPcm {
    pcm: *mut sys::snd_pcm_t,
    status: *mut sys::snd_pcm_status_t,
}

// Safety: alsa-lib handles may move between threads when one thread at a time
// uses them. The owner opens and configures, then moves the whole value to the
// reader and never touches it again.
unsafe impl Send for AlsaPcm {}

impl Drop for AlsaPcm {
    fn drop(&mut self) {
        // Safety: both pointers came from alsa-lib and are freed once.
        unsafe {
            sys::snd_pcm_status_free(self.status);
            sys::snd_pcm_close(self.pcm);
        }
    }
}

/// A negative alsa-lib return is `-errno`.
fn check(r: c_int) -> Result<c_int, Errno> {
    if r < 0 { Err(Errno(-r)) } else { Ok(r) }
}

fn os_error(errno: Errno) -> String {
    std::io::Error::from_raw_os_error(errno.0).to_string()
}

impl CapturePcm for AlsaPcm {
    fn wait(&mut self, timeout_ms: i32) -> Result<bool, Errno> {
        // Safety: `pcm` is open.
        Ok(check(unsafe { sys::snd_pcm_wait(self.pcm, timeout_ms.max(0)) })? > 0)
    }

    fn status(&mut self) -> Result<StatusSnapshot, Errno> {
        // Safety: both pointers are alsa-lib's and valid; the status buffer is
        // written by this call and read by the getters below, nowhere else.
        unsafe {
            check(sys::snd_pcm_status(self.pcm, self.status))?;
            // Map the kernel's integer ourselves: an unknown state stops the
            // reader as a disconnect instead of panicking the RT thread.
            let state = state_from_raw(sys::snd_pcm_status_get_state(self.status) as i32).ok_or(Errno::EBADFD)?;
            let stamp = |read: unsafe extern "C" fn(*const sys::snd_pcm_status_t, *mut libc::timespec)| {
                let mut ts = libc::timespec { tv_sec: 0, tv_nsec: 0 };
                read(self.status, &mut ts);
                MonotonicNs::from_timespec(ts).unwrap_or(MonotonicNs::ZERO)
            };
            Ok(StatusSnapshot {
                state,
                htstamp: stamp(sys::snd_pcm_status_get_htstamp),
                trigger: stamp(sys::snd_pcm_status_get_trigger_htstamp),
                avail: sys::snd_pcm_status_get_avail(self.status) as Frames,
                delay: sys::snd_pcm_status_get_delay(self.status),
            })
        }
    }

    /// Frames, not bytes: `snd_pcm_readi` counts frames.
    fn read(&mut self, buf: &mut [u8]) -> Result<usize, Errno> {
        // The caller's buffer is a whole number of frames; `frame_bytes` is not
        // known here, so ask alsa-lib to convert.
        // Safety: `buf` is valid for `buf.len()` bytes, `frames` covers no more.
        let frames = unsafe { sys::snd_pcm_bytes_to_frames(self.pcm, buf.len() as _) };
        let got = unsafe { sys::snd_pcm_readi(self.pcm, buf.as_mut_ptr().cast(), frames as _) };
        if got < 0 { Err(Errno(-(got as i32))) } else { Ok(got as usize) }
    }

    fn prepare(&mut self) -> Result<(), Errno> {
        check(unsafe { sys::snd_pcm_prepare(self.pcm) }).map(|_| ())
    }

    fn start(&mut self) -> Result<(), Errno> {
        check(unsafe { sys::snd_pcm_start(self.pcm) }).map(|_| ())
    }

    fn resume(&mut self) -> Result<(), Errno> {
        check(unsafe { sys::snd_pcm_resume(self.pcm) }).map(|_| ())
    }
}

/// A malloc'd `snd_pcm_hw_params_t`, freed on drop.
struct HwParams(*mut sys::snd_pcm_hw_params_t);
/// A malloc'd `snd_pcm_sw_params_t`, freed on drop.
struct SwParams(*mut sys::snd_pcm_sw_params_t);

impl HwParams {
    fn new() -> Result<Self, Errno> {
        let mut p = ptr::null_mut();
        check(unsafe { sys::snd_pcm_hw_params_malloc(&mut p) })?;
        Ok(Self(p))
    }
}
impl Drop for HwParams {
    fn drop(&mut self) {
        unsafe { sys::snd_pcm_hw_params_free(self.0) }
    }
}
impl SwParams {
    fn new() -> Result<Self, Errno> {
        let mut p = ptr::null_mut();
        check(unsafe { sys::snd_pcm_sw_params_malloc(&mut p) })?;
        Ok(Self(p))
    }
}
impl Drop for SwParams {
    fn drop(&mut self) {
        unsafe { sys::snd_pcm_sw_params_free(self.0) }
    }
}

impl AlsaPcm {
    fn hw_current(&self) -> Result<HwParams, Errno> {
        let hw = HwParams::new()?;
        check(unsafe { sys::snd_pcm_hw_params_current(self.pcm, hw.0) })?;
        Ok(hw)
    }

    fn sw_current(&self) -> Result<SwParams, Errno> {
        let sw = SwParams::new()?;
        check(unsafe { sys::snd_pcm_sw_params_current(self.pcm, sw.0) })?;
        Ok(sw)
    }

    /// The timestamp mode and type the driver kept.
    fn tstamp_readback(&self) -> Result<(bool, TstampType), String> {
        let sw = self.sw_current().map_err(os_error_str)?;
        let (mut mode, mut kind) = (0 as sys::snd_pcm_tstamp_t, 0 as sys::snd_pcm_tstamp_type_t);
        check(unsafe { sys::snd_pcm_sw_params_get_tstamp_mode(sw.0, &mut mode) }).map_err(os_error_str)?;
        check(unsafe { sys::snd_pcm_sw_params_get_tstamp_type(sw.0, &mut kind) }).map_err(os_error_str)?;
        let kind = TstampType::all()
            .iter()
            .copied()
            .find(|t| *t as c_int == kind as c_int)
            .ok_or_else(|| format!("unknown timestamp type {kind}"))?;
        Ok((mode == sys::SND_PCM_TSTAMP_ENABLE as sys::snd_pcm_tstamp_t, kind))
    }

    /// The timestamp mode and type the driver kept, for hardware tests.
    #[cfg(test)]
    pub(crate) fn tstamp(&self) -> Result<(bool, TstampType), String> {
        self.tstamp_readback()
    }

    /// Everything the driver kept, for hardware-test output.
    #[cfg(test)]
    pub(crate) fn dump(&self) -> String {
        let hw = self.hw_current().map(|hw| unsafe {
            let (mut rate, mut dir, mut chans, mut period, mut buffer, mut periods) = (0 as c_uint, 0 as c_int, 0 as c_uint, 0 as _, 0 as _, 0 as c_uint);
            let (mut format, mut access) = (0 as _, 0 as _);
            sys::snd_pcm_hw_params_get_rate(hw.0, &mut rate, &mut dir);
            sys::snd_pcm_hw_params_get_channels(hw.0, &mut chans);
            sys::snd_pcm_hw_params_get_period_size(hw.0, &mut period, &mut dir);
            sys::snd_pcm_hw_params_get_buffer_size(hw.0, &mut buffer);
            sys::snd_pcm_hw_params_get_periods(hw.0, &mut periods, &mut dir);
            sys::snd_pcm_hw_params_get_format(hw.0, &mut format);
            sys::snd_pcm_hw_params_get_access(hw.0, &mut access);
            format!("access={access} format={format} channels={chans} rate={rate} period={period} buffer={buffer} periods={periods}")
        });
        let sw = self.sw_current().map(|sw| unsafe {
            let (mut avail_min, mut start, mut stop, mut boundary) = (0 as _, 0 as _, 0 as _, 0 as _);
            sys::snd_pcm_sw_params_get_avail_min(sw.0, &mut avail_min);
            sys::snd_pcm_sw_params_get_start_threshold(sw.0, &mut start);
            sys::snd_pcm_sw_params_get_stop_threshold(sw.0, &mut stop);
            sys::snd_pcm_sw_params_get_boundary(sw.0, &mut boundary);
            format!("avail_min={avail_min} start={start} stop={stop} boundary={boundary} tstamp={:?}", self.tstamp_readback())
        });
        format!("hw: {hw:?}\nsw: {sw:?}\nstate: {}", unsafe { sys::snd_pcm_state(self.pcm) } as i32)
    }
}

fn os_error_str(errno: Errno) -> String {
    os_error(errno)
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

/// The state of a stream just prepared.
fn expect_prepared(state: alsa::pcm::State) -> Result<(), String> {
    if state == alsa::pcm::State::Prepared {
        Ok(())
    } else {
        Err(format!("a prepared stream's status reads {state:?}, not Prepared; the status read is not trustworthy"))
    }
}

/// Open `name` for capture at its `native_rate` and configure it. The stream
/// is prepared, not started: the reader starts it.
pub(crate) fn open_capture(name: &str, native_rate: u32) -> Result<OpenedCapture<AlsaPcm>, String> {
    open_capture_inner(name, native_rate, None)
}

/// As `open_capture` with the period and buffer forced, for the hardware
/// geometry soak. With playback open on the card and a different geometry, it
/// refuses unless `KAIJUTSU_TEST_ALLOW_MISMATCH=1`: a mismatched capture beside
/// playback once wedged the bluebox.
#[cfg(test)]
pub(crate) fn open_capture_forced(name: &str, native_rate: u32, period: Frames, buffer: Frames) -> Result<OpenedCapture<AlsaPcm>, String> {
    open_capture_inner(name, native_rate, Some((period, buffer)))
}

fn open_capture_inner(name: &str, native_rate: u32, forced: Option<(Frames, Frames)>) -> Result<OpenedCapture<AlsaPcm>, String> {
    // Before the device is touched: playback beside capture decides the geometry.
    let real = running_playback_geometry(name)?;
    // Say what the card's playback really is, apart from what we ask for.
    match real {
        Some((period, buffer)) => tracing::info!(device = name, period, buffer, "playback is open on this card"),
        None => tracing::info!(device = name, "no playback is open on this card"),
    }
    let (playback, period_only) = match forced {
        Some(forced) => {
            if real.is_some_and(|real| real != forced) && std::env::var("KAIJUTSU_TEST_ALLOW_MISMATCH").as_deref() != Ok("1") {
                return Err(format!(
                    "music input '{name}': playback is open at {real:?}; refusing to force capture to {forced:?} beside it without KAIJUTSU_TEST_ALLOW_MISMATCH=1"
                ));
            }
            tracing::info!(device = name, period = forced.0, buffer = forced.1, "capture geometry forced by the test");
            (Some(forced), false)
        }
        None => (real, MATCH_PLAYBACK_PERIOD_ONLY),
    };
    let cname = CString::new(name).map_err(|_| format!("'{name}' is not a valid PCM name"))?;
    let mut raw = ptr::null_mut();
    // Non-blocking: a busy device fails at once with EBUSY.
    let r = unsafe { sys::snd_pcm_open(&mut raw, cname.as_ptr(), sys::SND_PCM_STREAM_CAPTURE as _, sys::SND_PCM_NONBLOCK as _) };
    check(r).map_err(|e| format!("cannot open '{name}' for capture: {}", os_error(e)))?;
    let mut status = ptr::null_mut();
    if let Err(e) = check(unsafe { sys::snd_pcm_status_malloc(&mut status) }) {
        unsafe { sys::snd_pcm_close(raw) };
        return Err(format!("cannot allocate the status for '{name}': {}", os_error(e)));
    }
    // From here `Drop` frees both.
    let pcm = AlsaPcm { pcm: raw, status };
    let (format, buffer) = configure(&pcm, name, native_rate, playback, period_only, forced.is_some())?;
    check(unsafe { sys::snd_pcm_prepare(pcm.pcm) }).map_err(|e| format!("cannot prepare '{name}' for capture: {}", os_error(e)))?;
    // A freshly prepared stream reads Prepared with a zero trigger and no
    // frames. Anything else means the status read is not what the driver wrote
    // (all zeros, state Open, was the release-build bug), and every capture
    // would stop at its first status: fail the open with that said.
    let mut pcm = pcm;
    let first = pcm.status().map_err(|e| format!("music input '{name}': cannot read the stream status: {}", os_error(e)))?;
    expect_prepared(first.state).map_err(|error| format!("music input '{name}': {error}"))?;
    // `configure` fails the open unless verify_sw_params passed on the read-back.
    Ok(OpenedCapture { pcm, format, buffer, stamp_verified: true })
}

fn configure(pcm: &AlsaPcm, name: &str, native_rate: u32, playback: Option<(Frames, Frames)>, period_only: bool, forced: bool) -> Result<(PcmFormat, Frames), String> {
    let fail = |what: &str, e: Errno| format!("music input '{name}': {what}: {}", os_error(e));
    macro_rules! sys_try {
        ($what:expr, $call:expr) => {
            check(unsafe { $call }).map_err(|e| fail($what, e))?
        };
    }
    let h = pcm.pcm;
    let chosen = {
        let hw = HwParams::new().map_err(|e| fail("cannot allocate hardware parameters", e))?;
        sys_try!("cannot read the hardware parameters", sys::snd_pcm_hw_params_any(h, hw.0));
        sys_try!("no interleaved read access", sys::snd_pcm_hw_params_set_access(h, hw.0, sys::SND_PCM_ACCESS_RW_INTERLEAVED as _));
        // Never the rate: a device that cannot run at its native rate is an
        // error, not a resample.
        sys_try!("cannot disable rate resampling", sys::snd_pcm_hw_params_set_rate_resample(h, hw.0, 0));
        let formats: Vec<Format> = [Format::float(), Format::s16()]
            .into_iter()
            .filter(|format| unsafe { sys::snd_pcm_hw_params_test_format(h, hw.0, *format as c_int as _) } == 0)
            .collect();
        let (mut cmin, mut cmax, mut rmin, mut rmax, mut dir) = (0 as c_uint, 0 as c_uint, 0 as c_uint, 0 as c_uint, 0 as c_int);
        sys_try!("cannot read the channel range", sys::snd_pcm_hw_params_get_channels_min(hw.0, &mut cmin));
        sys_try!("cannot read the channel range", sys::snd_pcm_hw_params_get_channels_max(hw.0, &mut cmax));
        sys_try!("cannot read the rate range", sys::snd_pcm_hw_params_get_rate_min(hw.0, &mut rmin, &mut dir));
        sys_try!("cannot read the rate range", sys::snd_pcm_hw_params_get_rate_max(hw.0, &mut rmax, &mut dir));
        let chosen = choose_capture_params(&formats, (cmin, cmax), (rmin, rmax), native_rate)
            .map_err(|error| format!("music input '{name}': {error}"))?;
        let chosen = match_running_playback_with(chosen, playback, period_only);
        if playback.is_some() && !forced {
            tracing::info!(device = name, period = chosen.period, buffer = chosen.buffer, period_only, "capture follows the playback beside it");
        }
        sys_try!("cannot set the sample format", sys::snd_pcm_hw_params_set_format(h, hw.0, chosen.format as c_int as _));
        sys_try!("cannot set the channel count", sys::snd_pcm_hw_params_set_channels(h, hw.0, chosen.channels));
        sys_try!("cannot set the rate", sys::snd_pcm_hw_params_set_rate(h, hw.0, chosen.rate, 0));
        // `_near` may move these; the read-back below is what counts.
        let (mut period, mut buffer, mut near_dir) = (chosen.period as _, chosen.buffer as _, 0 as c_int);
        sys_try!("cannot set the period size", sys::snd_pcm_hw_params_set_period_size_near(h, hw.0, &mut period, &mut near_dir));
        sys_try!("cannot set the buffer size", sys::snd_pcm_hw_params_set_buffer_size_near(h, hw.0, &mut buffer));
        sys_try!("cannot apply the hardware parameters", sys::snd_pcm_hw_params(h, hw.0));
        chosen
    };
    let (period, buffer) = {
        let hw = pcm.hw_current().map_err(|e| fail("cannot read back the hardware parameters", e))?;
        let (mut rate, mut dir, mut channels) = (0 as c_uint, 0 as c_int, 0 as c_uint);
        sys_try!("cannot read back the rate", sys::snd_pcm_hw_params_get_rate(hw.0, &mut rate, &mut dir));
        if rate != native_rate {
            return Err(format!(
                "music input '{name}': the device runs at {rate} Hz, not its native {native_rate} Hz; audiod will not resample"
            ));
        }
        let mut format = 0 as _;
        sys_try!("cannot read back the sample format", sys::snd_pcm_hw_params_get_format(hw.0, &mut format));
        sys_try!("cannot read back the channel count", sys::snd_pcm_hw_params_get_channels(hw.0, &mut channels));
        if format as c_int != chosen.format as c_int || channels != chosen.channels {
            return Err(format!(
                "music input '{name}': the device runs {channels} channels of format {format}, not the {} of {:?} asked for",
                chosen.channels, chosen.format
            ));
        }
        let (mut period, mut buffer) = (0 as _, 0 as _);
        sys_try!("cannot read back the period size", sys::snd_pcm_hw_params_get_period_size(hw.0, &mut period, &mut dir));
        sys_try!("cannot read back the buffer size", sys::snd_pcm_hw_params_get_buffer_size(hw.0, &mut buffer));
        let (period, buffer) = (period as Frames, buffer as Frames);
        // Evidence for a later choice of timestamp source; not used yet.
        let supported: Vec<AudioTstampType> = AudioTstampType::all()
            .iter()
            .copied()
            .filter(|kind| unsafe { sys::snd_pcm_hw_params_supports_audio_ts_type(hw.0, *kind as c_int) } != 0)
            .collect();
        tracing::info!(device = name, period, buffer, audio_ts_types = ?supported, "music input hardware parameters");
        (period, buffer)
    };
    check_playback_geometry((period, buffer), playback, period_only).map_err(|error| format!("music input '{name}': {error}"))?;
    if period <= 0 || buffer < period {
        return Err(format!("music input '{name}': the device reports a {period}-frame period in a {buffer}-frame buffer"));
    }
    if buffer < MIN_BUFFER_PERIODS * period {
        tracing::warn!(device = name, period, buffer, "music input hardware buffer is under {MIN_BUFFER_PERIODS} periods; a late reader has little slack");
    }
    {
        let sw = SwParams::new().map_err(|e| fail("cannot allocate software parameters", e))?;
        sys_try!("cannot read the software parameters", sys::snd_pcm_sw_params_current(h, sw.0));
        sys_try!("cannot set avail_min", sys::snd_pcm_sw_params_set_avail_min(h, sw.0, period as _));
        // We start the stream ourselves, so no read may start it.
        let mut boundary = 0 as _;
        sys_try!("cannot read the boundary", sys::snd_pcm_sw_params_get_boundary(sw.0, &mut boundary));
        sys_try!("cannot set the start threshold", sys::snd_pcm_sw_params_set_start_threshold(h, sw.0, boundary));
        sys_try!("cannot set the stop threshold", sys::snd_pcm_sw_params_set_stop_threshold(h, sw.0, buffer as _));
        sys_try!("cannot enable timestamps", sys::snd_pcm_sw_params_set_tstamp_mode(h, sw.0, sys::SND_PCM_TSTAMP_ENABLE as _));
        sys_try!("cannot select MONOTONIC timestamps", sys::snd_pcm_sw_params_set_tstamp_type(h, sw.0, TstampType::Monotonic as c_int as _));
        sys_try!("cannot apply the software parameters", sys::snd_pcm_sw_params(h, sw.0));
    }
    {
        // Read back what the driver kept: fail closed, no fallback clock.
        let (mode, kind) = pcm.tstamp_readback().map_err(|error| format!("music input '{name}': cannot read back the timestamp type: {error}"))?;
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_prepared_status_passes_the_open_check() {
        assert!(expect_prepared(alsa::pcm::State::Prepared).is_ok());
        // All zeros decodes as Open: the release-build symptom.
        let zeros = state_from_raw(0).unwrap();
        let error = expect_prepared(zeros).unwrap_err();
        assert!(error.contains("Open") && error.contains("not trustworthy"), "{error}");
        assert!(expect_prepared(alsa::pcm::State::Running).is_err());
    }
}
