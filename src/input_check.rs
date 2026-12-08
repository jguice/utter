//! Checks on the first moments of a recording, so the user learns about a
//! broken input while still holding the key instead of after dictating.
//! Add a new problem by adding an `InputProblem` variant and a check fn to
//! `CHECKS`.

use std::time::Duration;

/// Audio needed before checks run.
pub const MIN_AUDIO: Duration = Duration::from_millis(150);
/// How often the daemon looks at the recording while waiting for MIN_AUDIO.
pub const POLL_INTERVAL: Duration = Duration::from_millis(50);
/// Give up if MIN_AUDIO hasn't arrived by then.
pub const GIVE_UP_AFTER: Duration = Duration::from_secs(1);

#[derive(Debug, PartialEq, Eq)]
pub enum InputProblem {
    /// Every sample is zero: the device is muted, disabled (e.g. the
    /// built-in mic with the lid closed), or access is denied. A working
    /// mic in a quiet room still records a noise floor.
    Silent,
}

impl InputProblem {
    pub fn title(&self) -> &'static str {
        match self {
            InputProblem::Silent => "utter: microphone is silent",
        }
    }

    pub fn body(&self, device: Option<&str>) -> String {
        let device = device.unwrap_or("unknown");
        match self {
            InputProblem::Silent => format!(
                "Input \"{device}\" is recording silence. Unmute it or pick another input."
            ),
        }
    }
}

type Check = fn(&[f32]) -> Option<InputProblem>;

const CHECKS: &[Check] = &[silent];

/// `samples` must cover at least MIN_AUDIO.
pub fn diagnose(samples: &[f32]) -> Option<InputProblem> {
    CHECKS.iter().find_map(|check| check(samples))
}

fn silent(samples: &[f32]) -> Option<InputProblem> {
    samples
        .iter()
        .all(|s| *s == 0.0)
        .then_some(InputProblem::Silent)
}

pub fn enough_audio(sample_count: usize, samples_per_sec: u32) -> bool {
    sample_count as u128 * 1000 >= MIN_AUDIO.as_millis() * samples_per_sec as u128
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn all_zero_is_silent() {
        assert_eq!(diagnose(&[0.0; 4800]), Some(InputProblem::Silent));
    }

    #[test]
    fn noise_floor_is_fine() {
        let mut s = vec![0.0; 4800];
        s[100] = 0.0003;
        assert_eq!(diagnose(&s), None);
    }

    #[test]
    fn enough_audio_threshold() {
        assert!(!enough_audio(2399, 16_000));
        assert!(enough_audio(2400, 16_000));
        assert!(enough_audio(7200, 48_000));
    }
}
