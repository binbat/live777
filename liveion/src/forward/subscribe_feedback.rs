//! Inbound keyframe-feedback marker for subscriber peer connections.
//!
//! `rtc` 0.22 terminates every inbound RTCP packet at the chain's trailing
//! `NoopInterceptor` unless an interceptor attaches
//! [`Attribute::DeliverToApplication`]. `SubscribeFeedbackInterceptor` sits at
//! the application-most slot (`Slot::App.wire_side(1)`) so every earlier
//! interceptor (quality stats tap, NACK responder, TWCC, RR, jitter buffer)
//! observes full compound RTCP packets before this interceptor narrows them
//! to PLI/FIR keyframe requests and marks them for delivery to the
//! subscriber's `TrackLocal` poller.

use std::collections::VecDeque;
use std::time::Instant;

use rtc::interceptor::{
    Attribute, Interceptor, Packet, StreamInfo, TaggedInterceptorEvent, TaggedPacket,
};
use rtc::sansio::Protocol;
use rtc::shared::error::Error;

use crate::forward::rtcp::RtcpMessage;

#[derive(Default)]
pub(crate) struct SubscribeFeedbackInterceptor {
    read_queue: VecDeque<TaggedPacket>,
    write_queue: VecDeque<TaggedPacket>,
}

impl SubscribeFeedbackInterceptor {
    pub(crate) fn new() -> Self {
        Self::default()
    }
}

impl Protocol<TaggedPacket, TaggedPacket, TaggedInterceptorEvent> for SubscribeFeedbackInterceptor {
    type Rout = TaggedPacket;
    type Wout = TaggedPacket;
    type Eout = TaggedInterceptorEvent;
    type Time = Instant;
    type Error = Error;

    fn handle_read(&mut self, mut msg: TaggedPacket) -> Result<(), Error> {
        if let Packet::Rtcp(ref packets) = msg.message.packet {
            let keyframe_packets: Vec<_> = packets
                .iter()
                .filter(|pkt| RtcpMessage::from_keyframe_packet(pkt.as_ref()).is_some())
                .map(|pkt| pkt.cloned())
                .collect();
            if !keyframe_packets.is_empty() {
                msg.message.packet = Packet::Rtcp(keyframe_packets);
                msg.message.add(Attribute::DeliverToApplication);
            }
        }
        self.read_queue.push_back(msg);
        Ok(())
    }

    fn poll_read(&mut self) -> Option<TaggedPacket> {
        self.read_queue.pop_front()
    }

    fn handle_write(&mut self, msg: TaggedPacket) -> Result<(), Error> {
        self.write_queue.push_back(msg);
        Ok(())
    }

    fn poll_write(&mut self) -> Option<TaggedPacket> {
        self.write_queue.pop_front()
    }

    fn handle_event(&mut self, _evt: TaggedInterceptorEvent) -> Result<(), Error> {
        Ok(())
    }

    fn poll_event(&mut self) -> Option<TaggedInterceptorEvent> {
        None
    }

    fn handle_timeout(&mut self, _now: Instant) -> Result<(), Error> {
        Ok(())
    }

    fn poll_timeout(&mut self) -> Option<Instant> {
        None
    }

    fn close(&mut self, _now: Instant) -> Result<(), Error> {
        self.read_queue.clear();
        self.write_queue.clear();
        Ok(())
    }
}

impl Interceptor for SubscribeFeedbackInterceptor {
    fn bind_local_stream(&mut self, _info: &StreamInfo) {}
    fn unbind_local_stream(&mut self, _info: &StreamInfo) {}
    fn bind_remote_stream(&mut self, _info: &StreamInfo) {}
    fn unbind_remote_stream(&mut self, _info: &StreamInfo) {}
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::forward::rtcp::build_fir_packet;
    use rtc::interceptor::{AttributedPacket, Registry, Slot};
    use rtc::rtcp::payload_feedbacks::picture_loss_indication::PictureLossIndication;
    use rtc::rtcp::receiver_report::ReceiverReport;
    use rtc::rtcp::transport_feedbacks::transport_layer_cc::TransportLayerCc;
    use rtc::rtcp::transport_feedbacks::transport_layer_nack::TransportLayerNack;
    use rtc::shared::TransportContext;
    use std::sync::{Arc, Mutex};

    struct RecordingObserver {
        seen_counts: Arc<Mutex<Vec<usize>>>,
        read_queue: VecDeque<TaggedPacket>,
        write_queue: VecDeque<TaggedPacket>,
    }

    impl Protocol<TaggedPacket, TaggedPacket, TaggedInterceptorEvent> for RecordingObserver {
        type Rout = TaggedPacket;
        type Wout = TaggedPacket;
        type Eout = TaggedInterceptorEvent;
        type Time = Instant;
        type Error = Error;

        fn handle_read(&mut self, msg: TaggedPacket) -> Result<(), Error> {
            if let Packet::Rtcp(ref packets) = msg.message.packet {
                self.seen_counts.lock().unwrap().push(packets.len());
            }
            self.read_queue.push_back(msg);
            Ok(())
        }

        fn poll_read(&mut self) -> Option<TaggedPacket> {
            self.read_queue.pop_front()
        }

        fn handle_write(&mut self, msg: TaggedPacket) -> Result<(), Error> {
            self.write_queue.push_back(msg);
            Ok(())
        }

        fn poll_write(&mut self) -> Option<TaggedPacket> {
            self.write_queue.pop_front()
        }

        fn handle_event(&mut self, _evt: TaggedInterceptorEvent) -> Result<(), Error> {
            Ok(())
        }

        fn poll_event(&mut self) -> Option<TaggedInterceptorEvent> {
            None
        }

        fn handle_timeout(&mut self, _now: Instant) -> Result<(), Error> {
            Ok(())
        }

        fn poll_timeout(&mut self) -> Option<Instant> {
            None
        }

        fn close(&mut self, _now: Instant) -> Result<(), Error> {
            self.read_queue.clear();
            self.write_queue.clear();
            Ok(())
        }
    }

    impl Interceptor for RecordingObserver {
        fn bind_local_stream(&mut self, _info: &StreamInfo) {}
        fn unbind_local_stream(&mut self, _info: &StreamInfo) {}
        fn bind_remote_stream(&mut self, _info: &StreamInfo) {}
        fn unbind_remote_stream(&mut self, _info: &StreamInfo) {}
    }

    fn tagged_rtcp(packets: Vec<Box<dyn rtc::rtcp::packet::Packet>>) -> TaggedPacket {
        TaggedPacket::new(
            Instant::now(),
            TransportContext::default(),
            AttributedPacket::new(Packet::Rtcp(packets)),
        )
    }

    #[test]
    fn marks_only_pli_and_fir_for_application_delivery() {
        let mut chain = Registry::new()
            .with(Slot::App.wire_side(1), SubscribeFeedbackInterceptor::new())
            .build()
            .unwrap();

        chain
            .handle_read(tagged_rtcp(vec![Box::new(
                PictureLossIndication::default()
                    .with_sender_ssrc(1)
                    .with_media_ssrc(2),
            )]))
            .unwrap();
        let pli = chain.poll_read().expect("PLI must reach the application");
        assert!(pli.message.has(&Attribute::DeliverToApplication));
        assert!(matches!(&pli.message.packet, Packet::Rtcp(pkts) if pkts.len() == 1));

        chain
            .handle_read(tagged_rtcp(vec![Box::new(build_fir_packet(2, 1))]))
            .unwrap();
        let fir = chain.poll_read().expect("FIR must reach the application");
        assert!(fir.message.has(&Attribute::DeliverToApplication));
        assert!(matches!(&fir.message.packet, Packet::Rtcp(pkts) if pkts.len() == 1));

        for non_keyframe in [
            vec![Box::new(ReceiverReport::default()) as Box<dyn rtc::rtcp::packet::Packet>],
            vec![Box::new(TransportLayerCc::default())],
            vec![Box::new(TransportLayerNack::default())],
        ] {
            chain.handle_read(tagged_rtcp(non_keyframe)).unwrap();
            assert!(
                chain.poll_read().is_none(),
                "non-keyframe RTCP must remain terminated by NoopInterceptor"
            );
        }
    }

    #[test]
    fn earlier_slots_observe_full_compound_rtcp_before_filtering() {
        let seen_counts = Arc::new(Mutex::new(Vec::new()));
        let mut chain = Registry::new()
            .with(
                Slot::ReceiverReport,
                RecordingObserver {
                    seen_counts: seen_counts.clone(),
                    read_queue: VecDeque::new(),
                    write_queue: VecDeque::new(),
                },
            )
            .with(Slot::App.wire_side(1), SubscribeFeedbackInterceptor::new())
            .build()
            .unwrap();

        chain
            .handle_read(tagged_rtcp(vec![
                Box::new(ReceiverReport::default()),
                Box::new(
                    PictureLossIndication::default()
                        .with_sender_ssrc(1)
                        .with_media_ssrc(2),
                ),
            ]))
            .unwrap();

        // Lower slot saw the intact [RR, PLI] compound packet.
        assert_eq!(*seen_counts.lock().unwrap(), vec![2]);

        // Chain output contains only [PLI], marked DeliverToApplication.
        let out = chain
            .poll_read()
            .expect("compound packet with PLI must deliver PLI");
        assert!(out.message.has(&Attribute::DeliverToApplication));
        match out.message.packet {
            Packet::Rtcp(packets) => {
                assert_eq!(packets.len(), 1);
                assert!(
                    packets[0]
                        .as_any()
                        .downcast_ref::<PictureLossIndication>()
                        .is_some()
                );
            }
            _ => panic!("expected RTCP packet"),
        }
    }
}
