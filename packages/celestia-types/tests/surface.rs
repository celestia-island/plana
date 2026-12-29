//! Celestia domain-profile surface contract.
//!
//! This integration test is compiled as an *external* crate, so it proves the
//! paths consumers of the domain profile rely on keep resolving: the root
//! re-exports (`Agent`, `TaskStatus`, …), the `http`/`enums`/`engine`/
//! `malkuth`/`tools`/`external_mcp` domain modules, the scepter-flavored
//! handshake and client-capability payloads, and the platform error codes
//! that re-export the foundation's canonical `plana::jsonrpc` table.
//!
//! Mostly compile-only (empty `resolves::<T>()` calls). The one runtime
//! assertion pins the platform error-code value, and the type ascription in
//! `domain_base_messages_are_the_generic_core_types` is a compile-time proof
//! that the domain re-export and the generic core name one type instance.
//!
//! Migration note: these assertions lived in `plana`'s `tests/surface.rs` as
//! `#[cfg(feature = "celestia")] mod celestia_surface`, back when the `plana`
//! umbrella re-exported this crate behind that feature. The facade is gone
//! (the domain profile now depends on `plana`, never the reverse), so the
//! domain paths are pinned here — in the crate that owns them, where an
//! external consumer actually resolves them.

fn resolves<T>() {}

#[test]
fn domain_types_resolve_at_the_crate_root() {
    resolves::<plana_celestia_types::Agent>();
    resolves::<plana_celestia_types::TaskStatus>();
    resolves::<plana_celestia_types::malkuth::WorkerStatus>();
    resolves::<plana_celestia_types::protocol::handshake::ConnectHandshakeParams>();
    resolves::<plana_celestia_types::protocol::handshake::ClientCapability>();
    assert_eq!(
        plana_celestia_types::protocol::jsonrpc::error_codes::SNAPSHOT_FAILED,
        -32001
    );
}

#[test]
fn http_domain_types_resolve() {
    // Live consumer paths (arona / e-world admin panels):
    resolves::<plana_celestia_types::http::ModelInfo>();
    resolves::<plana_celestia_types::http::ProviderPublic>();
    resolves::<plana_celestia_types::http::TierDefinition>();
    resolves::<plana_celestia_types::http::UserPreferences>();
}

#[test]
fn domain_enums_used_by_entelecheia_resolve() {
    // entelecheia consumes the annotation and file-operation vocabulary
    // through the domain `enums` module:
    resolves::<plana_celestia_types::enums::AnnotationType>();
    resolves::<plana_celestia_types::enums::FileOperationType>();
    resolves::<plana_celestia_types::enums::ObservationType>();
    let _ = plana_celestia_types::enums::AnnotationType::Todo.as_str();
    let _ = plana_celestia_types::enums::FileOperationType::Reading.as_str();
    let _ = plana_celestia_types::enums::ObservationType::Watching.as_str();
}

#[test]
fn engine_extended_surface_resolves() {
    // arona consumes the embeddings / invoke-start / stats vocabulary at
    // `engine`; construct with the real field sets to pin the wire shapes.
    let _emb = plana_celestia_types::engine::EngineEmbeddingsParams {
        model: "m".into(),
        input: vec!["text".into()],
    };
    let _start = plana_celestia_types::engine::EngineInvokeStartResult {
        ok: true,
        error: None,
        stream_id: "s-1".into(),
    };
    let _stats = plana_celestia_types::engine::EngineStatsResult {
        gpu_utilization: vec![42],
        uptime_secs: 7,
        model_loaded: None,
    };
}

#[test]
fn engine_external_mcp_and_tools_surfaces_resolve() {
    // Engine (CEP) domain protocol:
    resolves::<plana_celestia_types::engine::EngineHandshakeParams>();
    // Per-tool I/O vocabulary:
    resolves::<plana_celestia_types::tools::philia::ToolDetail>();
    // External MCP server registry file:
    resolves::<plana_celestia_types::external_mcp::McpServersFile>();
}

#[test]
fn engine_and_philia_surfaces_resolve() {
    // Engine (CEP) request/result vocabulary — the gateway-facing handshake,
    // chat, invoke, stream, model-list and binary-transfer payloads:
    resolves::<plana_celestia_types::engine::EngineChatParams>();
    resolves::<plana_celestia_types::engine::EngineInvokeParams>();
    resolves::<plana_celestia_types::engine::EngineStreamChunk>();
    resolves::<plana_celestia_types::engine::EngineModality>();
    resolves::<plana_celestia_types::engine::EngineBinaryStartParams>();
    resolves::<plana_celestia_types::engine::EngineCapabilities>();
    resolves::<plana_celestia_types::engine::EngineIdentity>();
    resolves::<plana_celestia_types::engine::EngineModelsResult>();
    resolves::<plana_celestia_types::engine::EngineHandshakeResult>();
    let _ = plana_celestia_types::engine::ENGINE_PROTOCOL_VERSION;
    // philia (memory tool) per-tool I/O vocabulary:
    resolves::<plana_celestia_types::tools::philia::MemoryQueryItem>();
    resolves::<plana_celestia_types::tools::philia::MemoryQueryParams>();
    resolves::<plana_celestia_types::tools::philia::MemoryQueryResult>();
    resolves::<plana_celestia_types::tools::philia::MemoryStoreParams>();
    resolves::<plana_celestia_types::tools::philia::MemoryStoreResult>();
    // malkuth supervision gate: restart proposal payload.
    resolves::<plana_celestia_types::malkuth::RestartProposal>();
}

#[test]
fn domain_base_messages_are_the_generic_core_types() {
    // The domain copy is a re-export — the domain profile and the generic
    // core must expose the same type instance. The type annotation on the
    // left proves identity at compile time: if the two paths named different
    // types, this would not typecheck.
    resolves::<plana_celestia_types::protocol::base_messages::BaseHeartbeatParams>();
    resolves::<plana::protocol::base_messages::BaseHeartbeatParams>();
    let _: plana::protocol::base_messages::BaseHeartbeatParams =
        plana_celestia_types::protocol::base_messages::BaseHeartbeatParams { timestamp: 1 };
}

#[test]
fn supervision_health_response_is_distinct_from_the_generic_one() {
    // The domain crate root pins the generic health descriptor (the explicit
    // re-export shadows the glob-imported supervision one); the annotation
    // proves the two paths below name the same generic type.
    let _generic: plana::http::HealthResponse = plana_celestia_types::HealthResponse::ok(
        "1.0.0",
        plana::http::BackendKind::Dev,
        1,
        plana::http::NetworkInfo::unknown(),
    );
    // The supervision probe keeps its worker-specific name and field set.
    // Serializing both and comparing key sets proves the two types also have
    // distinct wire shapes, so the same-named history cannot collapse them
    // back together silently.
    let supervision = plana_celestia_types::malkuth::WorkerHealthResponse {
        worker_id: "w-1".into(),
        healthy: true,
        ready: true,
        not_ready_reason: None,
        uptime_secs: 42,
        version: "1.0.0".into(),
    };
    let worker_wire = serde_json::to_value(&supervision).unwrap();
    let backend_wire = serde_json::to_value(plana_celestia_types::HealthResponse::ok(
        "1.0.0",
        plana::http::BackendKind::Dev,
        1,
        plana::http::NetworkInfo::unknown(),
    ))
    .unwrap();
    let worker_keys: Vec<_> = worker_wire.as_object().unwrap().keys().cloned().collect();
    let backend_keys: Vec<_> = backend_wire.as_object().unwrap().keys().cloned().collect();
    // The shapes may share the generic `version` convention, but neither may
    // degenerate into the other: the probe keeps its worker fields, the
    // backend descriptor its service fields.
    assert_ne!(
        worker_keys, backend_keys,
        "supervision probe and backend health wire shapes must stay distinct"
    );
    assert!(worker_keys.contains(&"worker_id".to_string()));
    assert!(backend_keys.contains(&"status".to_string()));
}

#[test]
fn task_status_update_usage_metadata_stays_optional_and_round_trips() {
    let legacy = plana_celestia_types::TaskStatusUpdateParams {
        task_id: uuid::Uuid::nil(),
        status: plana_celestia_types::TaskStatus::InProgress,
        progress: 20,
        token_usage: None,
        model_name: None,
        window_occupancy_tokens: None,
        window_tokens: None,
    };
    let legacy_wire = serde_json::to_value(&legacy).unwrap();
    assert!(legacy_wire.get("token_usage").is_none());
    assert!(legacy_wire.get("model_name").is_none());
    assert!(legacy_wire.get("window_occupancy_tokens").is_none());
    assert!(legacy_wire.get("window_tokens").is_none());
    let decoded: plana_celestia_types::TaskStatusUpdateParams =
        serde_json::from_value(legacy_wire).unwrap();
    assert_eq!(decoded.token_usage, None);
    assert_eq!(decoded.model_name, None);

    let measured = plana_celestia_types::TaskStatusUpdateParams {
        task_id: uuid::Uuid::nil(),
        status: plana_celestia_types::TaskStatus::InProgress,
        progress: 21,
        token_usage: Some((120, 30)),
        model_name: Some("deepseek-v4-flash".into()),
        window_occupancy_tokens: Some(9500),
        window_tokens: Some(200_000),
    };
    let wire = serde_json::to_value(&measured).unwrap();
    assert_eq!(wire["token_usage"], serde_json::json!([120, 30]));
    assert_eq!(wire["window_occupancy_tokens"], 9500);
    assert_eq!(wire["window_tokens"], 200_000);
    let decoded: plana_celestia_types::TaskStatusUpdateParams =
        serde_json::from_value(wire).unwrap();
    assert_eq!(decoded.token_usage, Some((120, 30)));
    assert_eq!(decoded.model_name.as_deref(), Some("deepseek-v4-flash"));
    assert_eq!(decoded.window_occupancy_tokens, Some(9500));
    assert_eq!(decoded.window_tokens, Some(200_000));
}

#[test]
fn agent_streaming_chunk_conversation_id_is_optional_and_round_trips() {
    // `AgentStreamingChunkParams.conversation_id` is an additive optional
    // field mirroring `AgentReportParams`: a frame without the key decodes to
    // `None`, a `None` value serializes with the key absent, and a stamped
    // uuid round-trips verbatim.
    //
    // MUT:celestia-streaming-conv-id-skip-null — dropping `skip_serializing_if`
    // makes a `None` value emit a null `conversation_id` key and reds the
    // key-absence assert.
    // MUT:celestia-streaming-conv-id-wire-name — renaming the wire key
    // (`#[serde(rename = "conversationId")]`) reds the stamped decode below:
    // the `conversation_id` key stops being read.
    let legacy: plana_celestia_types::AgentStreamingChunkParams =
        serde_json::from_value(serde_json::json!({
            "agent_type": "ApoRia",
            "agent_id": "a1",
            "chunk": "hi",
            "is_done": false,
            "timestamp": "2026-12-29T00:00:00+00:00"
        }))
        .expect("legacy chunk without conversation_id must deserialize");
    assert_eq!(legacy.conversation_id, None);

    let bare = plana_celestia_types::AgentStreamingChunkParams {
        agent_type: plana_celestia_types::Agent::ApoRia,
        agent_id: "a1".into(),
        agent_number: None,
        chunk: "hi".into(),
        is_done: false,
        timestamp: "2026-12-29T00:00:00+00:00".into(),
        task_id: None,
        chunk_kind: None,
        conversation_id: None,
    };
    let bare_wire = serde_json::to_value(&bare).unwrap();
    assert!(
        bare_wire.get("conversation_id").is_none(),
        "a None conversation_id must stay off the wire"
    );

    let conversation = uuid::Uuid::parse_str("11111111-2222-3333-4444-555555555555").unwrap();
    let stamped = plana_celestia_types::AgentStreamingChunkParams {
        agent_type: plana_celestia_types::Agent::ApoRia,
        agent_id: "a1".into(),
        agent_number: None,
        chunk: "hi".into(),
        is_done: false,
        timestamp: "2026-12-29T00:00:00+00:00".into(),
        task_id: None,
        chunk_kind: None,
        conversation_id: Some(conversation),
    };
    let wire = serde_json::to_value(&stamped).unwrap();
    assert_eq!(
        wire["conversation_id"],
        serde_json::json!("11111111-2222-3333-4444-555555555555")
    );
    let decoded: plana_celestia_types::AgentStreamingChunkParams =
        serde_json::from_value(wire).unwrap();
    assert_eq!(decoded.conversation_id, Some(conversation));
}
