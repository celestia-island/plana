//! Workspace & Polemos device registry types.

use serde::{Deserialize, Serialize};
use ts_rs::TS;

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[ts(export, export_to = "ws/workspace.ts")]
pub struct WorkspaceStatusParams {
    #[ts(type = "string")]
    pub workspace_id: uuid::Uuid,
    #[serde(default)]
    #[ts(optional)]
    pub display_name: Option<String>,
    #[serde(default)]
    pub connection_kind: String,
    #[serde(default)]
    #[ts(optional)]
    pub resolved_path: Option<String>,
    #[serde(default)]
    #[ts(optional)]
    pub remote_url: Option<String>,
    #[serde(default)]
    #[ts(optional)]
    pub branch: Option<String>,
    #[serde(default)]
    #[ts(optional)]
    pub host_id: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[ts(export, export_to = "ws/workspace.ts")]
pub struct PolemosDeviceInfo {
    #[ts(type = "string")]
    pub node_id: uuid::Uuid,
    pub name: String,
    pub address: String,
    pub status: String,
    #[serde(default)]
    #[ts(optional)]
    pub workspace_path: Option<String>,
    #[serde(default)]
    #[ts(optional)]
    pub ide_id: Option<String>,
    /// The engines this node hosts, by name and count, as evernight records
    /// them; `None` = not declared.
    // Not `#[ts(optional)]`: always emitted (`None` as `null`) so a merge-patch can clear it.
    #[serde(default)]
    pub stack_engines: Option<std::collections::BTreeMap<String, u32>>,
    /// The node this record was synthesised under (a bridge child of a bench);
    /// `None` = a top-level node.
    // Not `#[ts(optional)]`: always emitted (`None` as `null`) so a merge-patch can clear it.
    #[serde(default)]
    pub parent_node_id: Option<String>,
    /// The node the platform is controlled FROM (evernight's marking), false
    /// otherwise.
    #[serde(default)]
    pub control_plane: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[ts(export, export_to = "ws/workspace.ts")]
pub struct PolemosDeviceListParams {
    pub devices: Vec<PolemosDeviceInfo>,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[ts(export, export_to = "ws/workspace.ts")]
pub struct RegisterPolemosDeviceResponseParams {
    pub success: bool,
    #[serde(default)]
    #[ts(optional)]
    pub error: Option<String>,
    #[serde(default)]
    #[ts(optional)]
    pub device: Option<PolemosDeviceInfo>,
    /// The minted per-node credential, in clear, exactly once — on the reply to
    /// the operator's approval only. Mirrors the wire field of the same name;
    /// absent everywhere else.
    #[serde(default)]
    #[ts(optional)]
    pub registration_secret: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[ts(export, export_to = "ws/workspace.ts")]
pub struct SwitchWorkspaceResponseParams {
    pub success: bool,
    #[ts(type = "string")]
    pub workspace_id: uuid::Uuid,
    #[serde(default)]
    #[ts(optional)]
    pub error: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::PolemosDeviceInfo;
    use serde_json::json;

    const NODE_ID: &str = "3f6c1a2b-4d5e-4f60-8a7b-9c0d1e2f3a4b";

    #[test]
    fn roster_device_without_role_fields_decodes_to_the_defaults() {
        let legacy = json!({
            "node_id": NODE_ID,
            "name": "stand-a",
            "address": "198.51.100.10",
            "status": "online",
            "workspace_path": "/srv/workspaces",
            "ide_id": "ide-a",
        });
        let device: PolemosDeviceInfo =
            serde_json::from_value(legacy).expect("legacy roster payload decodes");
        assert!(device.stack_engines.is_none());
        assert!(device.parent_node_id.is_none());
        assert!(!device.control_plane);

        // The role fields are never omitted on the way out: an absent Option
        // goes out as `null`, the only spelling the client merge-patch reads
        // as "clear" (an omitted key is retained). The bool is emitted as
        // its default.
        let encoded = serde_json::to_value(&device).expect("device encodes");
        assert_eq!(encoded.get("stack_engines"), Some(&serde_json::Value::Null));
        assert_eq!(
            encoded.get("parent_node_id"),
            Some(&serde_json::Value::Null)
        );
        assert_eq!(encoded["control_plane"], json!(false));
    }

    #[test]
    fn roster_device_with_role_fields_round_trips_in_deterministic_order() {
        // Raw JSON with the stack_engines keys deliberately in reverse order:
        // a BTreeMap re-emits them sorted regardless of the incoming order.
        let payload = r#"{
            "node_id": "3f6c1a2b-4d5e-4f60-8a7b-9c0d1e2f3a4b",
            "name": "stand-a",
            "address": "198.51.100.10",
            "status": "online",
            "workspace_path": "/srv/workspaces",
            "ide_id": "ide-a",
            "stack_engines": {"evernight": 1, "arona": 2},
            "parent_node_id": "bench-01",
            "control_plane": true
        }"#;
        let device: PolemosDeviceInfo =
            serde_json::from_str(payload).expect("role-bearing roster payload decodes");
        // The map is a BTreeMap BY TYPE, which is what makes the iteration
        // order (and so the wire's key order) a guarantee rather than a
        // coincidence of the hasher: a HashMap regression fails to compile
        // here instead of passing half the time.
        let engines_map: &std::collections::BTreeMap<String, u32> = device
            .stack_engines
            .as_ref()
            .expect("stack_engines present");
        let engines: Vec<(&str, u32)> = engines_map
            .iter()
            .map(|(name, count)| (name.as_str(), *count))
            .collect();
        assert_eq!(engines, vec![("arona", 2), ("evernight", 1)]);
        assert_eq!(device.parent_node_id.as_deref(), Some("bench-01"));
        assert!(device.control_plane);

        let encoded = serde_json::to_string(&device).expect("device encodes");
        let arona = encoded.find("\"arona\"").expect("arona key present");
        let evernight = encoded
            .find("\"evernight\"")
            .expect("evernight key present");
        assert!(
            arona < evernight,
            "stack_engines must serialise in sorted key order: {encoded}"
        );

        let expected: serde_json::Value =
            serde_json::from_str(payload).expect("payload is valid json");
        let actual: serde_json::Value =
            serde_json::from_str(&encoded).expect("encoded roster is valid json");
        assert_eq!(actual, expected);
    }
}
