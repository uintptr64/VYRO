//! The state JSON is a compatibility surface: `GET /api/v1/state`, the Socket.IO
//! `state-update` event and the IPC `EVENT` frame all carry exactly this document
//! (spec §13.4, F268). These tests compare the serialized bytes against golden files
//! built from the specification — key order included.

mod support;

use serde_json::Value;
use ytm_companion::{format_duration, transform_player_state};
use ytm_core::PlayerState;

fn golden(name: &str) -> Value {
    let path = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/golden/");
    let text = std::fs::read_to_string(format!("{path}{name}")).expect("golden file");
    serde_json::from_str(&text).expect("golden file is valid JSON")
}

fn assert_matches_golden(state: &PlayerState, name: &str) {
    let expected = golden(name);
    let actual = transform_player_state(state);
    let actual_value = serde_json::to_value(&actual).unwrap();
    assert_eq!(actual_value, expected, "state does not match {name}");
    // Compare byte-for-byte including key order: parsing the golden file keeps its
    // order because the workspace enables serde_json's `preserve_order`.
    assert_eq!(
        serde_json::to_string(&actual_value).unwrap(),
        serde_json::to_string(&expected).unwrap(),
        "key order changed"
    );
}

#[test]
fn empty_state_matches_the_spec_golden_file() {
    assert_matches_golden(&PlayerState::default(), "state-empty.json");
}

#[test]
fn populated_state_matches_the_spec_golden_file() {
    assert_matches_golden(&support::sample_state(), "state-full.json");
}

#[test]
fn integer_progress_is_printed_without_a_decimal_point() {
    let zero = PlayerState { video_progress: 0.0, ..PlayerState::default() };
    let json = serde_json::to_string(&transform_player_state(&zero)).unwrap();
    assert!(json.contains(r#""videoProgress":0"#), "{json}");
    assert!(!json.contains("0.0"));

    let whole = PlayerState { video_progress: 42.0, ..PlayerState::default() };
    let json = serde_json::to_string(&transform_player_state(&whole)).unwrap();
    assert!(json.contains(r#""videoProgress":42"#), "{json}");
}

#[test]
fn duration_formatting_is_the_original_length_text() {
    assert_eq!(format_duration(213), "3:33");
    assert_eq!(format_duration(5), "0:05");
    assert_eq!(format_duration(3600), "1:00:00");
}

#[test]
fn queue_nulls_and_counterparts_follow_the_original() {
    use ytm_core::{Queue, QueueItem};
    let state = PlayerState {
        queue: Some(Queue {
            items: vec![QueueItem {
                counterparts: Some(vec![QueueItem::new("alt", "Alternative")]),
                podcast: None,
                ..QueueItem::new("main", "Main")
            }],
            ..Queue::default()
        }),
        ..PlayerState::default()
    };
    let value = serde_json::to_value(transform_player_state(&state)).unwrap();
    let item = &value["player"]["queue"]["items"][0];
    assert_eq!(item["counterparts"][0]["videoId"], "alt");
    assert_eq!(value["player"]["queue"]["automixItems"], serde_json::json!([]));
    assert_eq!(value["video"], Value::Null);

    // Some(empty) is an empty array (a truthy `counterpart` in the original);
    // None is null.
    let state = PlayerState {
        queue: Some(Queue {
            items: vec![QueueItem {
                counterparts: Some(Vec::new()),
                podcast: None,
                ..QueueItem::new("main", "Main")
            }],
            ..Queue::default()
        }),
        ..PlayerState::default()
    };
    let value = serde_json::to_value(transform_player_state(&state)).unwrap();
    assert_eq!(value["player"]["queue"]["items"][0]["counterparts"], serde_json::json!([]));
}
