//! Request validation and command mapping (spec §13.2, F244–F256).
//!
//! The original validated bodies with TypeBox schemas compiled by Ajv (fastify's
//! defaults: `coerceTypes: "array"`, `allErrors: false`). Ajv coerces scalars, reports
//! one error per failing object branch, but reports every `anyOf` branch error, which
//! is why an invalid `/command` body produces the long comma-separated message. This
//! module reproduces those messages verbatim, including coercion, so clients that
//! parse the message keep working.
//!
//! After validation the command is mapped to [`ytm_core::Command`] with the original's
//! runtime checks (`INVALID_VOLUME`, `INVALID_SEEK_POSITION`, …). Two conversions are
//! necessarily lossy because the core model is typed:
//!
//! * a fractional `setVolume` is rounded to the nearest whole percent (`u8`);
//! * fractional queue indices/positions are truncated toward zero (`usize`).
//!
//! A `changeVideo` request with only a `playlistId` becomes
//! [`ytm_core::NavigateTarget`] with an empty `video_id`, because the core type has no
//! way to say "absent video": treat an empty `video_id` as absent.

use serde_json::Value;
use ytm_core::command::QueueAddRequest;
use ytm_core::{Command, NavigateTarget, PlayerState, RepeatMode};

use crate::errors::ApiError;
use crate::util::js_number;

/// `appId` pattern, verbatim from the TypeBox schema.
pub(crate) const APP_ID_PATTERN: &str = r"^[a-z0-9_\-]{2,32}$";
/// `appName` pattern, verbatim from the TypeBox schema.
pub(crate) const APP_NAME_PATTERN: &str = r"^[\w\W]{2,48}$";
/// `appVersion` pattern, verbatim from the TypeBox schema (SemVer 2.0.0).
pub(crate) const APP_VERSION_PATTERN: &str = r"^(0|[1-9]\d*)\.(0|[1-9]\d*)\.(0|[1-9]\d*)(?:-((?:0|[1-9]\d*|\d*[a-zA-Z-][0-9a-zA-Z-]*)(?:\.(?:0|[1-9]\d*|\d*[a-zA-Z-][0-9a-zA-Z-]*))*))?(?:\+([0-9a-zA-Z-]+(?:\.[0-9a-zA-Z-]+)*))?$";
/// `code` pattern, verbatim from the TypeBox schema.
pub(crate) const AUTH_CODE_PATTERN: &str = "^[0-9]{4}$";

/// A validated `POST /api/v1/auth/requestcode` body.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RequestCodeBody {
    pub app_id: String,
    pub app_name: String,
    pub app_version: String,
}

/// A validated `POST /api/v1/auth/request` body.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RequestTokenBody {
    pub app_id: String,
    pub code: String,
}

/// A schema-validated `POST /api/v1/command` request, before runtime checks.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum CommandRequest {
    PlayPause,
    Play,
    Pause,
    VolumeUp,
    VolumeDown,
    SetVolume(f64),
    Mute,
    Unmute,
    SeekTo(f64),
    Next,
    Previous,
    RepeatMode(f64),
    Shuffle,
    PlayQueueIndex(f64),
    ChangeVideo { video_id: Option<String>, playlist_id: Option<String> },
    ToggleLike,
    ToggleDislike,
    QueueAdd { video_id: Option<String>, playlist_id: Option<String>, index: f64 },
    QueueRemove(f64),
    QueueMove { from_index: f64, to_index: f64 },
}

/// Data shape of one `/command` union branch.
#[derive(Clone, Copy)]
enum DataSchema {
    None,
    Number { min: f64, max: Option<f64> },
    RepeatMode,
    ChangeVideo,
    QueueAdd,
    QueueMove,
}

/// The union, in the original's declaration order (order is observable in error messages).
const BRANCHES: [(&str, DataSchema); 20] = [
    ("playPause", DataSchema::None),
    ("play", DataSchema::None),
    ("pause", DataSchema::None),
    ("volumeUp", DataSchema::None),
    ("volumeDown", DataSchema::None),
    ("setVolume", DataSchema::Number { min: 0.0, max: Some(100.0) }),
    ("mute", DataSchema::None),
    ("unmute", DataSchema::None),
    ("seekTo", DataSchema::Number { min: 0.0, max: None }),
    ("next", DataSchema::None),
    ("previous", DataSchema::None),
    ("repeatMode", DataSchema::RepeatMode),
    ("shuffle", DataSchema::None),
    ("playQueueIndex", DataSchema::Number { min: 0.0, max: None }),
    ("changeVideo", DataSchema::ChangeVideo),
    ("toggleLike", DataSchema::None),
    ("toggleDislike", DataSchema::None),
    ("queueAdd", DataSchema::QueueAdd),
    ("queueRemove", DataSchema::Number { min: 0.0, max: None }),
    ("queueMove", DataSchema::QueueMove),
];

const REPEAT_MODES: [f64; 4] = [-1.0, 0.0, 1.0, 2.0];

/// Validates `POST /api/v1/auth/requestcode`; `Err` is the Ajv message.
pub(crate) fn validate_request_code(body: &Value) -> Result<RequestCodeBody, String> {
    let object = body.as_object().ok_or_else(|| "body must be object".to_string())?;
    for required in ["appId", "appName", "appVersion"] {
        if object.get(required).is_none() {
            return Err(format!("body must have required property '{required}'"));
        }
    }
    let app_id = validate_pattern(object.get("appId"), "appId", APP_ID_PATTERN)?;
    let app_name = validate_pattern(object.get("appName"), "appName", APP_NAME_PATTERN)?;
    let app_version =
        validate_pattern(object.get("appVersion"), "appVersion", APP_VERSION_PATTERN)?;
    Ok(RequestCodeBody { app_id, app_name, app_version })
}

/// Validates `POST /api/v1/auth/request`; `Err` is the Ajv message.
pub(crate) fn validate_request_token(body: &Value) -> Result<RequestTokenBody, String> {
    let object = body.as_object().ok_or_else(|| "body must be object".to_string())?;
    for required in ["appId", "code"] {
        if object.get(required).is_none() {
            return Err(format!("body must have required property '{required}'"));
        }
    }
    let app_id = validate_pattern(object.get("appId"), "appId", APP_ID_PATTERN)?;
    let code = validate_pattern(object.get("code"), "code", AUTH_CODE_PATTERN)?;
    Ok(RequestTokenBody { app_id, code })
}

fn validate_pattern(
    value: Option<&Value>,
    property: &str,
    pattern: &str,
) -> Result<String, String> {
    let coerced = coerce_string(value.expect("required properties were checked"))
        .ok_or_else(|| format!("body/{property} must be string"))?;
    if !matches_pattern(&coerced, pattern) {
        return Err(format!("body/{property} must match pattern \"{pattern}\""));
    }
    Ok(coerced)
}

fn matches_pattern(value: &str, pattern: &str) -> bool {
    if pattern == APP_ID_PATTERN {
        let len = value.chars().count();
        (2..=32).contains(&len)
            && value
                .chars()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_' || c == '-')
    } else if pattern == APP_NAME_PATTERN {
        let len: usize = value.encode_utf16().count();
        (2..=48).contains(&len)
    } else if pattern == APP_VERSION_PATTERN {
        is_semver(value)
    } else if pattern == AUTH_CODE_PATTERN {
        value.len() == 4 && value.bytes().all(|byte| byte.is_ascii_digit())
    } else {
        false
    }
}

/// SemVer 2.0.0 validation, equivalent to the original's `appVersion` pattern.
pub(crate) fn is_semver(value: &str) -> bool {
    let (rest, build) = match value.split_once('+') {
        Some((rest, build)) => (rest, Some(build)),
        None => (value, None),
    };
    // A second '+' or an empty build is invalid.
    if build.is_some_and(|build| build.contains('+')) {
        return false;
    }
    let (version, prerelease) = match rest.split_once('-') {
        Some((version, prerelease)) => (version, Some(prerelease)),
        None => (rest, None),
    };
    let mut parts = version.split('.');
    let (Some(major), Some(minor), Some(patch), None) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        return false;
    };
    if ![major, minor, patch].into_iter().all(is_numeric_identifier) {
        return false;
    }
    if let Some(prerelease) = prerelease {
        if prerelease.is_empty() {
            return false;
        }
        for identifier in prerelease.split('.') {
            if identifier.is_empty() {
                return false;
            }
            if identifier.bytes().all(|byte| byte.is_ascii_digit()) {
                if !is_numeric_identifier(identifier) {
                    return false;
                }
            } else {
                let valid =
                    identifier.bytes().all(|byte| byte.is_ascii_alphanumeric() || byte == b'-');
                let has_letter_or_hyphen =
                    identifier.bytes().any(|byte| byte.is_ascii_alphabetic() || byte == b'-');
                if !valid || !has_letter_or_hyphen {
                    return false;
                }
            }
        }
    }
    if let Some(build) = build {
        if build.is_empty() {
            return false;
        }
        for identifier in build.split('.') {
            if identifier.is_empty()
                || !identifier.bytes().all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
            {
                return false;
            }
        }
    }
    true
}

fn is_numeric_identifier(value: &str) -> bool {
    !value.is_empty()
        && value.bytes().all(|byte| byte.is_ascii_digit())
        && (value == "0" || !value.starts_with('0'))
}

/// Validates `POST /api/v1/command` against the union; `Err` is the Ajv message.
pub(crate) fn validate_command(body: &Value) -> Result<CommandRequest, String> {
    if !body.is_object() {
        return Err(BRANCHES
            .iter()
            .map(|_| "body must be object".to_string())
            .chain(std::iter::once("body must match a schema in anyOf".to_string()))
            .collect::<Vec<_>>()
            .join(", "));
    }
    let mut errors: Vec<String> = Vec::new();
    for (name, schema) in BRANCHES {
        match validate_branch(body, name, schema) {
            Ok(command) => return Ok(command),
            Err(mut branch_errors) => errors.append(&mut branch_errors),
        }
    }
    errors.push("body must match a schema in anyOf".to_string());
    Err(errors.join(", "))
}

fn validate_branch(
    body: &Value,
    name: &str,
    schema: DataSchema,
) -> Result<CommandRequest, Vec<String>> {
    let object = body.as_object().ok_or_else(|| vec!["body must be object".to_string()])?;
    let needs_data = !matches!(schema, DataSchema::None);
    if object.get("command").is_none() {
        return Err(vec!["body must have required property 'command'".to_string()]);
    }
    if needs_data && object.get("data").is_none() {
        return Err(vec!["body must have required property 'data'".to_string()]);
    }
    let Some(command) = coerce_string(&object["command"]) else {
        return Err(vec!["body/command must be string".to_string()]);
    };
    if command != name {
        return Err(vec!["body/command must be equal to constant".to_string()]);
    }
    let data = object.get("data");
    match schema {
        DataSchema::None => Ok(simple_command(name).expect("no-data branches are known")),
        DataSchema::Number { min, max } => {
            let value = coerce_number(data.expect("required"))
                .ok_or_else(|| vec!["body/data must be number".to_string()])?;
            if value < min {
                return Err(vec![format!("body/data must be >= {}", js_number(min))]);
            }
            if let Some(max) = max
                && value > max
            {
                return Err(vec![format!("body/data must be <= {}", js_number(max))]);
            }
            Ok(match name {
                "setVolume" => CommandRequest::SetVolume(value),
                "seekTo" => CommandRequest::SeekTo(value),
                "playQueueIndex" => CommandRequest::PlayQueueIndex(value),
                "queueRemove" => CommandRequest::QueueRemove(value),
                other => unreachable!("unexpected numeric branch {other}"),
            })
        }
        DataSchema::RepeatMode => {
            let coerced = coerce_number(data.expect("required"));
            if let Some(value) = coerced
                && REPEAT_MODES.contains(&value)
            {
                return Ok(CommandRequest::RepeatMode(value));
            }
            let mut errors = REPEAT_MODES
                .iter()
                .map(|_| "body/data must be equal to constant".to_string())
                .collect::<Vec<_>>();
            errors.push("body/data must match a schema in anyOf".to_string());
            Err(errors)
        }
        DataSchema::ChangeVideo => {
            let data = require_object(data.expect("required"))?;
            let video_id = optional_string(data.get("videoId"), "videoId")?;
            let playlist_id = optional_string(data.get("playlistId"), "playlistId")?;
            Ok(CommandRequest::ChangeVideo { video_id, playlist_id })
        }
        DataSchema::QueueAdd => {
            let data = require_object(data.expect("required"))?;
            if data.get("index").is_none() {
                return Err(vec!["body/data must have required property 'index'".to_string()]);
            }
            let video_id = optional_string(data.get("videoId"), "videoId")?;
            let playlist_id = optional_string(data.get("playlistId"), "playlistId")?;
            let index = coerce_number(&data["index"])
                .ok_or_else(|| vec!["body/data/index must be number".to_string()])?;
            if index < 0.0 {
                return Err(vec!["body/data/index must be >= 0".to_string()]);
            }
            Ok(CommandRequest::QueueAdd { video_id, playlist_id, index })
        }
        DataSchema::QueueMove => {
            let data = require_object(data.expect("required"))?;
            for required in ["fromIndex", "toIndex"] {
                if data.get(required).is_none() {
                    return Err(vec![format!(
                        "body/data must have required property '{required}'"
                    )]);
                }
            }
            let from_index = coerce_number(&data["fromIndex"])
                .ok_or_else(|| vec!["body/data/fromIndex must be number".to_string()])?;
            if from_index < 0.0 {
                return Err(vec!["body/data/fromIndex must be >= 0".to_string()]);
            }
            let to_index = coerce_number(&data["toIndex"])
                .ok_or_else(|| vec!["body/data/toIndex must be number".to_string()])?;
            if to_index < 0.0 {
                return Err(vec!["body/data/toIndex must be >= 0".to_string()]);
            }
            Ok(CommandRequest::QueueMove { from_index, to_index })
        }
    }
}

fn require_object(value: &Value) -> Result<&serde_json::Map<String, Value>, Vec<String>> {
    value.as_object().ok_or_else(|| vec!["body/data must be object".to_string()])
}

fn optional_string(value: Option<&Value>, property: &str) -> Result<Option<String>, Vec<String>> {
    match value {
        None => Ok(None),
        Some(value) => coerce_string(value)
            .map(Some)
            .ok_or_else(|| vec![format!("body/data/{property} must be string")]),
    }
}

fn simple_command(name: &str) -> Option<CommandRequest> {
    Some(match name {
        "playPause" => CommandRequest::PlayPause,
        "play" => CommandRequest::Play,
        "pause" => CommandRequest::Pause,
        "volumeUp" => CommandRequest::VolumeUp,
        "volumeDown" => CommandRequest::VolumeDown,
        "mute" => CommandRequest::Mute,
        "unmute" => CommandRequest::Unmute,
        "next" => CommandRequest::Next,
        "previous" => CommandRequest::Previous,
        "shuffle" => CommandRequest::Shuffle,
        "toggleLike" => CommandRequest::ToggleLike,
        "toggleDislike" => CommandRequest::ToggleDislike,
        _ => return None,
    })
}

/// Ajv `coerceTypes: "array"` string coercion.
fn coerce_string(value: &Value) -> Option<String> {
    match value {
        Value::String(text) => Some(text.clone()),
        Value::Number(number) => Some(js_number(number.as_f64()?)),
        Value::Bool(flag) => Some(flag.to_string()),
        Value::Null => Some(String::new()),
        Value::Array(items) if items.len() == 1 => coerce_string(&items[0]),
        _ => None,
    }
}

/// Ajv `coerceTypes: "array"` number coercion.
fn coerce_number(value: &Value) -> Option<f64> {
    match value {
        Value::Number(number) => number.as_f64(),
        Value::String(text) => {
            let trimmed = text.trim();
            if trimmed.is_empty() {
                Some(0.0)
            } else {
                trimmed.parse::<f64>().ok().filter(|value| value.is_finite())
            }
        }
        Value::Bool(flag) => Some(if *flag { 1.0 } else { 0.0 }),
        Value::Null => Some(0.0),
        Value::Array(items) if items.len() == 1 => coerce_number(&items[0]),
        _ => None,
    }
}

fn truncate_index(value: f64) -> usize {
    if value <= 0.0 { 0 } else { value as usize }
}

/// Applies the original's runtime checks and maps the request onto a core command.
pub(crate) fn to_core_command(
    request: &CommandRequest,
    state: &PlayerState,
) -> Result<Command, ApiError> {
    Ok(match request {
        CommandRequest::PlayPause => Command::PlayPause,
        CommandRequest::Play => Command::Play,
        CommandRequest::Pause => Command::Pause,
        CommandRequest::VolumeUp => Command::VolumeUp,
        CommandRequest::VolumeDown => Command::VolumeDown,
        CommandRequest::Mute => Command::Mute,
        CommandRequest::Unmute => Command::Unmute,
        CommandRequest::Next => Command::Next,
        CommandRequest::Previous => Command::Previous,
        CommandRequest::Shuffle => Command::Shuffle,
        CommandRequest::ToggleLike => Command::ToggleLike,
        CommandRequest::ToggleDislike => Command::ToggleDislike,
        CommandRequest::SetVolume(volume) => {
            if !(0.0..=100.0).contains(volume) || volume.is_nan() {
                return Err(ApiError::invalid_volume(*volume));
            }
            Command::SetVolume(volume.round().clamp(0.0, 100.0) as u8)
        }
        CommandRequest::SeekTo(position) => {
            if let Some(track) = &state.track
                && (position.is_nan()
                    || *position < 0.0
                    || *position > f64::from(track.duration_seconds))
            {
                return Err(ApiError::invalid_seek_position(*position));
            }
            Command::SeekTo(*position)
        }
        CommandRequest::ChangeVideo { video_id, playlist_id } => {
            if video_id.is_none() && playlist_id.is_none() {
                return Err(ApiError::invalid_change_request());
            }
            Command::Navigate(NavigateTarget {
                video_id: video_id.clone().unwrap_or_default(),
                playlist_id: playlist_id.clone(),
                as_video: false,
            })
        }
        CommandRequest::RepeatMode(mode) => {
            let repeat = match *mode as i64 {
                0 => RepeatMode::None,
                1 => RepeatMode::All,
                2 => RepeatMode::One,
                _ => return Err(ApiError::invalid_repeat_mode(*mode)),
            };
            Command::RepeatMode(repeat)
        }
        CommandRequest::PlayQueueIndex(index) => {
            if let Some(queue) = &state.queue {
                let last = queue.len() as i64 - 1;
                if index.is_nan() || *index > last as f64 {
                    return Err(ApiError::invalid_queue_index(*index));
                }
            }
            Command::PlayQueueIndex(truncate_index(*index))
        }
        CommandRequest::QueueAdd { video_id, playlist_id, index } => {
            if video_id.is_none() == playlist_id.is_none() {
                return Err(ApiError::invalid_queue_add_request());
            }
            if let Some(queue) = &state.queue
                && (index.is_nan() || *index > queue.items.len() as f64)
            {
                return Err(ApiError::invalid_queue_index(*index));
            }
            Command::QueueAdd(QueueAddRequest {
                video_id: video_id.clone().unwrap_or_default(),
                playlist_id: playlist_id.clone(),
                index: Some(truncate_index(*index)),
            })
        }
        CommandRequest::QueueRemove(index) => {
            if let Some(queue) = &state.queue {
                let last = queue.items.len() as i64 - 1;
                if index.is_nan() || *index > last as f64 {
                    return Err(ApiError::invalid_queue_index(*index));
                }
            }
            Command::QueueRemove(truncate_index(*index))
        }
        CommandRequest::QueueMove { from_index, to_index } => {
            if let Some(queue) = &state.queue {
                let last = queue.items.len() as i64 - 1;
                if from_index.is_nan() || *from_index > last as f64 {
                    return Err(ApiError::invalid_queue_index(*from_index));
                }
                if to_index.is_nan() || *to_index > last as f64 {
                    return Err(ApiError::invalid_queue_index(*to_index));
                }
            }
            Command::QueueMove {
                from_index: truncate_index(*from_index),
                to_index: truncate_index(*to_index),
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use ytm_core::{Queue, QueueItem, Track};

    fn message(body: Value) -> String {
        validate_command(&body).unwrap_err()
    }

    #[test]
    fn request_code_validation_matches_ajv_messages() {
        assert_eq!(
            validate_request_code(&json!({})).unwrap_err(),
            "body must have required property 'appId'"
        );
        assert_eq!(
            validate_request_code(&json!({"appId":"A","appName":"ok","appVersion":"1.0.0"}))
                .unwrap_err(),
            "body/appId must match pattern \"^[a-z0-9_\\-]{2,32}$\""
        );
        assert_eq!(
            validate_request_code(&json!({"appId":"ab","appName":"x","appVersion":"1.0.0"}))
                .unwrap_err(),
            "body/appName must match pattern \"^[\\w\\W]{2,48}$\""
        );
        assert_eq!(
            validate_request_code(&json!({"appId":"ab","appName":"ok","appVersion":"1.0"}))
                .unwrap_err(),
            format!("body/appVersion must match pattern \"{APP_VERSION_PATTERN}\"")
        );
        assert_eq!(
            validate_request_code(&json!({"appId":5,"appName":"ok","appVersion":"1.0.0"}))
                .unwrap_err(),
            "body/appId must match pattern \"^[a-z0-9_\\-]{2,32}$\""
        );
        assert_eq!(validate_request_code(&json!([])).unwrap_err(), "body must be object");
        assert_eq!(validate_request_code(&json!(null)).unwrap_err(), "body must be object");
        let body = validate_request_code(&json!({
            "appId":"com_example_1",
            "appName":"Example Companion",
            "appVersion":"1.2.3-beta.1+build.5",
            "extra": true
        }))
        .unwrap();
        assert_eq!(body.app_id, "com_example_1");
        assert_eq!(body.app_name, "Example Companion");
        assert_eq!(body.app_version, "1.2.3-beta.1+build.5");
    }

    #[test]
    fn semver_matches_the_original_pattern() {
        for valid in [
            "1.0.0",
            "0.0.1",
            "10.20.30",
            "1.0.0-alpha",
            "1.0.0-alpha.1",
            "1.0.0-0.3.7",
            "1.0.0-x.7.z.92",
            "1.0.0+20130313144700",
            "1.0.0-beta+exp.sha.5114f85",
            "1.0.0-01a",
        ] {
            assert!(is_semver(valid), "{valid} should be valid");
        }
        for invalid in [
            "1.0",
            "1.0.0.0",
            "01.0.0",
            "1.0.0-",
            "1.0.0-01",
            "1.0.0+",
            "1.0.0+a..b",
            "1.0.0_1",
            "v1.0.0",
            "",
        ] {
            assert!(!is_semver(invalid), "{invalid} should be invalid");
        }
    }

    #[test]
    fn command_union_messages_match_the_original() {
        assert_eq!(message(json!({})), {
            let mut expected: Vec<String> =
                (0..20).map(|_| "body must have required property 'command'".to_string()).collect();
            expected.push("body must match a schema in anyOf".to_string());
            expected.join(", ")
        });
        assert!(message(json!({"command":"nope"})).ends_with("body must match a schema in anyOf"));
        assert_eq!(
            message(json!({"command":"nope"})),
            "body/command must be equal to constant, body/command must be equal to constant, body/command must be equal to constant, body/command must be equal to constant, body/command must be equal to constant, body must have required property 'data', body/command must be equal to constant, body/command must be equal to constant, body must have required property 'data', body/command must be equal to constant, body/command must be equal to constant, body must have required property 'data', body/command must be equal to constant, body must have required property 'data', body must have required property 'data', body/command must be equal to constant, body/command must be equal to constant, body must have required property 'data', body must have required property 'data', body must have required property 'data', body must match a schema in anyOf"
        );
        // Sampled from the reference server (fastify 5.12.7 + TypeBox): number, enum and object errors.
        assert!(
            message(json!({"command":"setVolume","data":-1})).contains("body/data must be >= 0")
        );
        assert!(
            message(json!({"command":"setVolume","data":101})).contains("body/data must be <= 100")
        );
        assert!(
            message(json!({"command":"setVolume","data":"abc"}))
                .contains("body/data must be number")
        );
        let repeat_message = message(json!({"command":"repeatMode","data":9}));
        assert!(repeat_message.contains(
            "body/data must be equal to constant, body/data must be equal to constant, body/data must be equal to constant, body/data must be equal to constant, body/data must match a schema in anyOf"
        ));
        assert!(repeat_message.ends_with("body must match a schema in anyOf"));
        assert!(
            message(json!({"command":"changeVideo","data":"x"}))
                .contains("body/data must be object")
        );
        assert!(
            message(json!({"command":"queueAdd","data":{}}))
                .contains("body/data must have required property 'index'")
        );
        assert!(
            message(json!({"command":"queueMove","data":{"fromIndex":"a","toIndex":1}}))
                .contains("body/data/fromIndex must be number")
        );
        assert!(
            message(json!({"command":"queueMove","data":{"fromIndex":1}}))
                .contains("body/data must have required property 'toIndex'")
        );
        assert!(
            message(json!({"command":"changeVideo","data":{"videoId":{}}}))
                .contains("body/data/videoId must be string")
        );
        let array_body = message(json!([]));
        assert_eq!(array_body.matches("body must be object").count(), 20);
        assert!(array_body.ends_with("body must match a schema in anyOf"));
    }

    #[test]
    fn command_union_coerces_like_ajv() {
        assert_eq!(
            validate_command(&json!({"command":"setVolume","data":"50"})).unwrap(),
            CommandRequest::SetVolume(50.0)
        );
        assert_eq!(
            validate_command(&json!({"command":"setVolume","data":[50]})).unwrap(),
            CommandRequest::SetVolume(50.0)
        );
        assert_eq!(
            validate_command(&json!({"command":"setVolume","data":null})).unwrap(),
            CommandRequest::SetVolume(0.0)
        );
        assert_eq!(
            validate_command(&json!({"command":"repeatMode","data":"2"})).unwrap(),
            CommandRequest::RepeatMode(2.0)
        );
        assert_eq!(
            validate_command(&json!({"command":"changeVideo","data":{"videoId":5}})).unwrap(),
            CommandRequest::ChangeVideo { video_id: Some("5".into()), playlist_id: None }
        );
        assert_eq!(
            validate_command(&json!({"command":"changeVideo","data":{}})).unwrap(),
            CommandRequest::ChangeVideo { video_id: None, playlist_id: None }
        );
        // Extra properties are allowed everywhere.
        assert!(
            validate_command(&json!({"command":"playPause","whatever":true,"extra":[5]})).is_ok()
        );
        assert!(validate_command(&json!({"command":"playPause","data":1})).is_ok());
    }

    #[test]
    fn every_branch_validates_and_maps_to_its_command_name() {
        let cases: Vec<(Value, Command)> = vec![
            (json!({"command":"playPause"}), Command::PlayPause),
            (json!({"command":"play"}), Command::Play),
            (json!({"command":"pause"}), Command::Pause),
            (json!({"command":"volumeUp"}), Command::VolumeUp),
            (json!({"command":"volumeDown"}), Command::VolumeDown),
            (json!({"command":"setVolume","data":50}), Command::SetVolume(50)),
            (json!({"command":"mute"}), Command::Mute),
            (json!({"command":"unmute"}), Command::Unmute),
            (json!({"command":"seekTo","data":12.5}), Command::SeekTo(12.5)),
            (json!({"command":"next"}), Command::Next),
            (json!({"command":"previous"}), Command::Previous),
            (json!({"command":"repeatMode","data":1}), Command::RepeatMode(RepeatMode::All)),
            (json!({"command":"shuffle"}), Command::Shuffle),
            (json!({"command":"playQueueIndex","data":0}), Command::PlayQueueIndex(0)),
            (
                json!({"command":"changeVideo","data":{"videoId":"abc","playlistId":"PL"}}),
                Command::Navigate(NavigateTarget::in_playlist("abc", "PL")),
            ),
            (json!({"command":"toggleLike"}), Command::ToggleLike),
            (json!({"command":"toggleDislike"}), Command::ToggleDislike),
            (
                json!({"command":"queueAdd","data":{"videoId":"abc","index":2}}),
                Command::QueueAdd(QueueAddRequest {
                    video_id: "abc".into(),
                    playlist_id: None,
                    index: Some(2),
                }),
            ),
            (json!({"command":"queueRemove","data":1}), Command::QueueRemove(1)),
            (
                json!({"command":"queueMove","data":{"fromIndex":0,"toIndex":2}}),
                Command::QueueMove { from_index: 0, to_index: 2 },
            ),
        ];
        let state = PlayerState::default();
        for (body, expected) in cases {
            let request = validate_command(&body).unwrap_or_else(|error| panic!("{body}: {error}"));
            let command =
                to_core_command(&request, &state).unwrap_or_else(|error| panic!("{body}: {error}"));
            assert_eq!(command, expected, "{body}");
        }
    }

    #[test]
    fn runtime_validation_matches_the_original() {
        let state = PlayerState {
            track: Some(Track { duration_seconds: 200, ..Track::placeholder("abc") }),
            queue: Some(Queue {
                items: vec![QueueItem::new("a", "A"), QueueItem::new("b", "B")],
                automix_items: vec![QueueItem::new("c", "C")],
                ..Queue::default()
            }),
            ..PlayerState::default()
        };

        let check = |body: Value| {
            let request = validate_command(&body).unwrap();
            to_core_command(&request, &state).map(|_| ()).unwrap_err()
        };
        assert_eq!(check(json!({"command":"seekTo","data":201})).code, "INVALID_SEEK_POSITION");
        assert_eq!(check(json!({"command":"repeatMode","data":-1})).code, "INVALID_REPEAT_MODE");
        assert_eq!(
            check(json!({"command":"repeatMode","data":-1})).message,
            "Repeat mode '-1' is not supported"
        );
        assert_eq!(
            check(json!({"command":"changeVideo","data":{}})).code,
            "INVALID_CHANGE_REQUEST"
        );
        assert_eq!(check(json!({"command":"playQueueIndex","data":3})).code, "INVALID_QUEUE_INDEX");
        assert_eq!(
            check(json!({"command":"playQueueIndex","data":3})).message,
            "The current queue has no item at index 3"
        );
        assert_eq!(check(json!({"command":"queueRemove","data":2})).code, "INVALID_QUEUE_INDEX");
        assert_eq!(
            check(json!({"command":"queueMove","data":{"fromIndex":2,"toIndex":0}})).code,
            "INVALID_QUEUE_INDEX"
        );
        assert_eq!(
            check(json!({"command":"queueMove","data":{"fromIndex":0,"toIndex":2}})).code,
            "INVALID_QUEUE_INDEX"
        );
        assert_eq!(
            check(json!({"command":"queueAdd","data":{"videoId":"x","index":3}})).code,
            "INVALID_QUEUE_INDEX"
        );
        assert_eq!(
            check(json!({"command":"queueAdd","data":{"videoId":"x","playlistId":"y","index":0}}))
                .code,
            "INVALID_QUEUE_ADD_REQUEST"
        );
        assert_eq!(
            check(json!({"command":"queueAdd","data":{"index":0}})).code,
            "INVALID_QUEUE_ADD_REQUEST"
        );

        // setVolume's runtime guard is reachable only when the schema is bypassed
        // (its 0..100 schema rejects out-of-range values first), but it is still the
        // INVALID_VOLUME error the original threw.
        let idle = PlayerState::default();
        let volume = to_core_command(&CommandRequest::SetVolume(150.0), &idle).unwrap_err();
        assert_eq!(volume.code, "INVALID_VOLUME");
        assert_eq!(volume.message, "Cannot set the volume to '150'");
        let seek_nan = to_core_command(&CommandRequest::SeekTo(f64::NAN), &state).unwrap_err();
        assert_eq!(seek_nan.code, "INVALID_SEEK_POSITION");

        // seekTo is forwarded unvalidated when nothing is loaded.
        let request = validate_command(&json!({"command":"seekTo","data":999})).unwrap();
        assert_eq!(to_core_command(&request, &idle).unwrap(), Command::SeekTo(999.0));
        // queueAdd without a queue is validated only for its ids.
        let request =
            validate_command(&json!({"command":"queueAdd","data":{"videoId":"x","index":99}}))
                .unwrap();
        assert!(to_core_command(&request, &idle).is_ok());
        // Playlist-only changeVideo keeps the empty video id convention.
        let request =
            validate_command(&json!({"command":"changeVideo","data":{"playlistId":"PL"}})).unwrap();
        assert_eq!(
            to_core_command(&request, &idle).unwrap(),
            Command::Navigate(NavigateTarget {
                video_id: String::new(),
                playlist_id: Some("PL".into()),
                as_video: false
            })
        );
        // Fractional indices truncate and fractional volume rounds.
        let request = validate_command(&json!({"command":"setVolume","data":49.6})).unwrap();
        assert_eq!(to_core_command(&request, &idle).unwrap(), Command::SetVolume(50));
        let request = validate_command(&json!({"command":"queueRemove","data":0.9})).unwrap();
        let request_queue = PlayerState { queue: state.queue.clone(), ..PlayerState::default() };
        assert_eq!(to_core_command(&request, &request_queue).unwrap(), Command::QueueRemove(0));
    }
}
