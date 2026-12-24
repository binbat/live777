use std::{
    process::{Child, Command, Stdio},
    sync::Mutex,
};

use anyhow::{Result, anyhow};
use clap::ValueEnum;
use rtc::{
    peer_connection::configuration::media_engine::*,
    rtp_transceiver::rtp_sender::{RTCPFeedback, RTCRtpCodec, RtpCodecKind},
};

#[derive(Copy, Debug, Clone, PartialEq, Eq, PartialOrd, Ord, ValueEnum)]
pub enum Codec {
    Vp8,
    Vp9,
    H264,
    H265,
    AV1,
    Opus,
    G722,
    PCMU,
    PCMA,
}

impl From<Codec> for RTCRtpCodec {
    fn from(val: Codec) -> Self {
        let video_rtcp_feedback = vec![
            RTCPFeedback::default()
                .with_typ("goog-remb".to_owned())
                .with_parameter("".to_owned()),
            RTCPFeedback::default()
                .with_typ("transport-cc".to_owned())
                .with_parameter("".to_owned()),
            RTCPFeedback::default()
                .with_typ("ccm".to_owned())
                .with_parameter("fir".to_owned()),
            RTCPFeedback::default()
                .with_typ("nack".to_owned())
                .with_parameter("".to_owned()),
            RTCPFeedback::default()
                .with_typ("nack".to_owned())
                .with_parameter("pli".to_owned()),
        ];
        match val {
            Codec::Vp8 => RTCRtpCodec::default()
                .with_mime_type(MIME_TYPE_VP8.to_owned())
                .with_clock_rate(90000)
                .with_channels(0)
                .with_sdp_fmtp_line("".to_owned())
                .with_rtcp_feedback(video_rtcp_feedback),
            Codec::Vp9 => RTCRtpCodec::default()
                .with_mime_type(MIME_TYPE_VP9.to_owned())
                .with_clock_rate(90000)
                .with_channels(0)
                .with_sdp_fmtp_line("profile-id=0".to_owned())
                .with_rtcp_feedback(video_rtcp_feedback),
            Codec::H264 => RTCRtpCodec::default()
                .with_mime_type(MIME_TYPE_H264.to_owned())
                .with_clock_rate(90000)
                .with_channels(0)
                .with_sdp_fmtp_line(
                    "level-asymmetry-allowed=1;packetization-mode=1;profile-level-id=42001f"
                        .to_owned(),
                )
                .with_rtcp_feedback(video_rtcp_feedback),
            Codec::H265 => RTCRtpCodec::default()
                .with_mime_type(MIME_TYPE_HEVC.to_owned())
                .with_clock_rate(90000)
                .with_channels(0)
                .with_sdp_fmtp_line("".to_owned())
                .with_rtcp_feedback(video_rtcp_feedback),
            Codec::AV1 => RTCRtpCodec::default()
                .with_mime_type(MIME_TYPE_AV1.to_owned())
                .with_clock_rate(90000)
                .with_channels(0)
                .with_sdp_fmtp_line("profile-id=0".to_owned())
                .with_rtcp_feedback(video_rtcp_feedback),
            Codec::Opus => RTCRtpCodec::default()
                .with_mime_type(MIME_TYPE_OPUS.to_owned())
                .with_clock_rate(48000)
                .with_channels(2)
                .with_sdp_fmtp_line("minptime=10;useinbandfec=1".to_owned())
                .with_rtcp_feedback(vec![]),
            Codec::G722 => RTCRtpCodec::default()
                .with_mime_type(MIME_TYPE_G722.to_owned())
                .with_clock_rate(8000)
                .with_channels(0)
                .with_sdp_fmtp_line("".to_owned())
                .with_rtcp_feedback(vec![]),
            Codec::PCMU => RTCRtpCodec::default()
                .with_mime_type(MIME_TYPE_PCMU.to_owned())
                .with_clock_rate(8000)
                .with_channels(0)
                .with_sdp_fmtp_line("".to_owned())
                .with_rtcp_feedback(vec![]),
            Codec::PCMA => RTCRtpCodec::default()
                .with_mime_type(MIME_TYPE_PCMA.to_owned())
                .with_clock_rate(8000)
                .with_channels(0)
                .with_sdp_fmtp_line("".to_owned())
                .with_rtcp_feedback(vec![]),
        }
    }
}

impl Codec {
    /// Return the canonical CLI/SDP codec name for this codec.
    ///
    /// This is the inverse of [`codec_from_str`] for the canonical names; the
    /// parser also accepts the alias "HEVC" for H.265.
    pub fn as_str(&self) -> &'static str {
        match self {
            Codec::Vp8 => "VP8",
            Codec::Vp9 => "VP9",
            Codec::H264 => "H264",
            Codec::H265 => "H265",
            Codec::AV1 => "AV1",
            Codec::Opus => "OPUS",
            Codec::G722 => "G722",
            Codec::PCMU => "PCMU",
            Codec::PCMA => "PCMA",
        }
    }
}

impl std::fmt::Display for Codec {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

pub fn codec_from_str(s: &str) -> Result<Codec> {
    match s.to_uppercase().as_str() {
        "VP8" => Ok(Codec::Vp8),
        "VP9" => Ok(Codec::Vp9),
        "H264" => Ok(Codec::H264),
        "H265" | "HEVC" => Ok(Codec::H265),
        "AV1" => Ok(Codec::AV1),
        "OPUS" => Ok(Codec::Opus),
        "G722" => Ok(Codec::G722),
        "PCMU" => Ok(Codec::PCMU),
        "PCMA" => Ok(Codec::PCMA),
        _ => Err(anyhow!("Unknown codec: {}", s)),
    }
}

pub fn get_codec_type(codec: &RTCRtpCodec) -> RtpCodecKind {
    let mime_type = &codec.mime_type;
    if mime_type.starts_with("video") {
        RtpCodecKind::Video
    } else if mime_type.starts_with("audio") {
        RtpCodecKind::Audio
    } else {
        RtpCodecKind::Unspecified
    }
}

pub struct ChildGuard(Mutex<Child>);

impl ChildGuard {
    pub fn lock(&self) -> std::sync::LockResult<std::sync::MutexGuard<'_, Child>> {
        self.0.lock()
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        if let Ok(mut child) = self.0.lock() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

pub fn create_child(command: Option<String>) -> Result<Option<ChildGuard>> {
    Ok(match command {
        Some(command) => {
            #[cfg(windows)]
            let command = command.replace('\\', "/");
            let mut args = shellwords::split(&command)?;
            Some(ChildGuard(Mutex::new(
                Command::new(args.remove(0))
                    .args(args)
                    .stdin(Stdio::inherit())
                    .stdout(Stdio::inherit())
                    .stderr(Stdio::inherit())
                    .spawn()?,
            )))
        }
        None => None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn video_codecs_include_transport_cc_feedback() {
        for codec in [Codec::Vp8, Codec::Vp9, Codec::H264, Codec::H265, Codec::AV1] {
            let rtp_codec = RTCRtpCodec::from(codec);

            assert!(
                rtp_codec.rtcp_feedback.iter().any(|feedback| {
                    feedback.typ == "transport-cc" && feedback.parameter.is_empty()
                }),
                "{codec:?} missing transport-cc feedback: {:?}",
                rtp_codec.rtcp_feedback
            );
        }
    }

    #[test]
    fn codec_as_str_round_trips_through_codec_from_str() {
        for codec in [
            Codec::Vp8,
            Codec::Vp9,
            Codec::H264,
            Codec::H265,
            Codec::AV1,
            Codec::Opus,
            Codec::G722,
            Codec::PCMU,
            Codec::PCMA,
        ] {
            assert_eq!(
                codec_from_str(codec.as_str()).unwrap(),
                codec,
                "{codec:?} did not round-trip"
            );
        }
    }

    #[test]
    fn codec_from_str_accepts_hevc_alias_for_h265() {
        assert_eq!(codec_from_str("HEVC").unwrap(), Codec::H265);
        assert_eq!(codec_from_str("hevc").unwrap(), Codec::H265);
    }
}
