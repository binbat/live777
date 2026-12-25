use std::borrow::Cow;
use std::fmt::Display;

use percent_encoding::{AsciiSet, NON_ALPHANUMERIC, percent_decode_str, utf8_percent_encode};

/// RFC 3986 unreserved characters (`ALPHA / DIGIT / "-" / "." / "_" / "~"`).
/// Every other byte (including `%`, `/`, `?`, `#`, spaces, and UTF-8 bytes) is
/// percent-encoded when building single URL path segments.
const PATH_SEGMENT_ENCODE_SET: &AsciiSet = &NON_ALPHANUMERIC
    .remove(b'-')
    .remove(b'.')
    .remove(b'_')
    .remove(b'~');

pub fn encode_segment(segment: &str) -> impl Display + '_ {
    utf8_percent_encode(segment, PATH_SEGMENT_ENCODE_SET)
}

pub fn decode_segment(segment: &str) -> Option<Cow<'_, str>> {
    percent_decode_str(segment).decode_utf8().ok()
}

/// Axum router path templates (unencoded literal `{param}` placeholders).
pub mod route {
    pub const WHIP: &str = "/whip/{stream}";
    pub const WHEP: &str = "/whep/{stream}";
    pub const WHIP_WITH_NODE: &str = "/api/whip/{alias}/{stream}";
    pub const WHEP_WITH_NODE: &str = "/api/whep/{alias}/{stream}";
    pub const SESSION: &str = "/session/{stream}/{session}";
    pub const SESSION_LAYER: &str = "/session/{stream}/{session}/layer";
    pub const STREAMS: &str = "/api/streams/";
    pub const STREAM: &str = "/api/streams/{stream}";
    pub const STREAM_CABLE_MESSAGES: &str = "/api/streams/{stream}/cables/{label}/messages";
    pub const CASCADE: &str = "/api/cascade/{stream}";
    pub const CASCADE_INTENT: &str = "/api/cascades/{stream}/{destination}";
    pub const CASCADE_INTENT_RECORDING: &str = "/api/cascades/{stream}/{destination}/recording";
    pub const TARGETS: &str = "/api/targets/{stream}";
    pub const RECORD: &str = "/api/record/{stream}";
}

pub const METRICS: &str = "/metrics";
pub const METRICS_JSON: &str = "/metrics/json";
pub const INFO: &str = "/api/info";

pub fn whip(stream: &str) -> String {
    format!("/whip/{}", encode_segment(stream))
}
pub fn whep(stream: &str) -> String {
    format!("/whep/{}", encode_segment(stream))
}

pub fn whip_with_node(stream: &str, alias: &str) -> String {
    format!(
        "/api/whip/{}/{}",
        encode_segment(alias),
        encode_segment(stream)
    )
}
pub fn whep_with_node(stream: &str, alias: &str) -> String {
    format!(
        "/api/whep/{}/{}",
        encode_segment(alias),
        encode_segment(stream)
    )
}

pub fn session(stream: &str, session: &str) -> String {
    format!(
        "/session/{}/{}",
        encode_segment(stream),
        encode_segment(session)
    )
}
pub fn session_layer(stream: &str, session: &str) -> String {
    format!(
        "/session/{}/{}/layer",
        encode_segment(stream),
        encode_segment(session)
    )
}

pub fn streams(stream: &str) -> String {
    format!("/api/streams/{}", encode_segment(stream))
}

pub fn stream_cable_messages(stream: &str, label: &str) -> String {
    format!(
        "/api/streams/{}/cables/{}/messages",
        encode_segment(stream),
        encode_segment(label)
    )
}

pub fn cascade(stream: &str) -> String {
    format!("/api/cascade/{}", encode_segment(stream))
}

pub fn cascade_intent(stream: &str, destination: &str) -> String {
    format!(
        "/api/cascades/{}/{}",
        encode_segment(stream),
        encode_segment(destination)
    )
}

pub fn cascade_intent_recording(stream: &str, destination: &str) -> String {
    format!(
        "/api/cascades/{}/{}/recording",
        encode_segment(stream),
        encode_segment(destination)
    )
}

pub fn targets(stream: &str) -> String {
    format!("/api/targets/{}", encode_segment(stream))
}

pub fn streams_sse() -> &'static str {
    "/api/sse/streams"
}

pub fn record(stream: &str) -> String {
    format!("/api/record/{}", encode_segment(stream))
}

pub fn recordings() -> &'static str {
    "/api/recordings"
}

pub fn recordings_ack() -> &'static str {
    "/api/recordings"
}

pub fn recordings_delete() -> &'static str {
    "/api/recordings"
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encodes_non_unreserved_path_segments() {
        assert_eq!(whip("cam1"), "/whip/cam1");
        assert_eq!(whip("-"), "/whip/-");
        assert_eq!(whip("a_b.1~x"), "/whip/a_b.1~x");
        assert_eq!(streams(""), "/api/streams/");

        assert_eq!(whip("摄像头"), "/whip/%E6%91%84%E5%83%8F%E5%A4%B4");
        assert_eq!(whip("%63am1"), "/whip/%2563am1");
        assert_eq!(whep("room 1"), "/whep/room%201");
        assert_eq!(
            whip_with_node("a/b?c#d", "edge 0"),
            "/api/whip/edge%200/a%2Fb%3Fc%23d"
        );
        assert_eq!(
            session("摄像头", "s%1"),
            "/session/%E6%91%84%E5%83%8F%E5%A4%B4/s%251"
        );
        assert_eq!(session_layer("%63am1", "s1"), "/session/%2563am1/s1/layer");
        assert_eq!(streams("cam 1"), "/api/streams/cam%201");
        assert_eq!(
            cascade_intent("room 1", "edge 0"),
            "/api/cascades/room%201/edge%200"
        );
        assert_eq!(
            cascade_intent_recording("room 1", "edge 0"),
            "/api/cascades/room%201/edge%200/recording"
        );
    }

    #[test]
    fn decodes_path_segments_as_utf8() {
        assert_eq!(decode_segment("%63am1").unwrap(), "cam1");
        assert_eq!(decode_segment("%2563am1").unwrap(), "%63am1");
        assert_eq!(decode_segment("a%2Fb").unwrap(), "a/b");
        assert_eq!(
            decode_segment("%E6%91%84%E5%83%8F%E5%A4%B4").unwrap(),
            "摄像头"
        );
        assert!(decode_segment("%FF").is_none());
    }
}
