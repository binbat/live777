use std::collections::HashMap;
use std::time::{Duration, Instant};

use rtc::rtcp::packet::Packet;
use rtc::rtcp::payload_feedbacks::full_intra_request::{FirEntry, FullIntraRequest};
use rtc::rtcp::payload_feedbacks::picture_loss_indication::PictureLossIndication;
use rtc::rtcp::payload_feedbacks::slice_loss_indication::SliceLossIndication;

/// Per-subscriber minimum interval between relayed keyframe requests for the
/// same upstream source SSRC.
pub(crate) const SUBSCRIBER_KEYFRAME_RELAY_INTERVAL: Duration = Duration::from_millis(200);

/// Per-SSRC minimum interval between keyframe requests emitted toward a
/// publisher, coalescing PLI/FIR bursts across concurrent viewers.
pub(crate) const PUBLISHER_KEYFRAME_EGRESS_INTERVAL: Duration = Duration::from_millis(500);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RtcpMessage {
    FullIntraRequest,
    PictureLossIndication,
    _SliceLossIndication,
}

/// Build an RFC 5104 §4.3.1 `FullIntraRequest` packet.
///
/// The common FCI header `media_ssrc` field MUST be `0`; the target media SSRC
/// and incrementing 8-bit command sequence number live inside `fir`.
pub(crate) fn build_fir_packet(ssrc: u32, sequence_number: u8) -> FullIntraRequest {
    FullIntraRequest::default()
        .with_sender_ssrc(0)
        .with_media_ssrc(0)
        .with_fir(vec![
            FirEntry::default()
                .with_ssrc(ssrc)
                .with_sequence_number(sequence_number),
        ])
}

/// Extract target media SSRCs from a `FullIntraRequest`.
///
/// Prefers RFC 5104 `fir` entries (ignoring `0`), and falls back to the common
/// header `media_ssrc` field for legacy non-RFC-5104 senders.
#[cfg(any(test, feature = "rtsp", feature = "target-rtsp"))]
pub(crate) fn fir_target_ssrcs(fir: &FullIntraRequest) -> Vec<u32> {
    if !fir.fir.is_empty() {
        fir.fir
            .iter()
            .filter_map(|entry| (entry.ssrc != 0).then_some(entry.ssrc))
            .collect()
    } else if fir.media_ssrc != 0 {
        vec![fir.media_ssrc]
    } else {
        Vec::new()
    }
}

/// Return whether `packet` targets `expected_ssrc` (or matches all when
/// `expected_ssrc == 0`).
pub(crate) fn packet_targets_ssrc(packet: &dyn Packet, expected_ssrc: u32) -> bool {
    if expected_ssrc == 0 {
        return true;
    }
    let any = packet.as_any();
    if let Some(pli) = any.downcast_ref::<PictureLossIndication>() {
        pli.media_ssrc == expected_ssrc || pli.media_ssrc == 0
    } else if let Some(fir) = any.downcast_ref::<FullIntraRequest>() {
        if !fir.fir.is_empty() {
            fir.fir.iter().any(|entry| entry.ssrc == expected_ssrc)
        } else {
            fir.media_ssrc == expected_ssrc || fir.media_ssrc == 0
        }
    } else {
        false
    }
}

/// Per-SSRC monotonically incrementing 8-bit FIR command sequence counter.
///
/// Starts at `1` per SSRC to avoid ambiguity with receivers that initialize
/// their last-seen sequence number to `0`, then wraps `255 -> 0 -> 1`.
#[derive(Debug, Default)]
pub(crate) struct FirSequenceTracker {
    next_by_ssrc: HashMap<u32, u8>,
}

impl FirSequenceTracker {
    pub(crate) fn next(&mut self, ssrc: u32) -> u8 {
        let entry = self.next_by_ssrc.entry(ssrc).or_insert(1);
        let seq = *entry;
        *entry = entry.wrapping_add(1);
        seq
    }
}

/// Per-subscriber keyframe relay throttle keyed by the currently bound
/// upstream `source_ssrc`. Switching to a new `source_ssrc` (layer switch or
/// publisher replacement) is allowed immediately.
#[derive(Debug, Default)]
pub(crate) struct SubscriberKeyframeThrottle {
    last: Option<(u32, Instant)>,
}

impl SubscriberKeyframeThrottle {
    pub(crate) fn allow_and_record(
        &mut self,
        source_ssrc: u32,
        now: Instant,
        min_interval: Duration,
    ) -> bool {
        if source_ssrc == 0 {
            return false;
        }
        if let Some((prev_ssrc, prev_at)) = self.last
            && prev_ssrc == source_ssrc
            && now.saturating_duration_since(prev_at) < min_interval
        {
            return false;
        }
        self.last = Some((source_ssrc, now));
        true
    }
}

/// Per-SSRC publisher egress throttle for keyframe requests (PLI and FIR).
///
/// Checking and recording are split so failed or unmatched writes never arm the
/// cooldown window.
#[derive(Debug, Default)]
pub(crate) struct PublisherKeyframeThrottle {
    last_by_ssrc: HashMap<u32, Instant>,
}

impl PublisherKeyframeThrottle {
    pub(crate) fn should_allow(&self, ssrc: u32, now: Instant, min_interval: Duration) -> bool {
        match self.last_by_ssrc.get(&ssrc) {
            Some(prev_at) => now.saturating_duration_since(*prev_at) >= min_interval,
            None => true,
        }
    }

    pub(crate) fn record_sent(&mut self, ssrc: u32, now: Instant) {
        self.last_by_ssrc.insert(ssrc, now);
    }
}

impl RtcpMessage {
    pub(crate) fn from_keyframe_packet(packet: &dyn Packet) -> Option<Self> {
        let any = packet.as_any();
        if any.downcast_ref::<FullIntraRequest>().is_some() {
            Some(RtcpMessage::FullIntraRequest)
        } else if any.downcast_ref::<PictureLossIndication>().is_some() {
            Some(RtcpMessage::PictureLossIndication)
        } else {
            None
        }
    }

    pub(crate) fn _from_rtcp_packet(packet: Box<dyn Packet + Send + Sync>) -> Option<Self> {
        if let Some(msg) = Self::from_keyframe_packet(packet.as_ref()) {
            return Some(msg);
        }
        if packet
            .as_any()
            .downcast_ref::<SliceLossIndication>()
            .is_some()
        {
            return Some(RtcpMessage::_SliceLossIndication);
        }
        None
    }

    pub(crate) fn to_rtcp_packet_with_fir_seq(
        self,
        ssrc: u32,
        fir_seq: u8,
    ) -> Box<dyn Packet + Send + Sync> {
        match self {
            RtcpMessage::FullIntraRequest => Box::new(build_fir_packet(ssrc, fir_seq)),
            RtcpMessage::PictureLossIndication => Box::new(
                PictureLossIndication::default()
                    .with_sender_ssrc(0)
                    .with_media_ssrc(ssrc),
            ),
            RtcpMessage::_SliceLossIndication => Box::new({
                let mut packet = SliceLossIndication::default();
                packet.sender_ssrc = 0;
                packet.media_ssrc = ssrc;
                packet
            }),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rtc::rtcp::payload_feedbacks::receiver_estimated_maximum_bitrate::ReceiverEstimatedMaximumBitrate;
    use rtc::rtcp::receiver_report::ReceiverReport;
    use rtc::rtcp::transport_feedbacks::transport_layer_cc::TransportLayerCc;
    use rtc::shared::marshal::{Marshal, Unmarshal};

    #[test]
    fn bridge_accepts_keyframe_feedback() {
        assert!(matches!(
            RtcpMessage::_from_rtcp_packet(Box::new(
                PictureLossIndication::default()
                    .with_sender_ssrc(1)
                    .with_media_ssrc(2)
            )),
            Some(RtcpMessage::PictureLossIndication)
        ));
        assert!(matches!(
            RtcpMessage::_from_rtcp_packet(Box::new(
                FullIntraRequest::default()
                    .with_sender_ssrc(1)
                    .with_media_ssrc(0)
                    .with_fir(vec![
                        FirEntry::default().with_ssrc(2).with_sequence_number(1)
                    ])
            )),
            Some(RtcpMessage::FullIntraRequest)
        ));
        assert!(matches!(
            RtcpMessage::_from_rtcp_packet(Box::new({
                let mut packet = SliceLossIndication::default();
                packet.sender_ssrc = 1;
                packet.media_ssrc = 2;
                packet
            })),
            Some(RtcpMessage::_SliceLossIndication)
        ));
    }

    #[test]
    fn keyframe_packet_filter_accepts_only_pli_and_fir() {
        assert_eq!(
            RtcpMessage::from_keyframe_packet(
                &PictureLossIndication::default()
                    .with_sender_ssrc(1)
                    .with_media_ssrc(2)
            ),
            Some(RtcpMessage::PictureLossIndication)
        );
        assert_eq!(
            RtcpMessage::from_keyframe_packet(&build_fir_packet(2, 7)),
            Some(RtcpMessage::FullIntraRequest)
        );
        assert_eq!(
            RtcpMessage::from_keyframe_packet(&SliceLossIndication::default()),
            None
        );
        assert_eq!(
            RtcpMessage::from_keyframe_packet(&TransportLayerCc::default()),
            None
        );
        assert_eq!(
            RtcpMessage::from_keyframe_packet(&ReceiverReport::default()),
            None
        );
    }

    #[test]
    fn bridge_rejects_path_specific_bandwidth_feedback() {
        assert!(
            RtcpMessage::_from_rtcp_packet(Box::new(TransportLayerCc::default())).is_none(),
            "downstream TWCC is path-specific and must not be bridged to the publisher"
        );
        assert!(
            RtcpMessage::_from_rtcp_packet(Box::new(ReceiverEstimatedMaximumBitrate::default()))
                .is_none(),
            "downstream REMB is path-specific and must not be bridged to the publisher"
        );
        assert!(
            RtcpMessage::_from_rtcp_packet(Box::new(ReceiverReport::default())).is_none(),
            "downstream RR is path-specific and must not be bridged to the publisher"
        );
    }

    #[test]
    fn build_fir_packet_follows_rfc5104_and_round_trips() {
        let packet = RtcpMessage::FullIntraRequest.to_rtcp_packet_with_fir_seq(0x1234_5678, 9);
        let fir = packet
            .as_any()
            .downcast_ref::<FullIntraRequest>()
            .expect("expected FullIntraRequest");
        assert_eq!(fir.sender_ssrc, 0);
        assert_eq!(fir.media_ssrc, 0);
        assert_eq!(
            fir.fir,
            vec![
                FirEntry::default()
                    .with_ssrc(0x1234_5678)
                    .with_sequence_number(9)
            ]
        );
        assert_eq!(fir.destination_ssrc(), vec![0x1234_5678]);

        let raw = fir.marshal().expect("marshal FIR");
        let mut cursor = raw;
        let decoded = FullIntraRequest::unmarshal(&mut cursor).expect("unmarshal FIR");
        assert_eq!(decoded, *fir);
    }

    #[test]
    fn fir_sequence_tracker_is_per_ssrc_and_wraps() {
        let mut tracker = FirSequenceTracker::default();
        assert_eq!(tracker.next(10), 1);
        assert_eq!(tracker.next(20), 1);
        assert_eq!(tracker.next(10), 2);
        for expected in 3..=255u8 {
            assert_eq!(tracker.next(10), expected);
        }
        assert_eq!(tracker.next(10), 0);
        assert_eq!(tracker.next(10), 1);
        assert_eq!(tracker.next(20), 2);
    }

    #[test]
    fn fir_target_ssrcs_and_matching_handle_rfc5104_and_legacy() {
        let rfc5104 = FullIntraRequest::default()
            .with_media_ssrc(0)
            .with_fir(vec![
                FirEntry::default().with_ssrc(0).with_sequence_number(1),
                FirEntry::default().with_ssrc(111).with_sequence_number(2),
                FirEntry::default().with_ssrc(222).with_sequence_number(3),
            ]);
        assert_eq!(fir_target_ssrcs(&rfc5104), vec![111, 222]);
        assert!(packet_targets_ssrc(&rfc5104, 111));
        assert!(packet_targets_ssrc(&rfc5104, 222));
        assert!(!packet_targets_ssrc(&rfc5104, 333));
        assert!(packet_targets_ssrc(&rfc5104, 0));

        let legacy = FullIntraRequest::default()
            .with_media_ssrc(444)
            .with_fir(vec![]);
        assert_eq!(fir_target_ssrcs(&legacy), vec![444]);
        assert!(packet_targets_ssrc(&legacy, 444));
        assert!(!packet_targets_ssrc(&legacy, 555));

        let empty = FullIntraRequest::default()
            .with_media_ssrc(0)
            .with_fir(vec![]);
        assert!(fir_target_ssrcs(&empty).is_empty());
        assert!(packet_targets_ssrc(&empty, 444));

        let pli = PictureLossIndication::default().with_media_ssrc(777);
        assert!(packet_targets_ssrc(&pli, 777));
        assert!(!packet_targets_ssrc(&pli, 888));
        assert!(packet_targets_ssrc(&pli, 0));
    }

    #[test]
    fn subscriber_throttle_gates_same_ssrc_and_allows_switch() {
        let mut throttle = SubscriberKeyframeThrottle::default();
        let t0 = Instant::now();
        assert!(!throttle.allow_and_record(0, t0, SUBSCRIBER_KEYFRAME_RELAY_INTERVAL));
        assert!(throttle.allow_and_record(100, t0, SUBSCRIBER_KEYFRAME_RELAY_INTERVAL));
        assert!(!throttle.allow_and_record(
            100,
            t0 + Duration::from_millis(199),
            SUBSCRIBER_KEYFRAME_RELAY_INTERVAL
        ));
        // Switching source SSRC is allowed immediately.
        assert!(throttle.allow_and_record(
            200,
            t0 + Duration::from_millis(50),
            SUBSCRIBER_KEYFRAME_RELAY_INTERVAL
        ));
        assert!(throttle.allow_and_record(
            200,
            t0 + Duration::from_millis(250),
            SUBSCRIBER_KEYFRAME_RELAY_INTERVAL
        ));
    }

    #[test]
    fn publisher_throttle_is_per_ssrc_and_arms_only_on_record() {
        let mut throttle = PublisherKeyframeThrottle::default();
        let t0 = Instant::now();
        assert!(throttle.should_allow(100, t0, PUBLISHER_KEYFRAME_EGRESS_INTERVAL));
        // Checking without recording does not arm the cooldown.
        assert!(throttle.should_allow(
            100,
            t0 + Duration::from_millis(10),
            PUBLISHER_KEYFRAME_EGRESS_INTERVAL
        ));

        throttle.record_sent(100, t0);
        assert!(!throttle.should_allow(
            100,
            t0 + Duration::from_millis(499),
            PUBLISHER_KEYFRAME_EGRESS_INTERVAL
        ));
        assert!(throttle.should_allow(
            200,
            t0 + Duration::from_millis(10),
            PUBLISHER_KEYFRAME_EGRESS_INTERVAL
        ));
        assert!(throttle.should_allow(
            100,
            t0 + Duration::from_millis(500),
            PUBLISHER_KEYFRAME_EGRESS_INTERVAL
        ));
    }
}
