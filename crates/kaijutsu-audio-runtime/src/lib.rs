//! Hardware I/O and musical scheduling, independent of any user interface.

mod audio_sched;
pub mod devices;
mod device_supervisor;
pub mod dj;
mod inventory_report;
mod log_gate;
mod midi_exchange;
mod midi_in;
pub mod midi_match;
pub mod midi_presence;
pub mod patch_graph;
mod runtime;
mod scheduling;
mod capture_export;
mod takes;
pub mod history;
mod observer;
pub mod pcm_history;
mod pcm_in;

pub use runtime::{Engine, Options};
pub use takes::CaptureControl;

#[cfg(all(test, target_os = "linux"))]
mod audio_role_e2e;

#[cfg(test)]
mod tests {
    #[test]
    fn runtime_does_not_require_bevy() {
        let options = super::Options::default();
        assert!(options.audio);
        assert_eq!(options.rt_priority, 0);
        assert!(options.music_inputs.is_empty());
        assert!(options.pcm_inputs, "inputs follow the device policy by default");
    }
}
