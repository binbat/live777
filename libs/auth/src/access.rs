use std::borrow::Cow;

use axum::{extract::Request, http, middleware::Next, response::Response};
use http::method::Method;
use percent_encoding::percent_decode_str;

use crate::{
    ANY_ID,
    claims::{Access, Claims},
};

pub async fn access_middleware(request: Request, next: Next) -> Response {
    let ok = match request.extensions().get::<Claims>() {
        Some(claims) => allowed(claims, request.method(), request.uri().path()),
        None => false,
    };

    if !ok {
        return Response::builder()
            .status(http::StatusCode::FORBIDDEN)
            .body("Don't permission".into())
            .unwrap();
    }

    next.run(request).await
}

fn decoded_segment(segment: &str) -> Option<Cow<'_, str>> {
    percent_decode_str(segment).decode_utf8().ok()
}

fn stream_path_matches(path: &str, prefix: &str, id: &str) -> bool {
    let Some(stream) = path.strip_prefix(prefix) else {
        return false;
    };
    !stream.is_empty()
        && !stream.contains('/')
        && decoded_segment(stream).is_some_and(|stream| stream.as_ref() == id)
}

fn node_pinned_path_matches(path: &str, prefix: &str, id: &str) -> bool {
    let Some((alias, stream)) = path
        .strip_prefix(prefix)
        .and_then(|rest| rest.split_once('/'))
    else {
        return false;
    };
    !alias.is_empty()
        && !stream.is_empty()
        && !stream.contains('/')
        && decoded_segment(alias).is_some()
        && decoded_segment(stream).is_some_and(|stream| stream.as_ref() == id)
}

fn session_path_matches(path: &str, id: &str, layer: bool) -> bool {
    let Some((stream, session)) = path
        .strip_prefix("/session/")
        .and_then(|rest| rest.split_once('/'))
    else {
        return false;
    };
    let session = if layer {
        let Some(session) = session.strip_suffix("/layer") else {
            return false;
        };
        session
    } else {
        session
    };
    !stream.is_empty()
        && !session.is_empty()
        && !session.contains('/')
        && decoded_segment(session).is_some()
        && decoded_segment(stream).is_some_and(|stream| stream.as_ref() == id)
}

fn cascade_intent_path_matches(path: &str, id: &str, recording: bool) -> bool {
    let Some((stream, destination)) = path
        .strip_prefix("/api/cascades/")
        .and_then(|rest| rest.split_once('/'))
    else {
        return false;
    };
    let destination = if recording {
        let Some(destination) = destination.strip_suffix("/recording") else {
            return false;
        };
        destination
    } else {
        destination
    };
    !stream.is_empty()
        && !destination.is_empty()
        && !destination.contains('/')
        && decoded_segment(destination).is_some()
        && decoded_segment(stream).is_some_and(|stream| stream.as_ref() == id)
}

fn cable_path_matches(path: &str, id: &str) -> bool {
    let Some((stream, label)) = path
        .strip_prefix("/api/streams/")
        .and_then(|rest| rest.split_once("/cables/"))
    else {
        return false;
    };
    let Some(label) = label.strip_suffix("/messages") else {
        return false;
    };
    !stream.is_empty()
        && !stream.contains('/')
        && !label.is_empty()
        && !label.contains('/')
        && decoded_segment(label).is_some()
        && decoded_segment(stream).is_some_and(|stream| stream.as_ref() == id)
}

fn record_object_path_matches(path: &str, id: &str) -> bool {
    let Some(path) = path.strip_prefix("/api/record/object/") else {
        return false;
    };
    decoded_segment(path).is_some_and(|decoded| {
        if decoded.contains('\\') || decoded.contains('\0') {
            return false;
        }
        let mut segments = decoded.split('/');
        let Some(first) = segments.next() else {
            return false;
        };
        if first.is_empty() || first == "." || first == ".." || first != id {
            return false;
        }
        let mut has_object_segment = false;
        for seg in segments {
            if seg.is_empty() || seg == "." || seg == ".." {
                return false;
            }
            has_object_segment = true;
        }
        has_object_segment
    })
}

fn allowed(claims: &Claims, method: &Method, path: &str) -> bool {
    match (claims.id.as_str(), method, path) {
        (id, &Method::GET, path) if stream_path_matches(path, "/api/streams/", id) => true,
        // Allow Liveman auto-record APIs for JWT with specific id
        (id, method, path) if stream_path_matches(path, "/api/record/", id) => match *method {
            Method::POST => Access::from(claims.mode).x,
            Method::GET => Access::from(claims.mode).r,
            Method::DELETE => Access::from(claims.mode).x,
            _ => false,
        },
        (id, &Method::DELETE, path) if stream_path_matches(path, "/api/streams/", id) => {
            Access::from(claims.mode).x
        }
        (id, &Method::POST, path) if stream_path_matches(path, "/whip/", id) => {
            Access::from(claims.mode).w
        }
        // Node-pinned Liveman WHIP: `/api/whip/{alias}/{stream}`.
        (id, &Method::POST, path) if node_pinned_path_matches(path, "/api/whip/", id) => {
            Access::from(claims.mode).w
        }
        (id, &Method::POST, path) if stream_path_matches(path, "/whep/", id) => {
            Access::from(claims.mode).r
        }
        // Node-pinned Liveman WHEP: `/api/whep/{alias}/{stream}`.
        (id, &Method::POST, path) if node_pinned_path_matches(path, "/api/whep/", id) => {
            Access::from(claims.mode).r
        }
        // Session trickle ICE (`PATCH`), teardown (`DELETE`), and WHEP
        // subscriber mute (`POST`). Non-management tokens additionally
        // need to own the session; that check uses the authenticated
        // principal at the route handler.
        (id, method, path) if session_path_matches(path, id, false) => {
            let access = Access::from(claims.mode);
            match *method {
                Method::PATCH | Method::DELETE => access.r || access.w || access.x,
                Method::POST => access.r || access.x,
                _ => false,
            }
        }
        // WHEP Simulcast/SVC layer selection extension
        // (`urn:ietf:params:whep:ext:core:layer`).
        (id, method, path) if session_path_matches(path, id, true) => {
            let access = Access::from(claims.mode);
            matches!(*method, Method::GET | Method::POST | Method::DELETE) && (access.r || access.x)
        }
        (id, &Method::POST, path) if stream_path_matches(path, "/api/cascade/", id) => {
            Access::from(claims.mode).x
        }
        (id, &Method::PUT, path) if cascade_intent_path_matches(path, id, false) => {
            Access::from(claims.mode).x
        }
        (id, &Method::DELETE, path) if cascade_intent_path_matches(path, id, true) => {
            Access::from(claims.mode).x
        }
        // Cable messages: both directions need the `x` scope. POST
        // injects into peers; the GET exposes every peer's messages
        // towards the publisher — traffic a plain WHEP subscriber
        // (scope `r`) could never see — so read access is an
        // operator/API-server capability too, not a viewer one.
        (id, method, path) if cable_path_matches(path, id) => match *method {
            Method::POST => Access::from(claims.mode).x,
            Method::GET => Access::from(claims.mode).x,
            _ => false,
        },
        (id, &Method::POST, path) if stream_path_matches(path, "/api/targets/", id) => {
            Access::from(claims.mode).x
        }
        (id, &Method::DELETE, path) if stream_path_matches(path, "/api/targets/", id) => {
            Access::from(claims.mode).x
        }
        (id, &Method::GET, path) if stream_path_matches(path, "/api/targets/", id) => {
            Access::from(claims.mode).r
        }
        // Playback entries are per-stream: a stream-scoped token may list
        // its own stream's recordings. The all-streams list stays
        // wildcard-only.
        (id, &Method::GET, path) if stream_path_matches(path, "/api/playback/", id) => {
            Access::from(claims.mode).r
        }
        // Recording objects live under `{stream}/{ts}/...`, so a
        // stream-scoped token may read its own stream's objects. With a
        // custom `base_dir` the first path segment is not the stream name
        // and only a wildcard token passes.
        (id, &Method::GET, path) if record_object_path_matches(path, id) => {
            Access::from(claims.mode).r
        }
        (id, _, _) if id == ANY_ID => true,
        (id, &Method::POST, path) if path == "/token" && id == ANY_ID => {
            Access::from(claims.mode).r
                && Access::from(claims.mode).w
                && Access::from(claims.mode).x
        }
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const R: u8 = 4;
    const X: u8 = 1;

    fn claims(id: &str, mode: u8) -> Claims {
        Claims {
            id: id.to_string(),
            exp: 0,
            mode,
            sub: None,
        }
    }

    #[test]
    fn playback_entries_allow_stream_scoped_read() {
        assert!(allowed(
            &claims("cam1", R),
            &Method::GET,
            "/api/playback/cam1"
        ));
        assert!(!allowed(
            &claims("cam1", R),
            &Method::GET,
            "/api/playback/cam2"
        ));
        // The all-streams list stays wildcard-only.
        assert!(!allowed(&claims("cam1", R), &Method::GET, "/api/playback"));
        // The read scope is required.
        assert!(!allowed(
            &claims("cam1", 0),
            &Method::GET,
            "/api/playback/cam1"
        ));
    }

    #[test]
    fn record_objects_allow_stream_scoped_read() {
        assert!(allowed(
            &claims("cam1", R),
            &Method::GET,
            "/api/record/object/cam1/1/manifest.mpd"
        ));
        assert!(allowed(
            &claims("cam1", R),
            &Method::GET,
            "/api/record/object/cam1/1/v_init.m4s"
        ));
        assert!(!allowed(
            &claims("cam1", R),
            &Method::GET,
            "/api/record/object/cam2/1/manifest.mpd"
        ));
        // With a custom base_dir the first path segment is not the stream
        // name, so a stream-scoped token no longer matches.
        assert!(!allowed(
            &claims("cam1", R),
            &Method::GET,
            "/api/record/object/web-0/2025/05/05/manifest.mpd"
        ));
        // Writes stay out of reach even for a full-scope stream token.
        assert!(!allowed(
            &claims("cam1", 7),
            &Method::DELETE,
            "/api/record/object/cam1/1/manifest.mpd"
        ));
    }

    #[test]
    fn wildcard_token_keeps_full_access() {
        assert!(allowed(
            &claims(ANY_ID, 0),
            &Method::GET,
            "/api/playback/cam1"
        ));
        assert!(allowed(&claims(ANY_ID, 0), &Method::GET, "/api/playback"));
        assert!(allowed(
            &claims(ANY_ID, 0),
            &Method::GET,
            "/api/record/object/cam1/1/manifest.mpd"
        ));
        assert!(allowed(
            &claims(ANY_ID, 0),
            &Method::DELETE,
            "/api/recordings"
        ));
    }

    #[test]
    fn existing_per_id_rules_unchanged() {
        // Record start: POST/DELETE need x, GET needs r.
        assert!(allowed(
            &claims("cam1", X),
            &Method::POST,
            "/api/record/cam1"
        ));
        assert!(!allowed(
            &claims("cam1", R),
            &Method::POST,
            "/api/record/cam1"
        ));
        assert!(allowed(
            &claims("cam1", R),
            &Method::GET,
            "/api/record/cam1"
        ));
        assert!(allowed(
            &claims("cam1", X),
            &Method::DELETE,
            "/api/record/cam1"
        ));
        // The recordings index sync surface stays wildcard-only.
        assert!(!allowed(
            &claims("cam1", R),
            &Method::GET,
            "/api/recordings"
        ));
        assert!(!allowed(
            &claims("cam1", X),
            &Method::DELETE,
            "/api/recordings"
        ));
        // WHIP publish needs w, WHEP subscribe needs r.
        assert!(allowed(&claims("cam1", 2), &Method::POST, "/whip/cam1"));
        assert!(allowed(&claims("cam1", R), &Method::POST, "/whep/cam1"));
        assert!(!allowed(&claims("cam1", X), &Method::POST, "/whep/cam1"));
    }

    #[test]
    fn node_pinned_whip_and_whep_allow_stream_scoped_tokens() {
        const W: u8 = 2;

        // Node-pinned WHIP requires write scope on the exact stream.
        assert!(allowed(
            &claims("cam1", W),
            &Method::POST,
            "/api/whip/edge0/cam1"
        ));
        for mode in [R, X, 0] {
            assert!(!allowed(
                &claims("cam1", mode),
                &Method::POST,
                "/api/whip/edge0/cam1"
            ));
        }
        assert!(!allowed(
            &claims("cam1", W),
            &Method::POST,
            "/api/whip/edge0/cam2"
        ));
        assert!(!allowed(
            &claims("cam1", W),
            &Method::POST,
            "/api/whip//cam1"
        ));
        assert!(!allowed(
            &claims("cam1", W),
            &Method::POST,
            "/api/whip/edge0/cam1/extra"
        ));
        assert!(!allowed(
            &claims("cam1", W),
            &Method::GET,
            "/api/whip/edge0/cam1"
        ));

        // Node-pinned WHEP requires read scope on the exact stream.
        assert!(allowed(
            &claims("cam1", R),
            &Method::POST,
            "/api/whep/edge0/cam1"
        ));
        for mode in [W, X, 0] {
            assert!(!allowed(
                &claims("cam1", mode),
                &Method::POST,
                "/api/whep/edge0/cam1"
            ));
        }
        assert!(!allowed(
            &claims("cam1", R),
            &Method::POST,
            "/api/whep/edge0/cam2"
        ));
        assert!(!allowed(
            &claims("cam1", R),
            &Method::POST,
            "/api/whep//cam1"
        ));
        assert!(!allowed(
            &claims("cam1", R),
            &Method::POST,
            "/api/whep/edge0/cam1/extra"
        ));
        assert!(!allowed(
            &claims("cam1", R),
            &Method::DELETE,
            "/api/whep/edge0/cam1"
        ));
    }

    #[test]
    fn session_and_layer_routes_enforce_stream_and_scope() {
        const W: u8 = 2;

        // PATCH/DELETE allow read, write, or management on the exact stream session.
        for method in [Method::PATCH, Method::DELETE] {
            assert!(allowed(&claims("cam1", R), &method, "/session/cam1/s1"));
            assert!(allowed(&claims("cam1", W), &method, "/session/cam1/s1"));
            assert!(allowed(&claims("cam1", X), &method, "/session/cam1/s1"));
            assert!(!allowed(&claims("cam1", 0), &method, "/session/cam1/s1"));
            assert!(!allowed(&claims("cam1", R), &method, "/session/cam2/s1"));
            assert!(!allowed(&claims("cam1", W), &method, "/session/cam1/"));
        }

        // POST (subscriber mute) requires read or management scope.
        assert!(allowed(
            &claims("cam1", R),
            &Method::POST,
            "/session/cam1/s1"
        ));
        assert!(allowed(
            &claims("cam1", X),
            &Method::POST,
            "/session/cam1/s1"
        ));
        for mode in [W, 0] {
            assert!(!allowed(
                &claims("cam1", mode),
                &Method::POST,
                "/session/cam1/s1"
            ));
        }
        assert!(!allowed(
            &claims("cam1", R),
            &Method::POST,
            "/session/cam2/s1"
        ));
        assert!(!allowed(
            &claims("cam1", 7),
            &Method::GET,
            "/session/cam1/s1"
        ));

        // Simulcast/SVC layer selection requires read or management scope.
        for method in [Method::GET, Method::POST, Method::DELETE] {
            assert!(allowed(
                &claims("cam1", R),
                &method,
                "/session/cam1/s1/layer"
            ));
            assert!(allowed(
                &claims("cam1", X),
                &method,
                "/session/cam1/s1/layer"
            ));
            for mode in [W, 0] {
                assert!(!allowed(
                    &claims("cam1", mode),
                    &method,
                    "/session/cam1/s1/layer"
                ));
            }
            assert!(!allowed(
                &claims("cam1", R),
                &method,
                "/session/cam2/s1/layer"
            ));
            assert!(!allowed(
                &claims("cam1", R),
                &method,
                "/session/cam1//layer"
            ));
            assert!(!allowed(
                &claims("cam1", R),
                &method,
                "/session/cam1/s1/layer/extra"
            ));
        }
        assert!(!allowed(
            &claims("cam1", R),
            &Method::PATCH,
            "/session/cam1/s1/layer"
        ));
    }

    #[test]
    fn stream_paths_match_decoded_route_parameters() {
        const W: u8 = 2;

        for path in ["/whip/%63am1", "/api/whip/edge0/%63am1"] {
            assert!(allowed(&claims("cam1", W), &Method::POST, path));
            assert!(!allowed(&claims("%63am1", W), &Method::POST, path));
        }
        for path in ["/whep/%63am1", "/api/whep/edge0/%63am1"] {
            assert!(allowed(&claims("cam1", R), &Method::POST, path));
            assert!(!allowed(&claims("%63am1", R), &Method::POST, path));
        }
        for path in ["/session/%63am1/s1", "/session/%63am1/s1/layer"] {
            assert!(allowed(&claims("cam1", R), &Method::DELETE, path));
            assert!(!allowed(&claims("%63am1", R), &Method::DELETE, path));
        }
        assert!(allowed(
            &claims("cam1", R),
            &Method::GET,
            "/api/record/object/%63am1/1/manifest.mpd"
        ));
        assert!(!allowed(
            &claims("%63am1", R),
            &Method::GET,
            "/api/record/object/%63am1/1/manifest.mpd"
        ));
        assert!(allowed(
            &claims("cam1", R),
            &Method::GET,
            "/api/record/object/cam1%2Ffoo/1/manifest.mpd"
        ));
        assert!(!allowed(
            &claims("cam1/foo", R),
            &Method::GET,
            "/api/record/object/cam1%2Ffoo/1/manifest.mpd"
        ));
        for traversal in [
            "/api/record/object/cam1/%2e%2e/cam2/1/manifest.mpd",
            "/api/record/object/cam1/../cam2/1/manifest.mpd",
            "/api/record/object/cam1%2F..%2Fcam2/1/manifest.mpd",
            "/api/record/object/cam1/./1/manifest.mpd",
            "/api/record/object/cam1//1/manifest.mpd",
            "/api/record/object/cam1/",
            "/api/record/object/cam1",
            "/api/record/object/cam1%5C..%5Ccam2/1/manifest.mpd",
        ] {
            assert!(
                !allowed(&claims("cam1", R), &Method::GET, traversal),
                "expected traversal path to be rejected: {traversal}"
            );
        }
        assert!(allowed(
            &claims("cam1", X),
            &Method::POST,
            "/api/streams/%63am1/cables/control/messages"
        ));
        assert!(!allowed(
            &claims("%63am1", X),
            &Method::POST,
            "/api/streams/%63am1/cables/control/messages"
        ));
        assert!(allowed(
            &claims("摄像头", R),
            &Method::POST,
            "/whep/%E6%91%84%E5%83%8F%E5%A4%B4"
        ));
        assert!(allowed(
            &claims("%63am1", R),
            &Method::POST,
            "/whep/%2563am1"
        ));
        assert!(!allowed(&claims("%FF", R), &Method::POST, "/whep/%FF"));
    }

    #[test]
    fn cascade_intent_routes_require_management_scope_and_matching_stream() {
        const R: u8 = 4;
        const W: u8 = 2;
        const X: u8 = 1;

        assert!(allowed(
            &claims("room 1", X),
            &Method::PUT,
            "/api/cascades/room%201/edge%200"
        ));
        assert!(allowed(
            &claims("room 1", X),
            &Method::DELETE,
            "/api/cascades/room%201/edge%200/recording"
        ));
        for mode in [R, W, 0] {
            assert!(!allowed(
                &claims("room", mode),
                &Method::PUT,
                "/api/cascades/room/edge0"
            ));
            assert!(!allowed(
                &claims("room", mode),
                &Method::DELETE,
                "/api/cascades/room/edge0/recording"
            ));
        }
        assert!(!allowed(
            &claims("room", X),
            &Method::PUT,
            "/api/cascades/other/edge0"
        ));
        assert!(!allowed(
            &claims("room", X),
            &Method::PUT,
            "/api/cascades/room/"
        ));
        assert!(!allowed(
            &claims("room", X),
            &Method::PUT,
            "/api/cascades/room/edge0/extra"
        ));
        assert!(!allowed(
            &claims("room", X),
            &Method::DELETE,
            "/api/cascades/room/edge0"
        ));
        assert!(allowed(
            &claims("*", X),
            &Method::PUT,
            "/api/cascades/other/edge0"
        ));
    }
}
