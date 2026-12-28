//! `ToolStreamKind` must be nameable from the crate root, the same path an
//! emitter uses for `SyncMessage`: scepter cannot construct
//! `SyncMessage::ToolStream` without it. Dropping any re-export layer
//! (`message` -> `tui_types` -> `gateway` -> crate root) turns this file's
//! `use` into a compile error.

use plana_state_sync::{Agent, SyncMessage, ToolStreamKind};

#[test]
fn tool_stream_kind_is_nameable_from_the_crate_root_and_round_trips() {
    let frame = SyncMessage::ToolStream {
        call_id: uuid::Uuid::nil(),
        seq: 0,
        kind: ToolStreamKind::Heartbeat,
        delta: String::new(),
        is_final: false,
        truncated: false,
        agent_type: Agent::ApoRia,
        agent_id: "demiurge.061".to_string(),
    };
    let wire = serde_json::to_value(&frame).expect("serialize heartbeat frame");
    assert_eq!(wire["kind"], "heartbeat");
    let decoded: SyncMessage =
        serde_json::from_value(wire).expect("heartbeat frame must round-trip");
    let SyncMessage::ToolStream { kind, .. } = decoded else {
        panic!("expected ToolStream");
    };
    assert_eq!(kind, ToolStreamKind::Heartbeat);
    assert_eq!(
        serde_json::to_value(ToolStreamKind::Stdout).expect("serialize stdout tag"),
        serde_json::json!("stdout")
    );
}
