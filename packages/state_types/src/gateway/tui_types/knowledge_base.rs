//! Knowledge-base (document / RAG) wire types.
//!
//! Requests travel client to server as `Sync.CreateKnowledgeBase`,
//! `Sync.AddDocument`, `Sync.QueryKnowledgeBase`, the base CRUD and the
//! subscription CRUD; every `*Response` is the server's one-way reply
//! (`groups::knowledge_base`, `message/types/groups.rs:497`, lists the names and
//! directions).
//!
//! Field names and enum variant names are the JSON keys and values verbatim:
//! none of these types carries a `rename` or `rename_all`.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

/// Indexing lifecycle of one knowledge base, reported as `KnowledgeBaseInfo.status`.
///
/// Wire form: unit variants serialize as their exact name (`"Ready"`, no
/// `rename_all`), and the TS binding pins the same four literals
/// (`packages/celestia-types/bindings/ws/core.ts:17`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum KnowledgeBaseStatus {
    /// No index build has run for this base yet.
    Uninitialized,
    /// An index build is running.
    Indexing,
    /// The index is built and the base is queryable.
    Ready,
    /// The last index build failed; no error text is carried, the payload has no
    /// field for it.
    Error,
}

/// Embedding backend of a knowledge base, chosen in `CreateKnowledgeBaseRequest`
/// and echoed by `KnowledgeBaseInfo`.
///
/// Wire form: exact variant names (`"OpenAiSmall"`,
/// `packages/celestia-types/bindings/ws/core.ts:15`). The concrete hosted model
/// id is not part of the protocol; only `Custom` names an endpoint, through
/// `custom_embedding_endpoint`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum EmbeddingModel {
    /// Small hosted OpenAI embedding model.
    OpenAiSmall,
    /// Large hosted OpenAI embedding model.
    OpenAiLarge,
    /// Ada-generation OpenAI embedding model.
    OpenAiAda,
    /// No built-in model: the base calls `custom_embedding_endpoint` instead.
    Custom,
}

/// Kind of source a subscription pulls documents from, sent in
/// `CreateSubscriptionRequest`.
///
/// Wire form: exact variant names (`"GitHubRepo"` and so on); the variants
/// decide how the request's `url` is read.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum SubscriptionType {
    /// A GitHub repository, as opposed to a generic git remote.
    GitHubRepo,
    /// A git remote hosted somewhere other than GitHub.
    GitRepo,
    /// A web page or site crawled into documents.
    Website,
    /// An RSS or Atom feed.
    Rss,
    /// A directory on the server's filesystem.
    LocalDirectory,
}

/// Sync state of one subscription.
///
/// No `SyncMessage` variant in this crate carries it yet: bases report only
/// `KnowledgeBaseStatus` and `subscription_count`. Wire form: exact variant
/// names (`"NotSynced"` and so on).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum SubscriptionStatus {
    /// Never synced since it was created.
    NotSynced,
    /// A sync run is in flight.
    Syncing,
    /// The last sync run finished successfully.
    Synced,
    /// The last sync run failed.
    Error,
    /// Automatic syncing is switched off until the subscription is resumed.
    Paused,
}

/// Indexing state of a single document.
///
/// As with `SubscriptionStatus`, nothing in this crate's `SyncMessage` carries
/// it yet: `AddDocumentResponse` only reports the new document id. Wire form:
/// exact variant names (`"Pending"` and so on).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum DocumentStatus {
    /// Stored, but not handed to the indexer yet.
    Pending,
    /// Embedding and indexing are in flight.
    Indexing,
    /// Indexed and therefore retrievable.
    Indexed,
    /// Indexing failed for this document.
    Error,
}

yuuka::derive_struct!(
    #[derive(Serialize, Deserialize)]
    #[no_default]
    #[macro_export]
    /// Body of `Sync.CreateKnowledgeBase` (client to server); answered by
    /// `CreateKnowledgeBaseResponse`.
    pub CreateKnowledgeBaseRequest {
        /// Label of the new base; identity is the generated `knowledge_base_id`, not this
        /// name.
        name: String,
        /// Free-text description for the dashboard; absent means none.
        #[serde(default)]
        description: Option<String>,
        /// Backend that builds the index; absent means the server chooses one.
        #[serde(default)]
        embedding_model: Option<EmbeddingModel>,
        /// Endpoint to call when `embedding_model` is `Custom`; not used by the hosted
        /// choices.
        #[serde(default)]
        custom_embedding_endpoint: Option<String>,
        /// Tags matched by `KnowledgeBaseFilters.tags`; absent means no tags.
        #[serde(default)]
        tags: Vec<String>,
    }
);

yuuka::derive_struct!(
    #[derive(Serialize, Deserialize)]
    #[no_default]
    #[macro_export]
    /// Reply to `Sync.CreateKnowledgeBase` (server to client).
    pub CreateKnowledgeBaseResponse {
        /// Id of the created base - the handle every later request uses.
        knowledge_base_id: Uuid,
        /// Whether the base was created; on `false` only `error` is meaningful.
        success: bool,
        /// Failure reason; optional, so senders omit it on success.
        #[serde(default)]
        error: Option<String>,
    }
);

yuuka::derive_struct!(
    #[derive(Serialize, Deserialize)]
    #[no_default]
    #[macro_export]
    /// Body of `Sync.AddDocument` (client to server): one document to store.
    pub AddDocumentRequest {
        /// Base the document is added to.
        knowledge_base_id: Uuid,
        /// Raw document text - this is what the base embeds for retrieval.
        content: String,
        /// Title shown with the document and echoed per result chunk; absent means
        /// untitled.
        #[serde(default)]
        title: Option<String>,
        /// Origin URL when the document came from the web; absent means no source.
        #[serde(default)]
        source_url: Option<String>,
        /// Caller string metadata stored with the document; arbitrary keys, absent means
        /// none.
        #[serde(default)]
        metadata: Option<std::collections::HashMap<String, String>>,
    }
);

yuuka::derive_struct!(
    #[derive(Serialize, Deserialize)]
    #[no_default]
    #[macro_export]
    /// Reply to `Sync.AddDocument` (server to client).
    pub AddDocumentResponse {
        /// Id assigned to the stored document.
        document_id: Uuid,
        /// Whether the document was accepted for indexing.
        success: bool,
        /// Failure reason; optional, omitted on success.
        #[serde(default)]
        error: Option<String>,
    }
);

yuuka::derive_struct!(
    #[derive(Serialize, Deserialize)]
    #[no_default]
    #[macro_export]
    /// Body of `Sync.QueryKnowledgeBase` (client to server): a retrieval query.
    pub QueryKnowledgeBaseRequest {
        /// Base to search; absent means the choice is left to the server and is not
        /// pinned by this type.
        #[serde(default)]
        knowledge_base_id: Option<Uuid>,
        /// Query text, embedded and matched against the base's index.
        query: String,
        /// Upper bound on returned chunks; absent means the server default.
        #[serde(default)]
        top_k: Option<usize>,
        /// Lower score bound for returned chunks; absent means the server default (the
        /// score scale is not pinned here, see `QueryResultChunk.score`).
        #[serde(default)]
        score_threshold: Option<f64>,
    }
);

/// One retrieved passage inside `QueryKnowledgeBaseResponse`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct QueryResultChunk {
    /// Document the passage came from, as returned by `AddDocumentResponse`.
    pub document_id: Uuid,
    /// Title of that document when it had one.
    #[serde(default)]
    pub document_title: Option<String>,
    /// The retrieved passage text.
    pub content: String,
    /// Ranking score of the passage; the scale is not pinned by this crate
    /// (`score_threshold` filters on the same value).
    pub score: f64,
    /// Origin URL of the source document when it had one.
    #[serde(default)]
    pub source_url: Option<String>,
}

yuuka::derive_struct!(
    #[derive(Serialize, Deserialize)]
    #[no_default]
    #[macro_export]
    /// Reply to `Sync.QueryKnowledgeBase` (server to client).
    pub QueryKnowledgeBaseResponse {
        /// Retrieved passages; empty when nothing passed the threshold.
        results: Vec<QueryResultChunk>,
        /// Whether the query executed; on `false` only `error` is meaningful.
        success: bool,
        /// Failure reason; optional, omitted on success.
        #[serde(default)]
        error: Option<String>,
    }
);

yuuka::derive_struct!(
    #[derive(Serialize, Deserialize)]
    #[no_default]
    #[macro_export]
    /// Body of `Sync.CreateSubscription` (client to server): attach a sync source to a
    /// base.
    pub CreateSubscriptionRequest {
        /// Base the synced documents are added to.
        knowledge_base_id: Uuid,
        /// Kind of source being subscribed; decides how `url` is read.
        subscription_type: SubscriptionType,
        /// Address of the source (repository, site or feed) as the server should fetch
        /// it.
        url: String,
        /// Filesystem path the sync reads, for source kinds that live on disk; absent
        /// means not a local source.
        #[serde(default)]
        sync_path: Option<String>,
        /// Hours between automatic sync runs; absent means the server's schedule.
        #[serde(default)]
        sync_interval_hours: Option<u64>,
        /// Display name of the subscription; absent means server-derived.
        #[serde(default)]
        name: Option<String>,
    }
);

yuuka::derive_struct!(
    #[derive(Serialize, Deserialize)]
    #[no_default]
    #[macro_export]
    /// Reply to `Sync.CreateSubscription` (server to client).
    pub CreateSubscriptionResponse {
        /// Id of the created subscription, used by the sync and delete requests.
        subscription_id: Uuid,
        /// Whether the subscription was created.
        success: bool,
        /// Failure reason; optional, omitted on success.
        #[serde(default)]
        error: Option<String>,
    }
);

yuuka::derive_struct!(
    #[derive(Serialize, Deserialize)]
    #[no_default]
    #[macro_export]
    /// Body of `Sync.SyncSubscription` (client to server): run a sync now.
    pub SyncSubscriptionRequest {
        /// Subscription to run now; its base, source kind and schedule are already stored
        /// server-side.
        subscription_id: Uuid,
        /// `Some(true)` asks for a full re-fetch instead of the usual incremental update;
        /// absent means the sender left the choice to the server.
        #[serde(default)]
        force_full_sync: Option<bool>,
    }
);

yuuka::derive_struct!(
    #[derive(Serialize, Deserialize)]
    #[no_default]
    #[macro_export]
    /// Reply to `Sync.SyncSubscription` (server to client): what the run changed.
    pub SyncSubscriptionResponse {
        /// Whether the sync run completed.
        success: bool,
        /// Failure reason; optional, omitted on success.
        #[serde(default)]
        error: Option<String>,
        /// Documents the run added; absent means the sender reported no count.
        #[serde(default)]
        added_documents: Option<usize>,
        /// Documents the run rewrote; absent means the sender reported no count.
        #[serde(default)]
        updated_documents: Option<usize>,
        /// Documents the run dropped because the source no longer has them; absent means
        /// the sender reported no count.
        #[serde(default)]
        deleted_documents: Option<usize>,
    }
);

yuuka::derive_struct!(
    #[derive(Serialize, Deserialize)]
    #[no_default]
    #[macro_export]
    /// Reply to `Sync.DeleteSubscription`; the request itself carries only a
    /// `subscription_id` (`SyncMessage::DeleteSubscription`).
    pub DeleteSubscriptionResponse {
        /// Whether the subscription was removed.
        success: bool,
        /// Failure reason, for example an unknown id; optional, omitted on success.
        #[serde(default)]
        error: Option<String>,
    }
);

yuuka::derive_struct!(
    #[derive(Serialize, Deserialize)]
    #[macro_export]
    /// Optional filter set on `Sync.ListKnowledgeBases`. Both fields are optional and
    /// the type derives `Default`, so the default value filters nothing.
    pub KnowledgeBaseFilters {
        /// Only list bases in this lifecycle state; absent means any status.
        #[serde(default)]
        status: Option<KnowledgeBaseStatus>,
        /// Only list bases carrying these tags; absent means no tag filter.
        #[serde(default)]
        tags: Option<Vec<String>>,
    }
);

yuuka::derive_struct!(
    #[derive(Serialize, Deserialize)]
    #[no_default]
    #[macro_export]
    /// One knowledge base as returned by `Sync.GetKnowledgeBase` and
    /// `Sync.ListKnowledgeBases`.
    pub KnowledgeBaseInfo {
        /// Id every request that targets this base uses.
        id: Uuid,
        /// Display name given at creation.
        name: String,
        /// Free-text description; absent means none was set.
        #[serde(default)]
        description: Option<String>,
        /// Index lifecycle state of this base.
        status: KnowledgeBaseStatus,
        /// Backend the base was created with; absent means the server default is in use.
        #[serde(default)]
        embedding_model: Option<EmbeddingModel>,
        /// Endpoint of the `Custom` backend; absent for the hosted choices.
        #[serde(default)]
        custom_embedding_endpoint: Option<String>,
        /// Number of documents indexed in the base.
        document_count: usize,
        /// Number of sync subscriptions attached to the base.
        subscription_count: usize,
        /// Tags set at creation; absent means the empty list.
        #[serde(default)]
        tags: Vec<String>,
        /// Creation time, RFC 3339 on the wire (`DateTime<Utc>`).
        created_at: DateTime<Utc>,
        /// Last modification time in the same format; the celestia-types mirror sends
        /// both stamps as plain strings
        /// (`packages/celestia-types/src/ws/services/knowledge_base.rs:42`).
        updated_at: DateTime<Utc>,
    }
);

yuuka::derive_struct!(
    #[derive(Serialize, Deserialize)]
    #[no_default]
    #[macro_export]
    /// Reply to `Sync.DeleteKnowledgeBase`; the request itself carries only a
    /// `knowledge_base_id` (`SyncMessage::DeleteKnowledgeBase`).
    pub DeleteKnowledgeBaseResponse {
        /// Whether the base and its documents were removed.
        success: bool,
        /// Failure reason, for example an unknown id; optional, omitted on success.
        #[serde(default)]
        error: Option<String>,
    }
);
