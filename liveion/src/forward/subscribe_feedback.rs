//! Delivery of downstream keyframe requests to the SFU subscribe pipeline.
//!
//! rtc's interceptor chain consumes inbound RTCP unless a packet carries
//! `DeliverToApplication`. PLI/FIR are the exception to the normal
//! interceptor-owned feedback: an SFU must relay them to the original
//! publisher, including across a Live777 cascade hop.

use std::collections::VecDeque;
use std::time::Instant;

use rtc::interceptor::{Attribute, Interceptor, Packet, StreamInfo, TaggedPacket};
use rtc::rtcp::payload_feedbacks::full_intra_request::FullIntraRequest;
use rtc::rtcp::payload_feedbacks::picture_loss_indication::PictureLossIndication;
use rtc::sansio::Protocol;
use rtc::shared::error::Error;

pub(crate) struct SubscribeFeedbackInterceptor {
    read_queue: VecDeque<TaggedPacket>,
    write_queue: VecDeque<TaggedPacket>,
}

impl SubscribeFeedbackInterceptor {
    pub(crate) fn new() -> Self {
        Self {
            read_queue: VecDeque::new(),
            write_queue: VecDeque::new(),
        }
    }
}

impl Protocol<TaggedPacket, TaggedPacket, ()> for SubscribeFeedbackInterceptor {
    type Rout = TaggedPacket;
    type Wout = TaggedPacket;
    type Eout = ();
    type Time = Instant;
    type Error = Error;

    fn handle_read(&mut self, mut msg: TaggedPacket) -> Result<(), Self::Error> {
        if let Packet::Rtcp(packets) = &msg.message.packet {
            let requests = packets
                .iter()
                .filter(|packet| {
                    let any = packet.as_any();
                    any.is::<PictureLossIndication>() || any.is::<FullIntraRequest>()
                })
                .cloned()
                .collect::<Vec<_>>();
            if !requests.is_empty() {
                msg.message.packet = Packet::Rtcp(requests);
                msg.message.add(Attribute::DeliverToApplication);
            }
        }
        self.read_queue.push_back(msg);
        Ok(())
    }

    fn poll_read(&mut self) -> Option<Self::Rout> {
        self.read_queue.pop_front()
    }

    fn handle_write(&mut self, msg: TaggedPacket) -> Result<(), Self::Error> {
        self.write_queue.push_back(msg);
        Ok(())
    }

    fn poll_write(&mut self) -> Option<Self::Wout> {
        self.write_queue.pop_front()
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
    use rtc::interceptor::AttributedPacket;
    use rtc::rtcp::receiver_report::ReceiverReport;
    use rtc::shared::TransportContext;

    fn tagged(packets: Vec<Box<dyn rtc::rtcp::packet::Packet>>) -> TaggedPacket {
        TaggedPacket {
            now: Instant::now(),
            transport: TransportContext::default(),
            message: AttributedPacket::new(Packet::Rtcp(packets)),
        }
    }

    #[test]
    fn marks_only_keyframe_feedback_for_application_delivery() {
        let mut interceptor = SubscribeFeedbackInterceptor::new();
        interceptor
            .handle_read(tagged(vec![
                Box::new(ReceiverReport::default()),
                Box::new(PictureLossIndication {
                    sender_ssrc: 1,
                    media_ssrc: 2,
                }),
            ]))
            .unwrap();

        let output = interceptor.poll_read().unwrap();
        let Packet::Rtcp(ref packets) = output.message.packet else {
            panic!("expected RTCP");
        };
        assert_eq!(packets.len(), 1);
        assert!(packets[0].as_any().is::<PictureLossIndication>());
        assert!(output.message.has(&Attribute::DeliverToApplication));
    }

    struct RecordingObserver {
        saw_receiver_report: std::sync::Arc<std::sync::atomic::AtomicBool>,
        read_queue: VecDeque<TaggedPacket>,
        write_queue: VecDeque<TaggedPacket>,
    }

    impl Protocol<TaggedPacket, TaggedPacket, ()> for RecordingObserver {
        type Rout = TaggedPacket;
        type Wout = TaggedPacket;
        type Eout = ();
        type Time = Instant;
        type Error = Error;

        fn handle_read(&mut self, msg: TaggedPacket) -> Result<(), Self::Error> {
            if let Packet::Rtcp(packets) = &msg.message.packet
                && packets
                    .iter()
                    .any(|packet| packet.as_any().is::<ReceiverReport>())
            {
                self.saw_receiver_report
                    .store(true, std::sync::atomic::Ordering::Relaxed);
            }
            self.read_queue.push_back(msg);
            Ok(())
        }

        fn poll_read(&mut self) -> Option<Self::Rout> {
            self.read_queue.pop_front()
        }

        fn handle_write(&mut self, msg: TaggedPacket) -> Result<(), Self::Error> {
            self.write_queue.push_back(msg);
            Ok(())
        }

        fn poll_write(&mut self) -> Option<Self::Wout> {
            self.write_queue.pop_front()
        }
    }

    impl Interceptor for RecordingObserver {
        fn bind_local_stream(&mut self, _info: &StreamInfo) {}
        fn unbind_local_stream(&mut self, _info: &StreamInfo) {}
        fn bind_remote_stream(&mut self, _info: &StreamInfo) {}
        fn unbind_remote_stream(&mut self, _info: &StreamInfo) {}
    }

    #[test]
    fn compound_rtcp_reaches_receiver_report_slot_before_keyframe_filter() {
        use std::sync::{
            Arc,
            atomic::{AtomicBool, Ordering},
        };

        let saw_receiver_report = Arc::new(AtomicBool::new(false));
        let mut chain = rtc::interceptor::Registry::new()
            .with(
                rtc::interceptor::Slot::ReceiverReport,
                RecordingObserver {
                    saw_receiver_report: saw_receiver_report.clone(),
                    read_queue: VecDeque::new(),
                    write_queue: VecDeque::new(),
                },
            )
            .with(
                rtc::interceptor::Slot::from(20_000),
                SubscribeFeedbackInterceptor::new(),
            )
            .build();

        chain
            .handle_read(tagged(vec![
                Box::new(ReceiverReport::default()),
                Box::new(PictureLossIndication {
                    sender_ssrc: 1,
                    media_ssrc: 2,
                }),
            ]))
            .unwrap();

        assert!(saw_receiver_report.load(Ordering::Relaxed));
        let output = chain.poll_read().unwrap();
        let Packet::Rtcp(ref packets) = output.message.packet else {
            panic!("expected RTCP");
        };
        assert_eq!(packets.len(), 1);
        assert!(packets[0].as_any().is::<PictureLossIndication>());
        assert!(output.message.has(&Attribute::DeliverToApplication));
    }
}
