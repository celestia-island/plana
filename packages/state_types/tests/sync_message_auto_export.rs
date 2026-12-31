//! `SyncMessage` is declared with `yuuka::derive_enum!` plus `#[macro_export]`,
//! so its `auto!` helper macro is reachable from other crates — the property the
//! downstream construction slices (entelecheia, evernight, chest) depend on.
//! This file is its own crate, which is the point: a unit test inside
//! `plana-state-sync` could not tell textual scope from export.
//!
//! A consumer needs the helper macro in scope by path, then `yuuka::auto!`:
//!
//! ```ignore
//! use plana_state_sync::__auto_SyncMessage;
//! use yuuka::auto;
//! let frame = auto!(SyncMessage::Ping { timestamp: 7 });
//! ```
//! MUT:sync-auto-exported — removing `#[macro_export]` from the DSL makes this
//! file fail to compile (`unresolved import plana_state_sync::__auto_SyncMessage`).

use plana_state_sync::{__auto_SyncMessage, SyncMessage};
use yuuka::auto;

#[test]
fn auto_constructs_a_sync_message_from_another_crate() {
    let frame = auto!(SyncMessage::Ping { timestamp: 7_u64 });
    assert_eq!(
        serde_json::to_string(&frame).unwrap(),
        r#"{"action":"Ping","timestamp":7}"#
    );
}
