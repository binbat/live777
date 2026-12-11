use std::borrow::Cow;
use std::time::{Duration, Instant};

const MAX_NORMAL_DELTA_SECS: u32 = 2;
const MAX_FALLBACK_DELTA_SECS: u32 = 30;
const REORDER_WINDOW: i16 = 1_000;
const RECENT_REORDER_PACKETS: i16 = 128;
const RECENT_REORDER_WINDOW: Duration = Duration::from_millis(500);
const LARGE_JUMP_CONFIRM_PACKETS: u8 = 2;
const SMALL_JUMP_CONFIRM_PACKETS: u8 = 3;

#[derive(Debug, Clone, Copy)]
struct LastPacket {
    ssrc: u32,
    sequence: u16,
    timestamp: u32,
    received_at: Instant,
}

#[derive(Debug, Clone)]
struct PendingPacket<T> {
    payload: T,
    sequence: u16,
    timestamp: u32,
    received_at: Instant,
}

#[derive(Debug, Clone)]
struct PendingSequenceReset<T> {
    // Holds up to SMALL_JUMP_CONFIRM_PACKETS - 1 (= 2) packets until a same-SSRC
    // sequence reset is confirmed, so the leading keyframe/packet of a restarted
    // publisher is emitted in order rather than discarded.
    buffered: [Option<PendingPacket<T>>; 2],
    len: u8,
    last_sequence: u16,
    last_timestamp: u32,
    required_confirmations: u8,
}

impl<T> PendingSequenceReset<T> {
    fn new(first: PendingPacket<T>, required_confirmations: u8) -> Self {
        let last_sequence = first.sequence;
        let last_timestamp = first.timestamp;
        Self {
            buffered: [Some(first), None],
            len: 1,
            last_sequence,
            last_timestamp,
            required_confirmations,
        }
    }

    fn push(&mut self, packet: PendingPacket<T>) {
        debug_assert!((self.len as usize) < self.buffered.len());
        if let Some(slot) = self.buffered.get_mut(self.len as usize) {
            self.last_sequence = packet.sequence;
            self.last_timestamp = packet.timestamp;
            *slot = Some(packet);
            self.len = self.len.saturating_add(1);
        }
    }

    fn flush_with<'a>(
        mut self,
        ssrc: u32,
        sequence: u16,
        timestamp: u32,
        received_at: Instant,
        tail_payload: &'a T,
    ) -> AcceptedPackets<Cow<'a, T>>
    where
        T: Clone,
    {
        let mut items: [Option<AcceptedPacket<Cow<'a, T>>>; 3] = [None, None, None];
        let mut count = 0usize;
        let mut prev_seq: Option<u16> = None;

        for slot in &mut self.buffered {
            if let Some(pkt) = slot.take() {
                let is_first = prev_seq.is_none();
                let contiguous = prev_seq.is_some_and(|prev| pkt.sequence == prev.wrapping_add(1));
                prev_seq = Some(pkt.sequence);
                items[count] = Some(AcceptedPacket {
                    payload: Cow::Owned(pkt.payload),
                    ssrc,
                    sequence: pkt.sequence,
                    timestamp: pkt.timestamp,
                    received_at: pkt.received_at,
                    epoch_reset: is_first,
                    sequence_contiguous: contiguous,
                });
                count += 1;
            }
        }

        let is_first = prev_seq.is_none();
        let contiguous = prev_seq.is_some_and(|prev| sequence == prev.wrapping_add(1));
        items[count] = Some(AcceptedPacket {
            payload: Cow::Borrowed(tail_payload),
            ssrc,
            sequence,
            timestamp,
            received_at,
            epoch_reset: is_first,
            sequence_contiguous: contiguous,
        });
        count += 1;

        AcceptedPackets {
            items,
            index: 0,
            len: count,
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
pub(super) struct AcceptedPacket<P> {
    pub payload: P,
    pub ssrc: u32,
    pub sequence: u16,
    pub timestamp: u32,
    pub received_at: Instant,
    pub epoch_reset: bool,
    pub sequence_contiguous: bool,
}

pub(super) struct AcceptedPackets<P> {
    items: [Option<AcceptedPacket<P>>; 3],
    index: usize,
    len: usize,
}

impl<P> AcceptedPackets<P> {
    fn empty() -> Self {
        Self {
            items: [None, None, None],
            index: 0,
            len: 0,
        }
    }

    fn one(item: AcceptedPacket<P>) -> Self {
        Self {
            items: [Some(item), None, None],
            index: 0,
            len: 1,
        }
    }
}

impl<P> Iterator for AcceptedPackets<P> {
    type Item = AcceptedPacket<P>;

    fn next(&mut self) -> Option<Self::Item> {
        while self.index < self.len {
            let idx = self.index;
            self.index += 1;
            if let Some(item) = self.items[idx].take() {
                return Some(item);
            }
        }
        None
    }
}

/// Packet-level SSRC and RTP sequence gate that runs *before* stateful codec
/// depacketizers/assemblers.
///
/// Filtering at the packet boundary prevents late/retransmitted packets
/// (including `marker = false` fragments) from mutating in-progress codec frame
/// buffers, while buffering up to 2 candidate packets during a same-SSRC
/// sequence reset so the new epoch's leading keyframe is preserved once
/// confirmed.
#[derive(Debug)]
pub(super) struct RtpPacketGate<T> {
    last: Option<LastPacket>,
    pending_reset: Option<PendingSequenceReset<T>>,
    disconnected: bool,
    lagged: bool,
    max_delta_ticks: u32,
    recent_reorder_ticks: i32,
}

impl<T: Clone> RtpPacketGate<T> {
    pub fn new(clock_rate: u32) -> Self {
        let clock_rate = clock_rate.max(1);
        let half_sec_ticks = (clock_rate / 2).max(1).min(i32::MAX as u32) as i32;
        Self {
            last: None,
            pending_reset: None,
            disconnected: false,
            lagged: false,
            max_delta_ticks: clock_rate.saturating_mul(MAX_NORMAL_DELTA_SECS),
            recent_reorder_ticks: half_sec_ticks,
        }
    }

    /// Marks that the underlying track receiver closed while the recording task
    /// continues running. The next packet from a re-subscribed receiver is
    /// accepted immediately as a new epoch without wiping the sample clock's
    /// arrival-time reference.
    pub fn on_track_disconnect(&mut self) {
        self.pending_reset = None;
        self.lagged = false;
        if self.last.is_some() {
            self.disconnected = true;
        }
    }

    /// Marks that the broadcast receiver skipped packets due to lag.
    pub fn on_lagged(&mut self) {
        self.pending_reset = None;
        self.lagged = true;
    }

    pub fn push<'a>(
        &mut self,
        ssrc: u32,
        sequence: u16,
        timestamp: u32,
        received_at: Instant,
        payload: &'a T,
    ) -> AcceptedPackets<Cow<'a, T>> {
        let Some(last) = self.last else {
            self.last = Some(LastPacket {
                ssrc,
                sequence,
                timestamp,
                received_at,
            });
            self.pending_reset = None;
            self.disconnected = false;
            self.lagged = false;
            return AcceptedPackets::one(AcceptedPacket {
                payload: Cow::Borrowed(payload),
                ssrc,
                sequence,
                timestamp,
                received_at,
                epoch_reset: false,
                sequence_contiguous: true,
            });
        };

        // Track re-subscription or a new SSRC unambiguously starts a new RTP
        // epoch. Rebase immediately so the first keyframe is never dropped.
        if self.disconnected || ssrc != last.ssrc {
            self.last = Some(LastPacket {
                ssrc,
                sequence,
                timestamp,
                received_at,
            });
            self.pending_reset = None;
            self.disconnected = false;
            self.lagged = false;
            return AcceptedPackets::one(AcceptedPacket {
                payload: Cow::Borrowed(payload),
                ssrc,
                sequence,
                timestamp,
                received_at,
                epoch_reset: true,
                sequence_contiguous: false,
            });
        }

        let elapsed = received_at.saturating_duration_since(last.received_at);
        let sequence_delta = sequence.wrapping_sub(last.sequence) as i16;
        let max_normal_window = Duration::from_secs(u64::from(MAX_NORMAL_DELTA_SECS));

        // An in-window exact duplicate of `last` is never evidence of a new
        // epoch and must not advance a pending sequence-reset confirmation.
        if sequence_delta == 0 && timestamp == last.timestamp && elapsed <= max_normal_window {
            return AcceptedPackets::empty();
        }

        if let Some(mut pending) = self.pending_reset.take() {
            let pending_sequence_delta = sequence.wrapping_sub(pending.last_sequence) as i16;
            let pending_timestamp_delta = timestamp.wrapping_sub(pending.timestamp()) as i32;
            // When `sequence_delta > 0`, only treat the packet as continuing
            // `pending` if `pending` already stepped up to `last.sequence`
            // (`pending_sequence_delta <= sequence_delta`), so a short-stream
            // reset crossing `last.sequence` confirms its discontinuity while
            // normal forward traffic (`100 -> late 98, 99 -> 101`) discards the
            // stale candidates and continues `last`.
            let continues_pending = pending_sequence_delta > 0
                && (sequence_delta <= 0 || pending_sequence_delta <= sequence_delta)
                && pending_timestamp_delta >= 0
                && (pending_timestamp_delta as u32) <= self.max_delta_ticks;

            if continues_pending {
                let confirmations = pending.len.saturating_add(1);
                if confirmations >= pending.required_confirmations {
                    self.last = Some(LastPacket {
                        ssrc,
                        sequence,
                        timestamp,
                        received_at,
                    });
                    self.lagged = false;
                    return pending.flush_with(ssrc, sequence, timestamp, received_at, payload);
                }
                pending.push(PendingPacket {
                    payload: payload.clone(),
                    sequence,
                    timestamp,
                    received_at,
                });
                self.pending_reset = Some(pending);
                return AcceptedPackets::empty();
            }
        }

        if sequence_delta <= 0 {
            // In-band WebRTC NACK retransmissions and multipath UDP reorder
            // bursts arrive shortly after `last` with slightly older sequence
            // numbers and timestamps from the same timeline; drop them directly
            // so even a >=3-packet NACK retransmission burst cannot trigger a
            // backwards rebase.
            let behind_ticks = last.timestamp.wrapping_sub(timestamp) as i32;
            let is_recent_reordering = sequence_delta >= -RECENT_REORDER_PACKETS
                && elapsed < RECENT_REORDER_WINDOW
                && (0..=self.recent_reorder_ticks).contains(&behind_ticks);
            if is_recent_reordering {
                return AcceptedPackets::empty();
            }

            let required_confirmations = if sequence_delta < -REORDER_WINDOW {
                LARGE_JUMP_CONFIRM_PACKETS
            } else {
                SMALL_JUMP_CONFIRM_PACKETS
            };
            self.pending_reset = Some(PendingSequenceReset::new(
                PendingPacket {
                    payload: payload.clone(),
                    sequence,
                    timestamp,
                    received_at,
                },
                required_confirmations,
            ));
            return AcceptedPackets::empty();
        }

        let sequence_contiguous = !self.lagged && sequence_delta == 1;
        self.lagged = false;
        self.last = Some(LastPacket {
            ssrc,
            sequence,
            timestamp,
            received_at,
        });
        AcceptedPackets::one(AcceptedPacket {
            payload: Cow::Borrowed(payload),
            ssrc,
            sequence,
            timestamp,
            received_at,
            epoch_reset: false,
            sequence_contiguous,
        })
    }
}

impl<T> PendingSequenceReset<T> {
    fn timestamp(&self) -> u32 {
        self.last_timestamp
    }
}

#[derive(Debug, Clone, Copy)]
struct LastSample {
    ssrc: u32,
    timestamp: u32,
    received_at: Instant,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct TimestampStep {
    pub duration_ticks: u32,
    pub discontinuity: bool,
}

/// Converts accepted media frame/sample timestamps into bounded fMP4 sample
/// durations while preserving A/V sync across pauses and timeline resets.
#[derive(Debug)]
pub(super) struct SampleTimestampClock {
    last: Option<LastSample>,
    clock_rate: u32,
    nominal_ticks: u32,
    max_nominal_ticks: u32,
    max_delta_ticks: u32,
    max_fallback_ticks: u32,
}

impl SampleTimestampClock {
    pub fn new(clock_rate: u32, fallback_ticks: u32) -> Self {
        let clock_rate = clock_rate.max(1);
        let nominal_ticks = fallback_ticks.max(1);
        Self {
            last: None,
            clock_rate,
            nominal_ticks,
            // Bound single-sample cadence adaptation to >=8 fps / <=125 ms and
            // require contiguous RTP sequence numbers so lost-packet gaps do
            // not inflate the nominal frame interval.
            max_nominal_ticks: (clock_rate / 8).max(nominal_ticks),
            max_delta_ticks: clock_rate.saturating_mul(MAX_NORMAL_DELTA_SECS),
            max_fallback_ticks: clock_rate.saturating_mul(MAX_FALLBACK_DELTA_SECS),
        }
    }

    pub fn advance(
        &mut self,
        ssrc: u32,
        timestamp: u32,
        received_at: Instant,
        force_discontinuity: bool,
        contiguous: bool,
    ) -> TimestampStep {
        let Some(last) = self.last else {
            self.last = Some(LastSample {
                ssrc,
                timestamp,
                received_at,
            });
            return TimestampStep {
                duration_ticks: self.nominal_ticks,
                discontinuity: false,
            };
        };

        let elapsed = received_at.saturating_duration_since(last.received_at);

        if force_discontinuity || ssrc != last.ssrc {
            let duration_ticks = self.fallback_duration(elapsed);
            self.last = Some(LastSample {
                ssrc,
                timestamp,
                received_at,
            });
            return TimestampStep {
                duration_ticks,
                discontinuity: true,
            };
        }

        let timestamp_delta = timestamp.wrapping_sub(last.timestamp) as i32;
        if timestamp_delta > 0 && (timestamp_delta as u32) <= self.max_delta_ticks {
            let duration_ticks = timestamp_delta as u32;
            self.last = Some(LastSample {
                ssrc,
                timestamp,
                received_at,
            });
            if contiguous && duration_ticks <= self.max_nominal_ticks {
                self.nominal_ticks = duration_ticks;
            }
            return TimestampStep {
                duration_ticks,
                discontinuity: false,
            };
        }

        let duration_ticks = self.fallback_duration(elapsed);
        self.last = Some(LastSample {
            ssrc,
            timestamp,
            received_at,
        });

        // A zero delta on an advancing sequence (for example separate slices or
        // a stuck sender clock) uses a bounded fallback duration without
        // flagging a discontinuity on every sample. Backwards or oversized
        // jumps rebase as explicit discontinuities.
        TimestampStep {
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

#[derive(Debug, PartialEq, Eq)]
pub(super) struct EmittedSample<P> {
    pub payload: P,
    pub ssrc: u32,
    pub sequence: u16,
    pub timestamp: u32,
    pub step: TimestampStep,
}

pub(super) struct EmittedSamples<P> {
    items: [Option<EmittedSample<P>>; 3],
    index: usize,
    len: usize,
}

impl<P> Iterator for EmittedSamples<P> {
    type Item = EmittedSample<P>;

    fn next(&mut self) -> Option<Self::Item> {
        while self.index < self.len {
            let idx = self.index;
            self.index += 1;
            if let Some(item) = self.items[idx].take() {
                return Some(item);
            }
        }
        None
    }
}

/// Combined packet gate and sample clock for one-sample-per-packet media (such
/// as Opus audio).
#[derive(Debug)]
pub(super) struct RtpSampleTracker<T> {
    gate: RtpPacketGate<T>,
    clock: SampleTimestampClock,
}

impl<T: Clone> RtpSampleTracker<T> {
    pub fn new(clock_rate: u32, fallback_ticks: u32) -> Self {
        Self {
            gate: RtpPacketGate::new(clock_rate),
            clock: SampleTimestampClock::new(clock_rate, fallback_ticks),
        }
    }

    pub fn on_track_disconnect(&mut self) {
        self.gate.on_track_disconnect();
    }

    pub fn on_lagged(&mut self) {
        self.gate.on_lagged();
    }

    pub fn push<'a>(
        &mut self,
        ssrc: u32,
        sequence: u16,
        timestamp: u32,
        received_at: Instant,
        payload: &'a T,
    ) -> EmittedSamples<Cow<'a, T>> {
        let mut items: [Option<EmittedSample<Cow<'a, T>>>; 3] = [None, None, None];
        let mut len = 0usize;
        for accepted in self
            .gate
            .push(ssrc, sequence, timestamp, received_at, payload)
        {
            let step = self.clock.advance(
                accepted.ssrc,
                accepted.timestamp,
                accepted.received_at,
                accepted.epoch_reset,
                accepted.sequence_contiguous,
            );
            items[len] = Some(EmittedSample {
                payload: accepted.payload,
                ssrc: accepted.ssrc,
                sequence: accepted.sequence,
                timestamp: accepted.timestamp,
                step,
            });
            len += 1;
        }
        EmittedSamples {
            items,
            index: 0,
            len,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SSRC_A: u32 = 0x1111_2222;
    const SSRC_B: u32 = 0x3333_4444;

    fn steps<T: Clone>(
        tracker: &mut RtpSampleTracker<T>,
        ssrc: u32,
        sequence: u16,
        timestamp: u32,
        received_at: Instant,
        payload: &T,
    ) -> Vec<(T, TimestampStep)> {
        tracker
            .push(ssrc, sequence, timestamp, received_at, payload)
            .map(|s| (s.payload.into_owned(), s.step))
            .collect()
    }

    #[test]
    fn normal_timestamp_rollover_keeps_small_delta() {
        let mut tracker = RtpSampleTracker::new(90_000, 3_000);
        let t0 = Instant::now();
        steps(&mut tracker, SSRC_A, 10, u32::MAX - 1_499, t0, &());

        let out = steps(
            &mut tracker,
            SSRC_A,
            11,
            1_500,
            t0 + Duration::from_millis(33),
            &(),
        );

        assert_eq!(
            out,
            vec![(
                (),
                TimestampStep {
                    duration_ticks: 3_000,
                    discontinuity: false,
                }
            )]
        );
    }

    #[test]
    fn forward_sequence_with_reset_timestamp_rebases_timeline() {
        let mut tracker = RtpSampleTracker::new(90_000, 3_000);
        let t0 = Instant::now();
        steps(&mut tracker, SSRC_A, 10, 900_000, t0, &());

        let reset = steps(&mut tracker, SSRC_A, 11, 3_000, t0, &());
        let next = steps(
            &mut tracker,
            SSRC_A,
            12,
            6_000,
            t0 + Duration::from_millis(33),
            &(),
        );

        assert_eq!(
            reset,
            vec![(
                (),
                TimestampStep {
                    duration_ticks: 3_000,
                    discontinuity: true,
                }
            )]
        );
        assert_eq!(
            next,
            vec![(
                (),
                TimestampStep {
                    duration_ticks: 3_000,
                    discontinuity: false,
                }
            )]
        );
    }

    #[test]
    fn reordered_packet_is_dropped_and_does_not_move_reference() {
        let mut tracker = RtpSampleTracker::new(48_000, 960);
        let t0 = Instant::now();
        steps(&mut tracker, SSRC_A, 100, 10_000, t0, &());

        let reordered = steps(
            &mut tracker,
            SSRC_A,
            99,
            9_040,
            t0 + Duration::from_millis(5),
            &(),
        );
        let duplicate = steps(
            &mut tracker,
            SSRC_A,
            100,
            10_000,
            t0 + Duration::from_millis(10),
            &(),
        );
        let next = steps(
            &mut tracker,
            SSRC_A,
            101,
            10_960,
            t0 + Duration::from_millis(20),
            &(),
        );

        assert!(reordered.is_empty());
        assert!(duplicate.is_empty());
        assert_eq!(
            next,
            vec![(
                (),
                TimestampStep {
                    duration_ticks: 960,
                    discontinuity: false,
                }
            )]
        );
    }

    #[test]
    fn multi_packet_late_or_nack_burst_does_not_rebase_backwards() {
        let mut tracker = RtpSampleTracker::new(90_000, 3_000);
        let t0 = Instant::now();
        steps(&mut tracker, SSRC_A, 100, 100_000, t0, &());

        // Even a 4-packet consecutive NACK retransmission / reorder burst must
        // be dropped rather than rebasing backwards.
        for (i, seq) in (96u16..=99).enumerate() {
            let ts = 100_000 - u32::from(100 - seq) * 3_000;
            let at = t0 + Duration::from_millis(4 + (i as u64) * 2);
            assert!(steps(&mut tracker, SSRC_A, seq, ts, at, &()).is_empty());
        }

        let next = steps(
            &mut tracker,
            SSRC_A,
            101,
            103_000,
            t0 + Duration::from_millis(33),
            &(),
        );
        assert_eq!(
            next,
            vec![(
                (),
                TimestampStep {
                    duration_ticks: 3_000,
                    discontinuity: false,
                }
            )]
        );
    }

    #[test]
    fn ssrc_change_rebases_immediately_with_arrival_time_fallback() {
        let mut tracker = RtpSampleTracker::new(90_000, 3_000);
        let t0 = Instant::now();
        steps(&mut tracker, SSRC_A, 30_000, 4_000_000, t0, &());

        // Publisher reconnects with a new SSRC after a 5-second pause.
        let reconnect = steps(&mut tracker, SSRC_B, 1, 0, t0 + Duration::from_secs(5), &());
        let next = steps(
            &mut tracker,
            SSRC_B,
            2,
            3_000,
            t0 + Duration::from_millis(5_033),
            &(),
        );

        assert_eq!(
            reconnect,
            vec![(
                (),
                TimestampStep {
                    duration_ticks: 450_000,
                    discontinuity: true,
                }
            )]
        );
        assert_eq!(
            next,
            vec![(
                (),
                TimestampStep {
                    duration_ticks: 3_000,
                    discontinuity: false,
                }
            )]
        );
    }

    #[test]
    fn same_ssrc_sequence_reset_is_detected_and_preserves_first_sample() {
        let mut tracker = RtpSampleTracker::new(48_000, 960);
        let t0 = Instant::now();
        steps(&mut tracker, SSRC_A, 30_000, 4_000_000, t0, &"old");

        let first = steps(
            &mut tracker,
            SSRC_A,
            10,
            3_000,
            t0 + Duration::from_secs(2),
            &"first",
        );
        let second = steps(
            &mut tracker,
            SSRC_A,
            11,
            3_960,
            t0 + Duration::from_millis(2_020),
            &"second",
        );
        let next = steps(
            &mut tracker,
            SSRC_A,
            12,
            4_920,
            t0 + Duration::from_millis(2_040),
            &"third",
        );

        assert!(first.is_empty());
        assert_eq!(
            second,
            vec![
                (
                    "first",
                    TimestampStep {
                        duration_ticks: 96_000,
                        discontinuity: true,
                    }
                ),
                (
                    "second",
                    TimestampStep {
                        duration_ticks: 960,
                        discontinuity: false,
                    }
                ),
            ]
        );
        assert_eq!(
            next,
            vec![(
                "third",
                TimestampStep {
                    duration_ticks: 960,
                    discontinuity: false,
                }
            )]
        );
    }

    #[test]
    fn same_ssrc_short_stream_reset_confirms_on_third_packet_and_flushes_all() {
        let mut tracker = RtpSampleTracker::new(90_000, 3_000);
        let t0 = Instant::now();
        steps(&mut tracker, SSRC_A, 50, 150_000, t0, &0u8);

        assert!(
            steps(
                &mut tracker,
                SSRC_A,
                1,
                3_000,
                t0 + Duration::from_secs(1),
                &1u8,
            )
            .is_empty()
        );
        assert!(
            steps(
                &mut tracker,
                SSRC_A,
                2,
                6_000,
                t0 + Duration::from_millis(1_033),
                &2u8,
            )
            .is_empty()
        );
        assert_eq!(
            steps(
                &mut tracker,
                SSRC_A,
                3,
                9_000,
                t0 + Duration::from_millis(1_066),
                &3u8,
            ),
            vec![
                (
                    1,
                    TimestampStep {
                        duration_ticks: 90_000,
                        discontinuity: true,
                    }
                ),
                (
                    2,
                    TimestampStep {
                        duration_ticks: 3_000,
                        discontinuity: false,
                    }
                ),
                (
                    3,
                    TimestampStep {
                        duration_ticks: 3_000,
                        discontinuity: false,
                    }
                ),
            ]
        );
    }

    #[test]
    fn short_stream_reset_crossing_last_sequence_preserves_pause_discontinuity() {
        let mut tracker = RtpSampleTracker::new(48_000, 960);
        let t0 = Instant::now();
        steps(&mut tracker, SSRC_A, 2, 1_920, t0, &0u8);

        // Stream pauses for 5 seconds, then restarts at seq=1..=3. Even though
        // seq=3 has sequence_delta == +1 relative to last.sequence (2) and
        // timestamp_delta == 960 relative to last.timestamp (1_920), the reset
        // across last.sequence must preserve the 5-second pause duration.
        assert!(
            steps(
                &mut tracker,
                SSRC_A,
                1,
                960,
                t0 + Duration::from_secs(5),
                &1u8,
            )
            .is_empty()
        );
        assert!(
            steps(
                &mut tracker,
                SSRC_A,
                2,
                1_920,
                t0 + Duration::from_millis(5_020),
                &2u8,
            )
            .is_empty()
        );
        assert_eq!(
            steps(
                &mut tracker,
                SSRC_A,
                3,
                2_880,
                t0 + Duration::from_millis(5_040),
                &3u8,
            ),
            vec![
                (
                    1,
                    TimestampStep {
                        duration_ticks: 240_000,
                        discontinuity: true,
                    }
                ),
                (
                    2,
                    TimestampStep {
                        duration_ticks: 960,
                        discontinuity: false,
                    }
                ),
                (
                    3,
                    TimestampStep {
                        duration_ticks: 960,
                        discontinuity: false,
                    }
                ),
            ]
        );
    }

    #[test]
    fn reset_at_reorder_window_boundary_keeps_initial_confirmation_threshold() {
        let mut tracker = RtpSampleTracker::new(90_000, 3_000);
        let t0 = Instant::now();
        steps(&mut tracker, SSRC_A, 1_010, 900_000, t0, &0u8);

        // Initial jump is -1001 (< -REORDER_WINDOW), so confirmation threshold
        // is LARGE_JUMP_CONFIRM_PACKETS (2). The second packet lands at -1000
        // relative to 1_010 and must still confirm on packet 2.
        assert!(
            steps(
                &mut tracker,
                SSRC_A,
                9,
                3_000,
                t0 + Duration::from_secs(2),
                &1u8,
            )
            .is_empty()
        );
        let confirmed = steps(
            &mut tracker,
            SSRC_A,
            10,
            6_000,
            t0 + Duration::from_millis(2_033),
            &2u8,
        );
        assert_eq!(confirmed.len(), 2);
        assert_eq!(
            confirmed[0],
            (
                1,
                TimestampStep {
                    duration_ticks: 180_000,
                    discontinuity: true,
                }
            )
        );
        assert_eq!(
            confirmed[1],
            (
                2,
                TimestampStep {
                    duration_ticks: 3_000,
                    discontinuity: false,
                }
            )
        );
    }

    #[test]
    fn track_disconnect_rebases_immediately_and_preserves_pause_duration() {
        let mut tracker = RtpSampleTracker::new(90_000, 3_000);
        let t0 = Instant::now();
        steps(&mut tracker, SSRC_A, 500, 450_000, t0, &"before");

        tracker.on_track_disconnect();

        // Even if the re-subscribed track reuses SSRC_A and resets sequence to 1,
        // the first frame must be emitted immediately with the 5s pause duration.
        let resumed = steps(
            &mut tracker,
            SSRC_A,
            1,
            0,
            t0 + Duration::from_secs(5),
            &"resumed",
        );
        assert_eq!(
            resumed,
            vec![(
                "resumed",
                TimestampStep {
                    duration_ticks: 450_000,
                    discontinuity: true,
                }
            )]
        );
    }

    #[test]
    fn oversized_forward_jump_is_bounded_and_uses_arrival_delta() {
        let mut tracker = RtpSampleTracker::new(48_000, 960);
        let t0 = Instant::now();
        steps(&mut tracker, SSRC_A, 100, 10_000, t0, &());

        // Corrupt +10s RTP timestamp jump arriving only 20ms later.
        let jump = steps(
            &mut tracker,
            SSRC_A,
            101,
            10_000 + 48_000 * 10,
            t0 + Duration::from_millis(20),
            &(),
        );
        let next = steps(
            &mut tracker,
            SSRC_A,
            102,
            10_000 + 48_000 * 10 + 960,
            t0 + Duration::from_millis(40),
            &(),
        );

        assert_eq!(
            jump,
            vec![(
                (),
                TimestampStep {
                    duration_ticks: 960,
                    discontinuity: true,
                }
            )]
        );
        assert_eq!(
            next,
            vec![(
                (),
                TimestampStep {
                    duration_ticks: 960,
                    discontinuity: false,
                }
            )]
        );
    }

    #[test]
    fn arrival_fallback_caps_extreme_stalls_and_ignores_loss_gaps_for_nominal_fps() {
        let mut tracker = RtpSampleTracker::new(90_000, 3_000);
        let t0 = Instant::now();
        // Establish 60 fps cadence (1500 ticks/frame).
        steps(&mut tracker, SSRC_A, 1, 0, t0, &());
        steps(
            &mut tracker,
            SSRC_A,
            2,
            1_500,
            t0 + Duration::from_millis(17),
            &(),
        );

        // Simulate a 6-frame packet-loss gap (seq 2 -> 8, +9000 ticks): must
        // emit 9000 ticks for the gap without overwriting nominal_ticks (1500).
        let after_loss = steps(
            &mut tracker,
            SSRC_A,
            8,
            10_500,
            t0 + Duration::from_millis(117),
            &(),
        );
        assert_eq!(
            after_loss,
            vec![(
                (),
                TimestampStep {
                    duration_ticks: 9_000,
                    discontinuity: false,
                }
            )]
        );

        // Zero-elapsed discontinuity should still use observed 60 fps nominal interval.
        let reset = steps(
            &mut tracker,
            SSRC_A,
            9,
            500,
            t0 + Duration::from_millis(117),
            &(),
        );
        assert_eq!(
            reset,
            vec![(
                (),
                TimestampStep {
                    duration_ticks: 1_500,
                    discontinuity: true,
                }
            )]
        );

        // Multi-minute stall should be capped at MAX_FALLBACK_DELTA_SECS (30s).
        let stalled = steps(
            &mut tracker,
            SSRC_B,
            1,
            0,
            t0 + Duration::from_secs(120),
            &(),
        );
        assert_eq!(
            stalled,
            vec![(
                (),
                TimestampStep {
                    duration_ticks: 90_000 * MAX_FALLBACK_DELTA_SECS,
                    discontinuity: true,
                }
            )]
        );
    }

    #[test]
    fn identical_timestamp_on_advancing_sequence_is_not_discontinuity() {
        let mut tracker = RtpSampleTracker::new(90_000, 3_000);
        let t0 = Instant::now();
        steps(&mut tracker, SSRC_A, 10, 90_000, t0, &());

        let same_ts = steps(
            &mut tracker,
            SSRC_A,
            11,
            90_000,
            t0 + Duration::from_millis(1),
            &(),
        );
        assert_eq!(
            same_ts,
            vec![(
                (),
                TimestampStep {
                    duration_ticks: 3_000,
                    discontinuity: false,
                }
            )]
        );
    }
}
