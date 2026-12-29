use std::time::Duration;

use crate::encode::SAMPLE_RATE;

const NANOS_PER_SECOND: u64 = 1_000_000_000;

/// The first nanosecond at which seeking reaches this sample.
pub fn samples_to_duration(samples: u64) -> Duration {
    let rate = u64::from(SAMPLE_RATE);
    let nanos = ((samples % rate) * NANOS_PER_SECOND).div_ceil(rate);
    Duration::from_secs(samples / rate) + Duration::from_nanos(nanos)
}

pub fn duration_to_samples(duration: Duration) -> u64 {
    let samples = duration.as_nanos() * u128::from(SAMPLE_RATE) / u128::from(NANOS_PER_SECOND);
    u64::try_from(samples).unwrap_or(u64::MAX)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn seeking_to_a_displayed_position_keeps_the_sample_index() {
        let rate = u64::from(SAMPLE_RATE);
        for position in [0, 1, 2, rate - 1, rate, rate + 1, rate * 3600 + 2, u64::MAX] {
            let time = samples_to_duration(position);
            assert_eq!(duration_to_samples(time), position);
        }
        assert_eq!(samples_to_duration(rate), Duration::from_secs(1));
    }

    #[test]
    fn a_seek_between_samples_uses_the_previous_sample() {
        assert_eq!(duration_to_samples(Duration::from_nanos(1)), 0);
        assert_eq!(duration_to_samples(Duration::MAX), u64::MAX);
    }
}
