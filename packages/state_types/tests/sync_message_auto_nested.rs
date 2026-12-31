//! A consumer crate that imports NO helper macro (__auto_*): nested struct
//! literals in an auto! call work because the field types were rewritten to
//! crate-root paths (`plana_state_sync::MessagesPage`) and the qualified root
//! form addresses the helper at the library's crate root. This mirrors how the
//! downstream construction slices will build nested frames.
//!
//! MUT:sync-auto-nested — removing #[macro_export] from a nested type, or
//! keeping a relative `super::…` field type, breaks this test.

use uuid::Uuid;
use yuuka::auto;

#[test]
fn auto_builds_a_nested_frame_without_importing_any_helper() {
    let frame = auto!(<plana_state_sync::SyncMessage>::MessagesResponse {
        conversation_id: Uuid::nil(),
        page: {
            messages: vec![],
            has_more: false,
            oldest_created_at: None,
        },
    });
    let json = serde_json::to_value(&frame).unwrap();
    assert_eq!(json["action"], "MessagesResponse");
    assert_eq!(json["page"]["messages"], serde_json::json!([]));
    assert_eq!(json["page"]["has_more"], false);
    assert_eq!(json["page"]["oldest_created_at"], serde_json::Value::Null);
}
