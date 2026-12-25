//! Protocol-version negotiation and the server identity.
//!
//! MCP ships dated protocol revisions (`2024-11-05`, `2025-03-26`, …) and a
//! client asks for the newest one it knows. A server that speaks only some of
//! them answers with one it does speak, and the client continues on that
//! basis. The rule here tolerates revisions this leg has never heard of —
//! harnesses move faster than the family — so an unknown **newer** request is
//! answered with the newest supported revision, never with an error.

use serde::{Deserialize, Serialize};

/// The protocol revisions this leg speaks, oldest first.
///
/// `2025-03-26` is the newest revision whose Streamable HTTP wire form the
/// family has exercised end to end, and both live harnesses tried so far
/// (DSH and OpenCode) ask for a newer one yet run on this answer. A later
/// revision is added here only after the same check.
pub const SUPPORTED_PROTOCOL_VERSIONS: [&str; 2] = ["2024-11-05", "2025-03-26"];

/// The newest entry of [`SUPPORTED_PROTOCOL_VERSIONS`].
pub const LATEST_PROTOCOL_VERSION: &str = "2025-03-26";

/// The protocol revisions the **Streamable HTTP** leg answers by default.
///
/// `2024-11-05` belongs to the stdio leg only: that revision's HTTP transport
/// was HTTP+SSE, which this leg does not speak (a GET is `405`). A client
/// requesting `2024-11-05` over HTTP is therefore answered `2025-03-26`, the
/// revision Streamable HTTP was introduced in. `McpServer::with_versions`
/// overrides the set for both legs.
pub const STREAMABLE_HTTP_PROTOCOL_VERSIONS: [&str; 1] = ["2025-03-26"];

/// The first MCP revision that no longer admits JSON-RPC batch arrays
/// (removed in the `2025-06-18` changelog).
pub const BATCHING_REMOVED_IN: &str = "2025-06-18";

/// Identity advertised in the `initialize` result as `serverInfo`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ServerInfo {
    /// The server name; harnesses often namespace tools with it.
    pub name: String,
    /// The server version, any string the operator recognises.
    pub version: String,
}

impl ServerInfo {
    /// Build the identity from a name and a version.
    #[must_use]
    pub fn new(name: impl Into<String>, version: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            version: version.into(),
        }
    }
}

/// A non-empty, ascending set of protocol revisions the server may answer an
/// `initialize` with. Built through [`VersionSet::new`], which sorts and
/// de-duplicates, so the negotiation invariants hold by construction.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VersionSet {
    versions: Vec<String>,
}

/// Why [`VersionSet::new`] refused its input.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum VersionSetError {
    /// No revision was named; a server must be able to answer something.
    #[error("a protocol version set must name at least one revision")]
    Empty,
}

impl VersionSet {
    /// Collect the revisions the server speaks, in any order.
    ///
    /// # Errors
    ///
    /// [`VersionSetError::Empty`] when no revision is named.
    pub fn new<'a>(versions: impl IntoIterator<Item = &'a str>) -> Result<Self, VersionSetError> {
        let mut versions: Vec<String> = versions.into_iter().map(str::to_owned).collect();
        versions.sort();
        versions.dedup();
        if versions.is_empty() {
            return Err(VersionSetError::Empty);
        }
        Ok(Self { versions })
    }

    /// The newest revision in the set.
    #[must_use]
    pub fn latest(&self) -> &str {
        self.versions
            .last()
            .expect("a VersionSet holds at least one revision by construction")
    }

    /// The oldest revision in the set.
    #[must_use]
    pub fn oldest(&self) -> &str {
        &self.versions[0]
    }

    /// The revisions, oldest first.
    #[must_use]
    pub fn as_slice(&self) -> &[String] {
        &self.versions
    }

    /// Whether a JSON-RPC batch array is accepted at the highest revision
    /// this set can negotiate to.
    ///
    /// Batching is a property of the negotiated revision: `2024-11-05` and
    /// `2025-03-26` allow it, `2025-06-18` and later refuse it. The highest
    /// revision the set holds is the most permissive answer a client may
    /// receive, so the rule is "allowed while the newest supported revision
    /// is below [`BATCHING_REMOVED_IN`]".
    #[must_use]
    pub fn batching_allowed(&self) -> bool {
        self.latest() < BATCHING_REMOVED_IN
    }

    /// The default set of the **stdio** leg: every revision in
    /// [`SUPPORTED_PROTOCOL_VERSIONS`].
    #[must_use]
    pub fn stdio_default() -> Self {
        Self::default()
    }

    /// The default set of the **Streamable HTTP** leg:
    /// [`STREAMABLE_HTTP_PROTOCOL_VERSIONS`].
    #[must_use]
    pub fn streamable_http_default() -> Self {
        Self {
            versions: STREAMABLE_HTTP_PROTOCOL_VERSIONS
                .iter()
                .map(|revision| (*revision).to_owned())
                .collect(),
        }
    }

    /// Pick the revision to answer an `initialize` that asked for
    /// `requested`.
    ///
    /// Revisions compare as plain strings: MCP dates are `YYYY-MM-DD`, which
    /// sorts chronologically, and any other spelling lands on one side of
    /// them. The rule is "the highest supported revision that is not above
    /// the request"; when every supported revision is above the request (a
    /// request older than the oldest one) the oldest supported revision is
    /// answered — a server may answer a revision other than the requested one,
    /// and the client decides whether it can proceed on it:
    ///
    /// | request | answer |
    /// | --- | --- |
    /// | a supported revision | that revision |
    /// | absent | [`Self::latest`] |
    /// | newer than every supported revision | [`Self::latest`] |
    /// | between two supported revisions | the higher one below it |
    /// | older than every supported revision | [`Self::oldest`] |
    #[must_use]
    pub fn negotiate(&self, requested: Option<&str>) -> &str {
        let Some(requested) = requested else {
            return self.latest();
        };
        self.versions
            .iter()
            .rev()
            .find(|supported| supported.as_str() <= requested)
            .map(String::as_str)
            .unwrap_or_else(|| self.oldest())
    }
}

impl Default for VersionSet {
    fn default() -> Self {
        Self {
            versions: SUPPORTED_PROTOCOL_VERSIONS
                .iter()
                .map(|revision| (*revision).to_owned())
                .collect(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn default() -> VersionSet {
        VersionSet::default()
    }

    fn negotiated(requested: Option<&str>) -> String {
        default().negotiate(requested).to_owned()
    }

    /// Every row of the negotiation table on the default set.
    /// MUT:version-fallback
    #[test]
    fn negotiation_picks_the_highest_supported_revision_not_above_the_request() {
        assert_eq!(
            negotiated(Some("2024-11-05")),
            "2024-11-05",
            "exact: oldest"
        );
        assert_eq!(
            negotiated(Some("2025-03-26")),
            "2025-03-26",
            "exact: newest"
        );
        // DSH and OpenCode ask for this one; answering it would claim a
        // revision whose wire form was never exercised, so the newest
        // supported one is answered instead and both harnesses proceed.
        assert_eq!(
            negotiated(Some("2025-11-25")),
            "2025-03-26",
            "newer than any supported"
        );
        assert_eq!(
            negotiated(Some("2025-01-15")),
            "2024-11-05",
            "between two supported: the higher one BELOW the request"
        );
        assert_eq!(
            negotiated(Some("2020-01-01")),
            "2024-11-05",
            "older than any supported"
        );
        assert_eq!(negotiated(None), "2025-03-26", "absent: latest");
    }

    #[test]
    fn version_set_sorts_deduplicates_and_refuses_to_be_empty() {
        let set = VersionSet::new(["2025-03-26", "2024-11-05", "2025-03-26"]).unwrap();
        assert_eq!(set.as_slice(), ["2024-11-05", "2025-03-26"]);
        assert_eq!(set.oldest(), "2024-11-05");
        assert_eq!(set.latest(), "2025-03-26");
        assert_eq!(VersionSet::new([]), Err(VersionSetError::Empty));
        assert_eq!(
            VersionSet::new(["2025-11-25"])
                .unwrap()
                .negotiate(Some("2025-03-26")),
            "2025-11-25",
            "older than the only revision: that revision"
        );
    }

    #[test]
    fn default_version_set_is_the_supported_revisions() {
        assert_eq!(default().as_slice(), SUPPORTED_PROTOCOL_VERSIONS);
        assert_eq!(default().latest(), LATEST_PROTOCOL_VERSION);
        assert_eq!(VersionSet::stdio_default(), default());
        assert_eq!(
            VersionSet::streamable_http_default().as_slice(),
            ["2025-03-26"]
        );
        assert_eq!(ServerInfo::new("a", "1").name, "a");
    }

    /// Batch acceptance follows the newest revision a set can negotiate to:
    /// both default sets allow it, a set reaching `2025-06-18` does not.
    /// MUT:batch-version-gate
    #[test]
    fn batching_is_allowed_below_the_removal_revision_only() {
        assert!(VersionSet::stdio_default().batching_allowed());
        assert!(VersionSet::streamable_http_default().batching_allowed());
        assert!(VersionSet::new(["2025-03-26"]).unwrap().batching_allowed());
        assert!(!VersionSet::new(["2025-06-18"]).unwrap().batching_allowed());
        assert!(
            !VersionSet::new(["2025-03-26", "2025-06-18"])
                .unwrap()
                .batching_allowed()
        );
        assert!(!VersionSet::new(["2025-11-25"]).unwrap().batching_allowed());
        assert_eq!(BATCHING_REMOVED_IN, "2025-06-18");
    }
}
