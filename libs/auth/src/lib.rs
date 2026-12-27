use std::collections::HashSet;

use anyhow::Error;
use headers::authorization::{Bearer, Credentials};
use http::{StatusCode, header};
use ring::digest::{Context, SHA256};

use axum::{
    extract::{Request, State},
    middleware::Next,
    response::Response,
};

use crate::claims::Claims;

pub mod access;
pub mod claims;
mod jwt;

pub const ANY_ID: &str = "*";

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct AuthPrincipal([u8; 32]);

impl AuthPrincipal {
    pub fn from_token(token: &str) -> Self {
        Self::hash_with_domain(b"token\0", token.as_bytes())
    }

    pub fn from_subject(sub: &str) -> Self {
        Self::hash_with_domain(b"jwt-sub\0", sub.as_bytes())
    }

    pub fn from_claims_or_token(claims: &Claims, raw_token: &str) -> Self {
        match claims.sub.as_deref().filter(|sub| !sub.is_empty()) {
            Some(sub) => Self::from_subject(sub),
            None => Self::from_token(raw_token),
        }
    }

    pub fn to_storage_key(&self) -> String {
        const HEX: &[u8; 16] = b"0123456789abcdef";
        let mut out = String::with_capacity(self.0.len() * 2);
        for byte in self.0 {
            out.push(HEX[(byte >> 4) as usize] as char);
            out.push(HEX[(byte & 0x0f) as usize] as char);
        }
        out
    }

    fn hash_with_domain(domain: &[u8], value: &[u8]) -> Self {
        let mut ctx = Context::new(&SHA256);
        ctx.update(domain);
        ctx.update(value);
        Self(ctx.finish().as_ref().try_into().unwrap())
    }
}

pub struct Keys {
    secret: Vec<u8>,
}

impl Keys {
    pub fn new(secret: &[u8]) -> Self {
        Self {
            secret: secret.to_vec(),
        }
    }

    pub fn token(self, claims: Claims) -> Result<String, Error> {
        jwt::encode(&claims, &self.secret)
    }
}

#[derive(Clone)]
pub struct AuthState {
    tokens: HashSet<String>,
    secret: Vec<u8>,
}

impl AuthState {
    pub fn new(secret: String, tokens: Vec<String>) -> Self {
        Self {
            tokens: tokens.into_iter().collect(),
            secret: secret.into_bytes(),
        }
    }
}

pub async fn validate_middleware(
    State(state): State<AuthState>,
    mut request: Request,
    next: Next,
) -> Response {
    let mut closure = || {
        if state.tokens.is_empty() {
            request.extensions_mut().insert(Claims {
                id: ANY_ID.to_string(),
                exp: 0,
                mode: 7,
                sub: None,
            });
            return true;
        }

        if let Some(auth_header) = request.headers().get(header::AUTHORIZATION)
            && auth_header
                .as_bytes()
                .get(.."Bearer ".len())
                .is_some_and(|scheme| scheme.eq_ignore_ascii_case(b"Bearer "))
            && let Some(bearer) = Bearer::decode(auth_header)
        {
            if state.tokens.contains(bearer.token()) {
                request
                    .extensions_mut()
                    .insert(AuthPrincipal::from_token(bearer.token()));
                request.extensions_mut().insert(Claims {
                    id: ANY_ID.to_string(),
                    exp: 0,
                    mode: 7,
                    sub: None,
                });
                return true;
            }
            if let Ok(claims) = jwt::decode(bearer.token(), &state.secret) {
                let principal = AuthPrincipal::from_claims_or_token(&claims, bearer.token());
                request.extensions_mut().insert(principal);
                request.extensions_mut().insert(claims);
                return true;
            }
        };
        false
    };

    if closure() {
        next.run(request).await
    } else {
        Response::builder()
            .status(StatusCode::UNAUTHORIZED)
            .body(axum::body::Body::default())
            .unwrap()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn claims(exp: u64, sub: Option<&str>) -> Claims {
        Claims {
            id: "cam1".to_string(),
            exp,
            mode: 4,
            sub: sub.map(str::to_string),
        }
    }

    #[test]
    fn principal_derives_from_non_empty_subject_with_domain_separation() {
        let a_v1 = claims(2_000_000_000, Some("viewer-a"));
        let a_v2 = claims(2_000_000_600, Some("viewer-a"));
        let b_v1 = claims(2_000_000_000, Some("viewer-b"));

        let pa1 = AuthPrincipal::from_claims_or_token(&a_v1, "tok-a1");
        let pa2 = AuthPrincipal::from_claims_or_token(&a_v2, "tok-a2");
        let pb1 = AuthPrincipal::from_claims_or_token(&b_v1, "tok-b1");

        assert_eq!(pa1, pa2);
        assert_ne!(pa1, pb1);
        assert_ne!(pa1, AuthPrincipal::from_token("viewer-a"));
    }

    #[test]
    fn principal_falls_back_to_raw_token_when_subject_absent_or_empty() {
        let none_sub = claims(2_000_000_000, None);
        let empty_sub = claims(2_000_000_000, Some(""));

        let p1 = AuthPrincipal::from_claims_or_token(&none_sub, "tok-1");
        let p2 = AuthPrincipal::from_claims_or_token(&empty_sub, "tok-2");

        assert_eq!(p1, AuthPrincipal::from_token("tok-1"));
        assert_eq!(p2, AuthPrincipal::from_token("tok-2"));
        assert_ne!(p1, p2);
    }

    #[test]
    fn principal_storage_key_is_deterministic_hex_and_domain_separated() {
        let from_sub = AuthPrincipal::from_subject("viewer-a").to_storage_key();
        let from_tok = AuthPrincipal::from_token("viewer-a").to_storage_key();

        assert_eq!(from_sub.len(), 64);
        assert_eq!(
            from_sub,
            AuthPrincipal::from_subject("viewer-a").to_storage_key()
        );
        assert!(
            from_sub
                .bytes()
                .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
        );
        assert_ne!(from_sub, from_tok);
    }

    async fn response_status(authorization: Option<&str>) -> StatusCode {
        use axum::{Router, middleware, routing::get};
        use tower::ServiceExt;

        let app = Router::new()
            .route("/", get(|| async { StatusCode::OK }))
            .layer(middleware::from_fn_with_state(
                AuthState::new("secret".into(), vec!["valid-token".into()]),
                validate_middleware,
            ));
        let mut builder = Request::builder().uri("/");
        if let Some(value) = authorization {
            builder = builder.header(header::AUTHORIZATION, value);
        }
        app.oneshot(builder.body(axum::body::Body::empty()).unwrap())
            .await
            .unwrap()
            .status()
    }

    #[tokio::test]
    async fn malformed_authorization_headers_return_unauthorized_without_panicking() {
        for value in [
            "Bearer", "Bearer ", "Basic", "Basic ", "", "Bear", "Bearer\t",
        ] {
            assert_eq!(
                response_status(Some(value)).await,
                StatusCode::UNAUTHORIZED,
                "Authorization: {value:?}"
            );
        }
    }

    #[tokio::test]
    async fn valid_static_and_jwt_tokens_remain_accepted() {
        assert_eq!(
            response_status(Some("Bearer valid-token")).await,
            StatusCode::OK
        );
        let jwt = Keys::new(b"secret").token(claims(u64::MAX, None)).unwrap();
        assert_eq!(
            response_status(Some(&format!("Bearer {jwt}"))).await,
            StatusCode::OK
        );
        assert_eq!(
            response_status(Some("Bearer wrong-token")).await,
            StatusCode::UNAUTHORIZED
        );
    }
}
