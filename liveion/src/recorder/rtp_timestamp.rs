/// Converts RTP timestamps into bounded media sample durations.
///
/// RTP timestamps are 32-bit counters. A wrapping subtraction handles the
/// counter's natural rollover, but a publisher restart can also move the
/// timestamp backwards and look like a multi-hour forward jump. Sequence
/// numbers distinguish reordered packets from a timestamp discontinuity.
#[derive(Debug)]
pub(super) struct RtpTimestampTracker {
    last: Option<(u16, u32)>,
    pending_reset: Option<(u16, u32)>,
    fallback_ticks: u32,
    max_delta_ticks: u32,
}

#[derive(Debug, PartialEq, Eq)]
pub(super) struct TimestampStep {
    pub duration_ticks: u32,
    pub discontinuity: bool,
    pub reordered: bool,
}

impl RtpTimestampTracker {
    pub fn new(clock_rate: u32, fallback_ticks: u32) -> Self {
        Self {
            last: None,
            pending_reset: None,
            fallback_ticks,
            // Large gaps are more likely to indicate a publisher pause/reset
            // than a useful per-sample duration. Keep enough room for normal
            // pauses while preventing corrupt timestamps from expanding MPDs.
            max_delta_ticks: clock_rate.saturating_mul(2),
        }
    }

    pub fn reset(&mut self) {
        self.last = None;
        self.pending_reset = None;
    }

    pub fn advance(&mut self, sequence: u16, timestamp: u32) -> TimestampStep {
        let Some((last_sequence, last_timestamp)) = self.last else {
            self.last = Some((sequence, timestamp));
            self.pending_reset = None;
            return self.fallback(false, false);
        };

        let sequence_delta = sequence.wrapping_sub(last_sequence) as i16;
        if sequence_delta <= 0 {
            // Hold one stale packet as a possible new publisher epoch. A
            // single older packet is likely reordering; a second packet that
            // advances from it confirms a sequence-number reset/reconnect.
            if let Some((pending_sequence, pending_timestamp)) = self.pending_reset {
                let pending_sequence_delta = sequence.wrapping_sub(pending_sequence) as i16;
                let pending_timestamp_delta = timestamp.wrapping_sub(pending_timestamp) as i32;
                if pending_sequence_delta > 0
                    && pending_timestamp_delta > 0
                    && (pending_timestamp_delta as u32) <= self.max_delta_ticks
                {
                    self.last = Some((sequence, timestamp));
                    self.pending_reset = None;
                    return self.fallback(true, false);
                }
            }
            self.pending_reset = Some((sequence, timestamp));
            return self.fallback(false, true);
        }

        self.pending_reset = None;
        let timestamp_delta = timestamp.wrapping_sub(last_timestamp) as i32;
        if timestamp_delta > 0 && (timestamp_delta as u32) <= self.max_delta_ticks {
            self.last = Some((sequence, timestamp));
            return TimestampStep {
                duration_ticks: timestamp_delta as u32,
                discontinuity: false,
                reordered: false,
            };
        }

        // The packet sequence advanced, so a backwards timestamp is a reset
        // rather than network reordering. Large positive jumps need the same
        // treatment. Rebase so the next normal packet has a useful delta.
        self.last = Some((sequence, timestamp));
        self.fallback(true, false)
    }

    fn fallback(&self, discontinuity: bool, reordered: bool) -> TimestampStep {
        TimestampStep {
            duration_ticks: self.fallback_ticks,
            discontinuity,
            reordered,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normal_timestamp_rollover_keeps_small_delta() {
        let mut tracker = RtpTimestampTracker::new(90_000, 3_000);
        tracker.advance(10, u32::MAX - 1_499);

        let step = tracker.advance(11, 1_500);

        assert_eq!(step.duration_ticks, 3_000);
        assert!(!step.discontinuity);
        assert!(!step.reordered);
    }

    #[test]
    fn forward_sequence_with_reset_timestamp_rebases_timeline() {
        let mut tracker = RtpTimestampTracker::new(90_000, 3_000);
        tracker.advance(10, 900_000);

        let reset = tracker.advance(11, 3_000);
        let next = tracker.advance(12, 6_000);

        assert_eq!(reset.duration_ticks, 3_000);
        assert!(reset.discontinuity);
        assert_eq!(next.duration_ticks, 3_000);
        assert!(!next.discontinuity);
    }

    #[test]
    fn reordered_packet_does_not_move_reference_timestamp() {
        let mut tracker = RtpTimestampTracker::new(48_000, 960);
        tracker.advance(100, 10_000);

        let reordered = tracker.advance(99, 9_040);
        let next = tracker.advance(101, 10_960);

        assert_eq!(reordered.duration_ticks, 960);
        assert!(reordered.reordered);
        assert_eq!(next.duration_ticks, 960);
        assert!(!next.discontinuity);
    }

    #[test]
    fn sequence_and_timestamp_reset_is_detected_after_reconnect() {
        let mut tracker = RtpTimestampTracker::new(48_000, 960);
        tracker.advance(30_000, 4_000_000);

        let first = tracker.advance(10, 3_000);
        let second = tracker.advance(11, 3_960);
        let next = tracker.advance(12, 4_920);

        assert!(first.reordered);
        assert!(second.discontinuity);
        assert_eq!(next.duration_ticks, 960);
        assert!(!next.discontinuity);
    }

    #[test]
    fn oversized_forward_jump_is_bounded_and_rebased() {
        let mut tracker = RtpTimestampTracker::new(48_000, 960);
        tracker.advance(100, 10_000);

        let jump = tracker.advance(101, 10_000 + 48_000 * 10);
        let next = tracker.advance(102, 10_000 + 48_000 * 10 + 960);

        assert_eq!(jump.duration_ticks, 960);
        assert!(jump.discontinuity);
        assert_eq!(next.duration_ticks, 960);
    }
}
