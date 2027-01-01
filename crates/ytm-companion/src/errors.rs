//! The original's error catalogue (spec §13.2) and the fastify-compatible JSON
//! envelope it produced.
//!
//! Every defined API error is rendered as
//! `{"statusCode":N,"code":"CODE","error":"Reason","message":"..."}`; errors that
//! are not in the catalogue and have no status or a 5xx status collapse into
//! `{"statusCode":500,"error":"Internal Server Error","message":"An internal server error occurred"}`,
//! exactly like the original's `setErrorHandler`.

use std::fmt;

use serde_json::{Map, Value, json};

/// A structured API error (`@fastify/error` equivalent).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ApiError {
    /// The machine-readable error code carried in the JSON body (`INVALID_VOLUME`, …).
    pub code: &'static str,
    /// The human-readable message carried in the JSON body.
    pub message: String,
    /// HTTP status code.
    pub status: u16,
}

impl ApiError {
    fn new(code: &'static str, message: impl Into<String>, status: u16) -> Self {
        Self { code, message: message.into(), status }
    }

    /// `INVALID_VOLUME` (400).
    pub fn invalid_volume(volume: f64) -> Self {
        Self::new(
            "INVALID_VOLUME",
            format!("Cannot set the volume to '{}'", crate::util::js_number(volume)),
            400,
        )
    }

    /// `INVALID_REPEAT_MODE` (400).
    pub fn invalid_repeat_mode(mode: f64) -> Self {
        Self::new(
            "INVALID_REPEAT_MODE",
            format!("Repeat mode '{}' is not supported", crate::util::js_number(mode)),
            400,
        )
    }

    /// `INVALID_SEEK_POSITION` (400).
    pub fn invalid_seek_position(position: f64) -> Self {
        Self::new(
            "INVALID_SEEK_POSITION",
            format!("Cannot seek to position '{}'", crate::util::js_number(position)),
            400,
        )
    }

    /// `INVALID_QUEUE_INDEX` (400).
    pub fn invalid_queue_index(index: f64) -> Self {
        Self::new(
            "INVALID_QUEUE_INDEX",
            format!("The current queue has no item at index {}", crate::util::js_number(index)),
            400,
        )
    }

    /// `INVALID_CHANGE_REQUEST` (400).
    pub fn invalid_change_request() -> Self {
        Self::new("INVALID_CHANGE_REQUEST", "Provide a 'videoId', a 'playlistId', or both", 400)
    }

    /// `INVALID_QUEUE_ADD_REQUEST` (400).
    pub fn invalid_queue_add_request() -> Self {
        Self::new("INVALID_QUEUE_ADD_REQUEST", "Provide a 'videoId' or a 'playlistId'", 400)
    }

    /// `UNAUTHENTICATED` (401): the Socket.IO handshake rejection.
    pub fn unauthenticated() -> Self {
        Self::new("UNAUTHENTICATED", "Missing or invalid authentication credentials", 401)
    }

    /// `AUTHORIZATION_DISABLED` (403).
    pub fn authorization_disabled() -> Self {
        Self::new(
            "AUTHORIZATION_DISABLED",
            "Authorization requests are not accepted by this server",
            403,
        )
    }

    /// `AUTHORIZATION_INVALID` (400).
    pub fn authorization_invalid() -> Self {
        Self::new("AUTHORIZATION_INVALID", "The authorization request is not valid", 400)
    }

    /// `AUTHORIZATION_TIME_OUT` (504).
    pub fn authorization_time_out() -> Self {
        Self::new("AUTHORIZATION_TIME_OUT", "The authorization request took too long", 504)
    }

    /// `AUTHORIZATION_DENIED` (403).
    pub fn authorization_denied() -> Self {
        Self::new("AUTHORIZATION_DENIED", "The user denied the authorization request", 403)
    }

    /// `AUTHORIZATION_TOO_MANY` (503).
    pub fn authorization_too_many() -> Self {
        Self::new(
            "AUTHORIZATION_TOO_MANY",
            "The server already has the maximum number of authorization requests open",
            503,
        )
    }

    /// `YOUTUBE_MUSIC_UNVAILABLE` (503); defined by the original, never thrown.
    pub fn youtube_music_unavailable() -> Self {
        Self::new("YOUTUBE_MUSIC_UNVAILABLE", "YouTube Music is not available right now", 503)
    }

    /// `YOUTUBE_MUSIC_TIME_OUT` (504).
    pub fn youtube_music_time_out() -> Self {
        Self::new("YOUTUBE_MUSIC_TIME_OUT", "YouTube Music did not answer in time", 504)
    }

    /// The JSON body the original produced for a defined API error.
    ///
    /// Key order is `statusCode`, `code`, `error`, `message` (fast-json-stringify's
    /// error serializer), and the reason phrase comes from the status code.
    pub fn body(&self) -> Value {
        let mut body = Map::new();
        body.insert("statusCode".into(), json!(self.status));
        body.insert("code".into(), json!(self.code));
        body.insert("error".into(), json!(reason_phrase(self.status)));
        body.insert("message".into(), json!(self.message));
        Value::Object(body)
    }

    /// HTTP status for this error.
    pub fn status(&self) -> u16 {
        self.status
    }
}

impl fmt::Display for ApiError {
    /// Socket.IO's connect middleware turns the error into `e.to_string()`; that is
    /// the `message` alone (`Missing or invalid authentication credentials`).
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for ApiError {}

/// HTTP reason phrases for the statuses the companion API uses.
pub(crate) fn reason_phrase(status: u16) -> &'static str {
    match status {
        200 => "OK",
        204 => "No Content",
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        413 => "Payload Too Large",
        415 => "Unsupported Media Type",
        429 => "Too Many Requests",
        500 => "Internal Server Error",
        503 => "Service Unavailable",
        504 => "Gateway Timeout",
        _ => "Error",
    }
}

/// Statuses that are *not* in the defined catalogue could not leak their details.
///
/// Mirrors `isDefinedAPIError`: a defined code passes through with its status,
/// anything else with no status or a 5xx status becomes the generic 500.
#[cfg(test)]
pub(crate) fn is_defined_code(code: &str) -> bool {
    matches!(
        code,
        "INVALID_VOLUME"
            | "INVALID_REPEAT_MODE"
            | "INVALID_SEEK_POSITION"
            | "INVALID_QUEUE_INDEX"
            | "INVALID_CHANGE_REQUEST"
            | "INVALID_QUEUE_ADD_REQUEST"
            | "UNAUTHENTICATED"
            | "AUTHORIZATION_DISABLED"
            | "AUTHORIZATION_INVALID"
            | "AUTHORIZATION_TIME_OUT"
            | "AUTHORIZATION_DENIED"
            | "AUTHORIZATION_TOO_MANY"
            | "YOUTUBE_MUSIC_UNVAILABLE"
            | "YOUTUBE_MUSIC_TIME_OUT"
    )
}

/// A fastify `FST_ERR_*` style error (`statusCode`, `code`, `error`, `message`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct FastifyError {
    pub status: u16,
    pub code: &'static str,
    pub message: String,
}

impl FastifyError {
    pub fn new(status: u16, code: &'static str, message: impl Into<String>) -> Self {
        Self { status, code, message: message.into() }
    }

    /// The JSON body fastify's error serializer produced (`statusCode`, `code`,
    /// `error`, `message`).
    pub fn body(&self) -> Value {
        let mut body = Map::new();
        body.insert("statusCode".into(), json!(self.status));
        body.insert("code".into(), json!(self.code));
        body.insert("error".into(), json!(reason_phrase(self.status)));
        body.insert("message".into(), json!(self.message));
        Value::Object(body)
    }
}

/// The generic 500 the original returned for undefined failures.
pub(crate) fn internal_error_body() -> Value {
    let mut body = Map::new();
    body.insert("statusCode".into(), json!(500));
    body.insert("error".into(), json!("Internal Server Error"));
    body.insert("message".into(), json!("An internal server error occurred"));
    Value::Object(body)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defined_errors_render_with_the_original_key_order() {
        let error = ApiError::invalid_volume(150.0);
        let body = error.body();
        assert_eq!(
            serde_json::to_string(&body).unwrap(),
            r#"{"statusCode":400,"code":"INVALID_VOLUME","error":"Bad Request","message":"Cannot set the volume to '150'"}"#
        );
        for error in [
            ApiError::invalid_repeat_mode(-1.0),
            ApiError::invalid_seek_position(1.5),
            ApiError::invalid_queue_index(3.0),
            ApiError::invalid_change_request(),
            ApiError::invalid_queue_add_request(),
            ApiError::unauthenticated(),
            ApiError::authorization_disabled(),
            ApiError::authorization_invalid(),
            ApiError::authorization_time_out(),
            ApiError::authorization_denied(),
            ApiError::authorization_too_many(),
            ApiError::youtube_music_unavailable(),
            ApiError::youtube_music_time_out(),
        ] {
            assert!(is_defined_code(error.code), "{} must be in the catalogue", error.code);
            let body = error.body();
            assert_eq!(body["statusCode"], json!(error.status()));
            assert_eq!(body["code"], json!(error.code));
            assert_eq!(body["error"], json!(reason_phrase(error.status())));
        }
    }

    #[test]
    fn messages_match_the_original_verbatim() {
        assert_eq!(ApiError::invalid_volume(150.0).message, "Cannot set the volume to '150'");
        assert_eq!(
            ApiError::invalid_repeat_mode(-1.0).message,
            "Repeat mode '-1' is not supported"
        );
        assert_eq!(ApiError::invalid_seek_position(9.5).message, "Cannot seek to position '9.5'");
        assert_eq!(
            ApiError::invalid_queue_index(4.0).message,
            "The current queue has no item at index 4"
        );
        assert_eq!(
            ApiError::invalid_change_request().message,
            "Provide a 'videoId', a 'playlistId', or both"
        );
        assert_eq!(
            ApiError::invalid_queue_add_request().message,
            "Provide a 'videoId' or a 'playlistId'"
        );
        assert_eq!(
            ApiError::unauthenticated().to_string(),
            "Missing or invalid authentication credentials"
        );
    }

    #[test]
    fn internal_error_body_and_defined_codes() {
        assert_eq!(
            serde_json::to_string(&internal_error_body()).unwrap(),
            r#"{"statusCode":500,"error":"Internal Server Error","message":"An internal server error occurred"}"#
        );
        assert!(is_defined_code("AUTHORIZATION_DENIED"));
        assert!(!is_defined_code("FST_ERR_VALIDATION"));
    }
}
