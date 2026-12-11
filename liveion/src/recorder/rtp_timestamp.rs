use std::time::{Duration, Instant};

const MAX_NORMAL_DELTA_SECS: u32 = 2;
const MAX_FALLBACK_DELTA_SECS: u32 = 30;
const REORDER_WINDOW: i16 = 1_000;
const LARGE_JUMP_CONFIRM_PACKETS: u8 = 2;
const SMALL_JUMP_CONFIRM_PACKETS: u8 = 3;

#[derive(Debug, Clone, Copy)]
struct LastPacket {
    ssrc: u32,
    sequence: u16,
    timestamp: u32,
    received_at: Instant,
}

#[derive(Debug, Clone, Copy)]
struct PendingReset {
    sequence: u16,
    timestamp: u32,
    confirmations: u8,
}

/// Converts RTP timestamps into bounded media sample durations.
///
/// RTP timestamps are 32-bit counters. A wrapping subtraction handles the
/// counter's natural rollover, but a publisher restart or out-of-order packet
/// can also move the timestamp backwards and look like a multi-hour forward
/// jump. Tracking SSRC, sequence numbers, and monotonic arrival times lets us:
///
/// - drop genuinely reordered/duplicate packets rather than appending them
///   out-of-order into fMP4 segments,
/// - rebase immediately on an SSRC change without dropping the new epoch's
///   first frame (typically an IDR keyframe), and
/// - preserve audio/video sync across pauses and reconnects using bounded
///   arrival-time deltas instead of collapsing multi-second gaps to one frame.
#[derive(Debug)]
pub(super) struct RtpTimestampTracker {
    last: Option<LastPacket>,
    pending_reset: Option<PendingReset>,
    clock_rate: u32,
    nominal_ticks: u32,
    max_nominal_ticks: u32,
    max_delta_ticks: u32,
    max_fallback_ticks: u32,
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum TimestampDecision {
    Emit {
        duration_ticks: u32,
        discontinuity: bool,
    },
    DropReordered,
}

impl RtpTimestampTracker {
    pub fn new(clock_rate: u32, fallback_ticks: u32) -> Self {
        let clock_rate = clock_rate.max(1);
        let nominal_ticks = fallback_ticks.max(1);
        Self {
            last: None,
            pending_reset: None,
            clock_rate,
            nominal_ticks,
            max_nominal_ticks: (clock_rate / 2).max(nominal_ticks),
            // Large gaps are more likely to indicate a publisher pause/reset
            // than a single frame interval. Keep enough room for brief stalls
            // while preventing corrupt timestamps from expanding MPDs.
            max_delta_ticks: clock_rate.saturating_mul(MAX_NORMAL_DELTA_SECS),
            max_fallback_ticks: clock_rate.saturating_mul(MAX_FALLBACK_DELTA_SECS),
        }
    }

    pub fn reset(&mut self) {
        self.last = None;
        self.pending_reset = None;
    }

    pub fn advance_at(
        &mut self,
        ssrc: u32,
        sequence: u16,
        timestamp: u32,
        received_at: Instant,
    ) -> TimestampDecision {
        let Some(last) = self.last else {
            self.last = Some(LastPacket {
                ssrc,
                sequence,
                timestamp,
                received_at,
            });
            self.pending_reset = None;
            return TimestampDecision::Emit {
                duration_ticks: self.nominal_ticks,
                discontinuity: false,
            };
        };

        let elapsed = received_at.saturating_duration_since(last.received_at);

        // A different SSRC unambiguously starts a new RTP timeline (publisher
        // reconnect or track switch). Rebase immediately so the first keyframe
        // of the new epoch is never discarded as reordered.
        if ssrc != last.ssrc {
            let duration_ticks = self.fallback_duration(elapsed);
            self.last = Some(LastPacket {
                ssrc,
                sequence,
                timestamp,
                received_at,
            });
            self.pending_reset = None;
            return TimestampDecision::Emit {
                duration_ticks,
                discontinuity: true,
            };
        }

        let sequence_delta = sequence.wrapping_sub(last.sequence) as i16;
        if sequence_delta <= 0 {
            let required_confirmations = if sequence_delta < -REORDER_WINDOW {
                LARGE_JUMP_CONFIRM_PACKETS
            } else {
                SMALL_JUMP_CONFIRM_PACKETS
            };

            if let Some(pending) = self.pending_reset {
                let pending_sequence_delta = sequence.wrapping_sub(pending.sequence) as i16;
                let pending_timestamp_delta = timestamp.wrapping_sub(pending.timestamp) as i32;
                if pending_sequence_delta > 0
                    && pending_timestamp_delta >= 0
                    && (pending_timestamp_delta as u32) <= self.max_delta_ticks
                {
                    let confirmations = pending.confirmations.saturating_add(1);
                    if confirmations >= required_confirmations {
                        let duration_ticks = self.fallback_duration(elapsed);
                        self.last = Some(LastPacket {
                            ssrc,
                            sequence,
                            timestamp,
                            received_at,
                        });
                        self.pending_reset = None;
                        return TimestampDecision::Emit {
                            duration_ticks,
                            discontinuity: true,
                        };
                    }
                    self.pending_reset = Some(PendingReset {
                        sequence,
                        timestamp,
                        confirmations,
                    });
                    return TimestampDecision::DropReordered;
                }
            }

            if sequence_delta < 0 {
                self.pending_reset = Some(PendingReset {
                    sequence,
                    timestamp,
                    confirmations: 1,
                });
            }
            return TimestampDecision::DropReordered;
        }

        self.pending_reset = None;
        let timestamp_delta = timestamp.wrapping_sub(last.timestamp) as i32;
        if timestamp_delta > 0 && (timestamp_delta as u32) <= self.max_delta_ticks {
            let duration_ticks = timestamp_delta as u32;
            self.last = Some(LastPacket {
                ssrc,
                sequence,
                timestamp,
                received_at,
            });
            if duration_ticks <= self.max_nominal_ticks {
                self.nominal_ticks = duration_ticks;
            }
            return TimestampDecision::Emit {
                duration_ticks,
                discontinuity: false,
            };
        }

        let duration_ticks = self.fallback_duration(elapsed);
        self.last = Some(LastPacket {
            ssrc,
            sequence,
            timestamp,
            received_at,
        });

        // A zero delta on an advancing sequence (for example separate slices or
        // a stuck sender clock) uses a bounded fallback duration without
        // logging a discontinuity warning on every packet. Backwards or
        // oversized jumps rebase as explicit discontinuities.
        TimestampDecision::Emit {
            duration_ticks,
            discontinuity: timestamp_delta != 0,
        }
    }

    fn fallback_duration(&self, elapsed: Duration) -> u32 {
        let elapsed_ticks = self.duration_to_ticks(elapsed);
        let min_arrival_ticks = u64::from(self.nominal_ticks / 2).max(1);
        if elapsed_ticks < min_arrival_ticks {
            self.nominal_ticks
        } else {
            elapsed_ticks.min(u64::from(self.max_fallback_ticks)) as u32
        }
    }

    fn duration_to_ticks(&self, elapsed: Duration) -> u64 {
        let secs_ticks = elapsed.as_secs().saturating_mul(u64::from(self.clock_rate));
        let subsec_ticks = u64::from(elapsed.subsec_nanos())
            .saturating_mul(u64::from(self.clock_rate))
            / 1_000_000_000;
        secs_ticks.saturating_add(subsec_ticks)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SSRC_A: u32 = 0x1111_2222;
    const SSRC_B: u32 = 0x3333_4444;

    #[test]
    fn normal_timestamp_rollover_keeps_small_delta() {
        let mut tracker = RtpTimestampTracker::new(90_000, 3_000);
        let t0 = Instant::now();
        tracker.advance_at(SSRC_A, 10, u32::MAX - 1_499, t0);

        let step = tracker.advance_at(SSRC_A, 11, 1_500, t0 + Duration::from_millis(33));

        assert_eq!(
            step,
            TimestampDecision::Emit {
                duration_ticks: 3_000,
                discontinuity: false,
            }
        );
    }

    #[test]
    fn forward_sequence_with_reset_timestamp_rebases_timeline() {
        let mut tracker = RtpTimestampTracker::new(90_000, 3_000);
        let t0 = Instant::now();
        tracker.advance_at(SSRC_A, 10, 900_000, t0);

        let reset = tracker.advance_at(SSRC_A, 11, 3_000, t0);
        let next = tracker.advance_at(SSRC_A, 12, 6_000, t0 + Duration::from_millis(33));

        assert_eq!(
            reset,
            TimestampDecision::Emit {
                duration_ticks: 3_000,
                discontinuity: true,
            }
        );
        assert_eq!(
            next,
            TimestampDecision::Emit {
                duration_ticks: 3_000,
                discontinuity: false,
            }
        );
    }

    #[test]
    fn reordered_packet_is_dropped_and_does_not_move_reference() {
        let mut tracker = RtpTimestampTracker::new(48_000, 960);
        let t0 = Instant::now();
        tracker.advance_at(SSRC_A, 100, 10_000, t0);

        let reordered = tracker.advance_at(SSRC_A, 99, 9_040, t0 + Duration::from_millis(5));
        let duplicate = tracker.advance_at(SSRC_A, 100, 10_000, t0 + Duration::from_millis(10));
        let next = tracker.advance_at(SSRC_A, 101, 10_960, t0 + Duration::from_millis(20));

        assert_eq!(reordered, TimestampDecision::DropReordered);
        assert_eq!(duplicate, TimestampDecision::DropReordered);
        assert_eq!(
            next,
            TimestampDecision::Emit {
                duration_ticks: 960,
                discontinuity: false,
            }
        );
    }

    #[test]
    fn two_consecutive_late_packets_do_not_rebase_backwards() {
        let mut tracker = RtpTimestampTracker::new(90_000, 3_000);
        let t0 = Instant::now();
        tracker.advance_at(SSRC_A, 100, 100_000, t0);

        assert_eq!(
            tracker.advance_at(SSRC_A, 98, 94_000, t0 + Duration::from_millis(2)),
            TimestampDecision::DropReordered
        );
        assert_eq!(
            tracker.advance_at(SSRC_A, 99, 97_000, t0 + Duration::from_millis(4)),
            TimestampDecision::DropReordered
        );

        let next = tracker.advance_at(SSRC_A, 101, 103_000, t0 + Duration::from_millis(33));
        assert_eq!(
            next,
            TimestampDecision::Emit {
                duration_ticks: 3_000,
                discontinuity: false,
            }
        );
    }

    #[test]
    fn ssrc_change_rebases_immediately_with_arrival_time_fallback() {
        let mut tracker = RtpTimestampTracker::new(90_000, 3_000);
        let t0 = Instant::now();
        tracker.advance_at(SSRC_A, 30_000, 4_000_000, t0);

        // Publisher reconnects with a new SSRC after a 5-second pause.
        let reconnect = tracker.advance_at(SSRC_B, 1, 0, t0 + Duration::from_secs(5));
        let next = tracker.advance_at(SSRC_B, 2, 3_000, t0 + Duration::from_millis(5_033));

        assert_eq!(
            reconnect,
            TimestampDecision::Emit {
                duration_ticks: 450_000,
                discontinuity: true,
            }
        );
        assert_eq!(
            next,
            TimestampDecision::Emit {
                duration_ticks: 3_000,
                discontinuity: false,
            }
        );
    }

    #[test]
    fn same_ssrc_sequence_reset_is_detected_after_reconnect() {
        let mut tracker = RtpTimestampTracker::new(48_000, 960);
        let t0 = Instant::now();
        tracker.advance_at(SSRC_A, 30_000, 4_000_000, t0);

        let first = tracker.advance_at(SSRC_A, 10, 3_000, t0 + Duration::from_secs(2));
        let second = tracker.advance_at(SSRC_A, 11, 3_960, t0 + Duration::from_millis(2_020));
        let next = tracker.advance_at(SSRC_A, 12, 4_920, t0 + Duration::from_millis(2_040));

        assert_eq!(first, TimestampDecision::DropReordered);
        assert_eq!(
            second,
            TimestampDecision::Emit {
                duration_ticks: 96_960,
                discontinuity: true,
            }
        );
        assert_eq!(
            next,
            TimestampDecision::Emit {
                duration_ticks: 960,
                discontinuity: false,
            }
        );
    }

    #[test]
    fn same_ssrc_short_stream_reset_confirms_on_third_packet() {
        let mut tracker = RtpTimestampTracker::new(90_000, 3_000);
        let t0 = Instant::now();
        tracker.advance_at(SSRC_A, 50, 150_000, t0);

        assert_eq!(
            tracker.advance_at(SSRC_A, 1, 3_000, t0 + Duration::from_secs(1)),
            TimestampDecision::DropReordered
        );
        assert_eq!(
            tracker.advance_at(SSRC_A, 2, 6_000, t0 + Duration::from_millis(1_033)),
            TimestampDecision::DropReordered
        );
        assert_eq!(
            tracker.advance_at(SSRC_A, 3, 9_000, t0 + Duration::from_millis(1_066)),
            TimestampDecision::Emit {
                duration_ticks: 95_940,
                discontinuity: true,
            }
        );
    }

    #[test]
    fn oversized_forward_jump_is_bounded_and_uses_arrival_delta() {
        let mut tracker = RtpTimestampTracker::new(48_000, 960);
        let t0 = Instant::now();
        tracker.advance_at(SSRC_A, 100, 10_000, t0);

        // Corrupt +10s RTP timestamp jump arriving only 20ms later.
        let jump = tracker.advance_at(
            SSRC_A,
            101,
            10_000 + 48_000 * 10,
            t0 + Duration::from_millis(20),
        );
        let next = tracker.advance_at(
            SSRC_A,
            102,
            10_000 + 48_000 * 10 + 960,
            t0 + Duration::from_millis(40),
        );

        assert_eq!(
            jump,
            TimestampDecision::Emit {
                duration_ticks: 960,
                discontinuity: true,
            }
        );
        assert_eq!(
            next,
            TimestampDecision::Emit {
                duration_ticks: 960,
                discontinuity: false,
            }
        );
    }

    #[test]
    fn arrival_fallback_caps_extreme_stalls_and_adapts_nominal_fps() {
        let mut tracker = RtpTimestampTracker::new(90_000, 3_000);
        let t0 = Instant::now();
        // Establish 60 fps cadence (1500 ticks/frame).
        tracker.advance_at(SSRC_A, 1, 0, t0);
        tracker.advance_at(SSRC_A, 2, 1_500, t0 + Duration::from_millis(17));

        // Zero-elapsed discontinuity should use observed 60 fps nominal interval.
        let reset = tracker.advance_at(SSRC_A, 3, 500, t0 + Duration::from_millis(17));
        assert_eq!(
            reset,
            TimestampDecision::Emit {
                duration_ticks: 1_500,
                discontinuity: true,
            }
        );

        // Multi-minute stall should be capped at MAX_FALLBACK_DELTA_SECS (30s).
        let stalled = tracker.advance_at(SSRC_B, 1, 0, t0 + Duration::from_secs(120));
        assert_eq!(
            stalled,
            TimestampDecision::Emit {
                duration_ticks: 90_000 * MAX_FALLBACK_DELTA_SECS,
                discontinuity: true,
            }
        );
    }

    #[test]
    fn identical_timestamp_on_advancing_sequence_is_not_discontinuity() {
        let mut tracker = RtpTimestampTracker::new(90_000, 3_000);
        let t0 = Instant::now();
        tracker.advance_at(SSRC_A, 10, 90_000, t0);

        let same_ts = tracker.advance_at(SSRC_A, 11, 90_000, t0 + Duration::from_millis(1));
        assert_eq!(
            same_ts,
            TimestampDecision::Emit {
                duration_ticks: 3_000,
                discontinuity: false,
            }
        );
    }
}
