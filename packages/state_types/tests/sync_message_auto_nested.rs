//! A consumer crate that imports NO helper macro (__auto_*). Nested frames are
//! built through auto! because the nested types are declared with yuuka, carry
//! #[macro_export], and their fields name the converted types through the
//! crate-root plana_state_sync:: paths.
//!
//! Scope of the property: every field whose type is one of the 71 yuuka-declared
//! types resolves its helper without an import. Fields of types that are not
//! yuuka-built (HistoryMessage, plana_core types, ...) still take an ordinary
//! expression.
//!
//! MUT:sync-auto-nested — removing #[macro_export] from one of the five types on
//! these chains (MessagesPage, AuthUserInfo, PromptRegistryDoc,
//! PromptRegistryItem, PromptLevel), or reverting one of the tested field paths
//! (MessagesResponse.page, AuthGetUserResponse.user, PromptRegistryDoc.item) to
//! a bare name or a relative path, breaks this test. The other 66 types and all
//! other field paths are pinned by `scripts/scan_nested_serde_surface.py --check`
//! (macro_export + derive contract, plana_state_sync:: prefix on every
//! converted-type field path).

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

#[test]
fn auto_builds_a_sibling_module_type_that_used_to_be_a_bare_name() {
    // AuthUserInfo lives in the same module as SyncMessage; its field used to
    // be the bare name `AuthUserInfo`, which the exported helper could not
    // resolve at a consumer's site.
    let frame = auto!(<plana_state_sync::SyncMessage>::AuthGetUserResponse {
        ok: true,
        user: {
            user_id: "u1".to_string(),
            username: "alice".to_string(),
            display_name: None,
            is_active: true,
        },
        error: None,
    });
    let json = serde_json::to_value(&frame).unwrap();
    assert_eq!(json["action"], "AuthGetUserResponse");
    assert_eq!(json["user"]["username"], "alice");
    assert_eq!(json["user"]["is_active"], true);
}

#[test]
fn auto_builds_a_two_level_chain_across_two_modules() {
    // PromptRegistryGetResponse -> PromptRegistryDoc -> PromptRegistryItem ->
    // PromptLevel: depth two through two separately declared yuuka structs.
    let frame = auto!(<plana_state_sync::SyncMessage>::PromptRegistryGetResponse {
        doc: {
            item: {
                level: plana_state_sync::PromptLevel::Soul,
                agent_key: "hubris".to_string(),
                folder: "hubris".to_string(),
                name: "soul".to_string(),
                langs: vec!["en".to_string()],
                sha256: "abc".to_string(),
                body_chars: 3,
            },
            lang: "en".to_string(),
            body: "all".to_string(),
        },
    });
    let json = serde_json::to_value(&frame).unwrap();
    assert_eq!(json["action"], "PromptRegistryGetResponse");
    assert_eq!(json["doc"]["item"]["level"], "soul");
    assert_eq!(json["doc"]["item"]["name"], "soul");
    assert_eq!(json["doc"]["lang"], "en");
}
