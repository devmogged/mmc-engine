use axum::http::HeaderMap;
use std::collections::HashSet;
use subtle::ConstantTimeEq;

pub enum SecurityCheckResult {
    Allowed { token_in_sec_ws: bool },
    Denied(&'static str),
}

pub fn check_auth<S: std::hash::BuildHasher>(
    headers: &HeaderMap,
    configured_secret: &str,
    allowed_origins: &HashSet<String, S>,
) -> SecurityCheckResult {
    if let Some(auth_val) = headers.get(axum::http::header::AUTHORIZATION)
        && let Ok(auth_str) = auth_val.to_str()
        && let Some(token) = auth_str.strip_prefix("Bearer ")
    {
        let token = token.trim();
        return if is_valid_secret(token, configured_secret) {
            SecurityCheckResult::Allowed {
                token_in_sec_ws: false,
            }
        } else {
            SecurityCheckResult::Denied("Invalid API key")
        };
    }

    if let Some(ws_proto_val) = headers.get("sec-websocket-protocol")
        && let Ok(ws_proto_str) = ws_proto_val.to_str()
        && let Some(token) = ws_proto_str.strip_prefix("minecraft-v1,")
    {
        let token = token.trim();
        let is_origin_allowed = headers
            .get(axum::http::header::ORIGIN)
            .and_then(|v| v.to_str().ok())
            .is_some_and(|origin| {
                !origin.is_empty()
                    && (allowed_origins.contains(origin) || allowed_origins.contains("*"))
            });

        if !is_origin_allowed {
            return SecurityCheckResult::Denied("Origin Not Allowed");
        }

        return if is_valid_secret(token, configured_secret) {
            SecurityCheckResult::Allowed {
                token_in_sec_ws: true,
            }
        } else {
            SecurityCheckResult::Denied("Invalid API key")
        };
    }

    SecurityCheckResult::Denied("Missing API key")
}

#[must_use]
pub fn is_valid_secret(supplied: &str, configured: &str) -> bool {
    if supplied.is_empty() || supplied.len() != configured.len() {
        return false;
    }
    supplied.as_bytes().ct_eq(configured.as_bytes()).into()
}
