//! Golden wire vectors shared by the Rust and TypeScript implementations.

use plana::jsonrpc::wire::{Frame, FrameId, FrameReason, WireKind, WireMode};
use serde::Deserialize;
use serde_json::Value;

#[derive(Debug, Deserialize)]
struct Cases {
    cases: Vec<Case>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Case {
    name: String,
    mode: WireMode,
    frame: Value,
    valid: bool,
    #[serde(default)]
    reason: Option<FrameReason>,
    #[serde(default)]
    legacy: bool,
    #[serde(default)]
    ambiguous: bool,
}

fn load() -> Cases {
    let raw = include_str!("fixtures/wire/golden.json");
    serde_json::from_str(raw).expect("golden fixtures parse")
}

#[test]
fn golden_wire_vectors() {
    let cases = load();
    assert!(!cases.cases.is_empty());
    for case in cases.cases {
        match (
            case.valid,
            Frame::parse_value(case.frame.clone(), case.mode),
        ) {
            (true, Ok(parsed)) => {
                assert_eq!(parsed.legacy, case.legacy, "{}", case.name);
                assert_eq!(parsed.ambiguous, case.ambiguous, "{}", case.name);
                assert!(parsed.validate().is_ok(), "{}", case.name);
                if !parsed.legacy {
                    let round = serde_json::to_value(&parsed.frame).expect("serialize");
                    assert_eq!(round, case.frame, "roundtrip mismatch: {}", case.name);
                }
            }
            (true, Err(error)) => panic!("{}: expected valid, got {error}", case.name),
            (false, Err(error)) => {
                assert_eq!(Some(error.reason), case.reason, "{}", case.name);
            }
            (false, Ok(parsed)) => {
                panic!("{}: expected invalid, got {:?}", case.name, parsed.frame)
            }
        }
    }
}

#[test]
fn legacy_vectors_keep_their_identity() {
    let cases = load();
    let legacy = cases
        .cases
        .iter()
        .filter(|case| case.legacy)
        .collect::<Vec<_>>();
    assert_eq!(legacy.len(), 10);
    for case in legacy {
        let parsed = Frame::parse_value(case.frame.clone(), case.mode)
            .unwrap_or_else(|error| panic!("{}: {error}", case.name));
        match case.name.as_str() {
            "legacy_request_numeric_id" => {
                assert_eq!(parsed.frame.kind, WireKind::Call);
                assert_eq!(parsed.frame.id, Some(FrameId::Number(42)));
                assert_eq!(parsed.frame.method.as_deref(), Some("tool.call"));
            }
            "legacy_notification" => {
                assert_eq!(parsed.frame.kind, WireKind::Event);
                assert_eq!(parsed.frame.method.as_deref(), Some("Base.Heartbeat"));
            }
            "legacy_response_numeric_id" => {
                assert_eq!(parsed.frame.kind, WireKind::Reply);
                assert_eq!(parsed.frame.id, Some(FrameId::Number(42)));
                assert_eq!(parsed.frame.result, Some(serde_json::json!({ "ok": true })));
            }
            "legacy_ambiguous_method_and_result" => {
                assert_eq!(parsed.frame.kind, WireKind::Reply);
                assert!(parsed.ambiguous);
            }
            "legacy_result_null" => {
                assert_eq!(parsed.frame.kind, WireKind::Reply);
                assert_eq!(parsed.frame.result, Some(serde_json::Value::Null));
                let legacy = parsed.frame.to_legacy_response().expect("representable");
                assert_eq!(legacy.result, Some(serde_json::Value::Null));
            }
            "legacy_params_null" => {
                assert_eq!(parsed.frame.kind, WireKind::Call);
                assert_eq!(parsed.frame.params, Some(serde_json::Value::Null));
            }
            "legacy_request_with_expires_is_ambiguous" => {
                assert_eq!(parsed.frame.kind, WireKind::Call);
                assert!(parsed.ambiguous);
            }
            "legacy_response_with_params" => {
                assert_eq!(parsed.frame.kind, WireKind::Reply);
                assert!(parsed.ambiguous);
                assert_eq!(parsed.frame.params, None);
            }
            "legacy_response_with_params_is_ambiguous" => {
                assert_eq!(parsed.frame.kind, WireKind::Reply);
                assert!(parsed.ambiguous);
                assert_eq!(parsed.frame.params, Some(serde_json::Value::Null));
            }
            "legacy_request_null_id" => {
                assert_eq!(parsed.frame.kind, WireKind::Event);
                assert!(parsed.ambiguous);
                assert!(parsed.frame.to_legacy_request().is_none());
            }
            other => panic!("unexpected legacy case {other}"),
        }
    }
}

/// The capability vocabulary is shared, not re-typed per language: the fixture
/// names every feature the handshake can carry, so a rename on either side turns
/// this red instead of drifting silently.
#[derive(Debug, Deserialize)]
struct Vocabulary {
    #[serde(rename = "protocolVersion")]
    protocol_version: u32,
    features: Vec<String>,
    #[serde(rename = "wireModes")]
    wire_modes: Vec<String>,
    #[serde(rename = "opPhases")]
    op_phases: Vec<String>,
}

#[test]
fn golden_vocabulary_matches_the_crate() {
    let raw = include_str!("fixtures/wire/golden.json");
    let value: Value = serde_json::from_str(raw).expect("golden fixtures parse");
    let vocabulary: Vocabulary = serde_json::from_value(
        value
            .get("vocabulary")
            .cloned()
            .expect("the fixture names the vocabulary"),
    )
    .expect("the vocabulary parses");

    assert_eq!(
        vocabulary.protocol_version,
        plana::jsonrpc::wire::WIRE_VERSION
    );
    let mut features = vocabulary.features.clone();
    features.sort();
    let mut expected = vec![
        plana::jsonrpc::wire::FEATURE_KIND.to_string(),
        plana::jsonrpc::wire::FEATURE_OP.to_string(),
        plana::jsonrpc::wire::FEATURE_CLIENT_EVENTS.to_string(),
        plana::jsonrpc::wire::FEATURE_EVENT_FANOUT.to_string(),
        plana::jsonrpc::wire::FEATURE_REVERSE_CALL.to_string(),
    ];
    expected.sort();
    assert_eq!(features, expected);

    let mut modes = vocabulary.wire_modes.clone();
    modes.sort();
    let mut expected_modes = vec![
        serde_json::to_value(plana::jsonrpc::wire::WireMode::Legacy).expect("serializes"),
        serde_json::to_value(plana::jsonrpc::wire::WireMode::Dual).expect("serializes"),
        serde_json::to_value(plana::jsonrpc::wire::WireMode::Strict).expect("serializes"),
    ]
    .into_iter()
    .map(|mode| mode.as_str().expect("a string").to_string())
    .collect::<Vec<_>>();
    expected_modes.sort();
    assert_eq!(modes, expected_modes);

    let mut phases = vocabulary.op_phases.clone();
    phases.sort();
    // Derived from the enum, not re-typed: renaming a phase's wire spelling must
    // turn this red rather than leaving the fixture and the literal stale together.
    let mut expected_phases = [
        plana::jsonrpc::wire::OpPhase::Input,
        plana::jsonrpc::wire::OpPhase::Answer,
        plana::jsonrpc::wire::OpPhase::Progress,
        plana::jsonrpc::wire::OpPhase::Ask,
        plana::jsonrpc::wire::OpPhase::Done,
        plana::jsonrpc::wire::OpPhase::Error,
    ]
    .into_iter()
    .map(|phase| {
        serde_json::to_value(phase)
            .expect("serializes")
            .as_str()
            .expect("a string")
            .to_string()
    })
    .collect::<Vec<_>>();
    expected_phases.sort();
    assert_eq!(phases, expected_phases);
}
