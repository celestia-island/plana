//! Server tuning knobs.

use std::fmt;
use std::time::Duration;

use plana::jsonrpc::WireMode;

/// Environment variable carrying the [`RpcServerConfig::wire_mode`] spelling
/// (`legacy` / `dual` / `strict`). Unset means the migration default (`dual`);
/// `strict` is only ever entered by setting this (or the CLI flag) explicitly.
pub const WIRE_MODE_ENV: &str = "PLANA_RPC_WIRE_MODE";

/// Environment variable carrying [`RpcServerConfig::push_lane_capacity`].
pub const PUSH_LANE_CAPACITY_ENV: &str = "PLANA_RPC_PUSH_LANE_CAPACITY";

/// Default of [`RpcServerConfig::push_lane_capacity`].
pub const PUSH_LANE_CAPACITY_DEFAULT: usize = 256;

/// A tuning value that cannot be honoured.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConfigError {
    /// [`WIRE_MODE_ENV`] carried something other than `legacy` / `dual` /
    /// `strict`.
    WireMode(String),
    /// [`PUSH_LANE_CAPACITY_ENV`] was not a positive integer.
    PushLaneCapacity(String),
}

impl fmt::Display for ConfigError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::WireMode(raw) => write!(
                f,
                "{WIRE_MODE_ENV} must be legacy, dual or strict, got {raw:?}"
            ),
            Self::PushLaneCapacity(raw) => write!(
                f,
                "{PUSH_LANE_CAPACITY_ENV} must be a positive integer, got {raw:?}"
            ),
        }
    }
}

impl std::error::Error for ConfigError {}

/// Parse a wire-mode spelling. Shared by the env path and by services that
/// expose their own CLI flag, so the two can never disagree on what a name
/// means.
pub fn parse_wire_mode(raw: &str) -> Result<WireMode, ConfigError> {
    match raw {
        "legacy" => Ok(WireMode::Legacy),
        "dual" => Ok(WireMode::Dual),
        "strict" => Ok(WireMode::Strict),
        other => Err(ConfigError::WireMode(other.to_string())),
    }
}

/// Limits and timings for an [`crate::RpcServer`].
///
/// Defaults follow fleet parity: scepter's connection cap and frame/message
/// budgets, chest's WS-bridge data-lane capacity and 8s dispatch stall
/// limit, and an idle window sized as ~3x the 15s heartbeat cadence of
/// `@celestia-island/plana-rpc-client`.
#[derive(Debug, Clone)]
pub struct RpcServerConfig {
    /// Maximum number of concurrently open WebSocket connections. Additional
    /// upgrades are refused with HTTP 429 before the handshake.
    pub max_connections: usize,

    /// Maximum encoded WebSocket message size in bytes (default 4 MiB).
    pub max_message_bytes: usize,

    /// Maximum single WebSocket frame size in bytes (default 1 MiB).
    pub max_frame_bytes: usize,

    /// Close the connection with code 4000 when no inbound frame — including
    /// heartbeats — arrives within this window (default 45s).
    pub idle_timeout: Duration,

    /// Cancel and structurally error a dispatch that runs longer than this
    /// (default 8s, below the client's 10s ack window so a stalled handler
    /// does not read as a dead connection). Handlers must be
    /// cancellation-safe.
    ///
    /// **This is a liveness guard measured in seconds, never an upstream
    /// budget.** It exists to kill a wedged or runaway dispatch, not to bound
    /// how long an upstream may take: a handler whose upstream can outlive
    /// this window MUST answer immediately with a deferred op ref plus
    /// `expires_in` (`RpcRequestCtx::defer` / [`crate::DeferredOps`]) and
    /// settle the outcome later through `ops.result`. Raising this value is
    /// not the fix — a stall during a state-changing call can complete
    /// upstream and then be cancelled on the wire, spending the money or the
    /// quota with nothing returned. See the crate docs for the full policy.
    pub dispatch_stall_limit: Duration,

    /// Deferred-operation registry tuning: validity window, pending cap and
    /// retention cap for handlers that answer with an op ref instead of
    /// blocking the dispatch path (see [`crate::DeferredOpsConfig`]).
    pub deferred_ops: crate::deferred::DeferredOpsConfig,

    /// Wire dialect of this instance (default [`WireMode::Dual`]).
    ///
    /// - `legacy`: accept both inbound shapes, always answer in the legacy
    ///   shape. The pre-wire behaviour, for an instance still serving clients
    ///   that cannot take a `kind`.
    /// - `dual`: accept both; emit `kind` frames to peers that negotiated the
    ///   `kind` feature and the legacy shape to peers that did not. The
    ///   migration default.
    /// - `strict`: require `kind`; a legacy frame is refused with `-32600` +
    ///   `data.reason = "missing_kind"`. Only enter this explicitly, and only
    ///   after [`crate::WireMetrics`] has shown `legacy_frames = 0` for the
    ///   agreed soak window.
    pub wire_mode: WireMode,

    /// Bounded capacity of the push lane carrying events and op frames
    /// (default 256). The lane **drops and counts** on overflow instead of
    /// applying backpressure: a slow client must never block the reply lane or
    /// a worker that is settling an operation. The authoritative path for a
    /// long task is `op.status`, not the push lane.
    pub push_lane_capacity: usize,

    /// Bounded capacity of the reply lane carrying call responses (default
    /// 64). Backpressure propagates to the read loop when full; the control
    /// lane is unbounded and the push lane drops instead of blocking.
    ///
    /// The name predates the lane split (this was the single data lane); the
    /// field is kept so existing configurations keep working.
    pub data_lane_capacity: usize,

    /// How long one response may wait for room on the reply lane before
    /// the connection is declared WEDGED and torn down (default 2s;
    /// audit R1-JR-3). Without this budget a client that stops reading
    /// pins its connection slot forever: the read loop stalls inside the
    /// lane send, the idle timer never fires, and full occupancy makes
    /// the whole server answer 429. A wedged connection is closed — the
    /// client reconnects fresh.
    pub data_lane_send_timeout: Duration,

    /// Serve the built-in `Base.Heartbeat` → `Base.HeartbeatAck` service on
    /// the control lane (default on).
    pub heartbeat: bool,

    /// Topics one connection (as one principal) may subscribe to on the
    /// broadcast event hub (default 64). Only consulted when the server mounts
    /// the hub (`.event_fanout(true)`); a subscription past the budget is
    /// refused with `-32054` + `data.reason = "hub_capacity"` instead of
    /// growing the hub without a bound.
    pub hub_max_topics_per_connection: usize,
}

impl Default for RpcServerConfig {
    fn default() -> Self {
        Self {
            max_connections: 100,
            max_message_bytes: 4 * 1024 * 1024,
            max_frame_bytes: 1024 * 1024,
            idle_timeout: Duration::from_secs(45),
            dispatch_stall_limit: Duration::from_secs(8),
            deferred_ops: crate::deferred::DeferredOpsConfig::default(),
            wire_mode: WireMode::Dual,
            push_lane_capacity: PUSH_LANE_CAPACITY_DEFAULT,
            data_lane_capacity: 64,
            data_lane_send_timeout: Duration::from_secs(2),
            heartbeat: true,
            hub_max_topics_per_connection: crate::hub::DEFAULT_MAX_TOPICS_PER_CONNECTION,
        }
    }
}

impl RpcServerConfig {
    /// The defaults with the environment overrides applied.
    ///
    /// Precedence is env > default; a service that layers a config file on top
    /// reads the file itself and then calls [`RpcServerConfig::with_env`] so
    /// an operator can still override one value on the command line. Missing
    /// variables fall back to the default — the strict dialect is therefore
    /// only ever entered by naming it.
    pub fn from_env() -> Result<Self, ConfigError> {
        Self::default().with_env()
    }

    /// Apply [`WIRE_MODE_ENV`] and [`PUSH_LANE_CAPACITY_ENV`] to this config.
    pub fn with_env(self) -> Result<Self, ConfigError> {
        let wire_mode = std::env::var(WIRE_MODE_ENV).ok();
        let capacity = std::env::var(PUSH_LANE_CAPACITY_ENV).ok();
        self.apply_env(wire_mode, capacity)
    }

    /// Set the wire dialect.
    pub fn with_wire_mode(mut self, mode: WireMode) -> Self {
        self.wire_mode = mode;
        self
    }

    /// Set the push-lane capacity (clamped up to 1: a zero-capacity channel
    /// would refuse every frame).
    pub fn with_push_lane_capacity(mut self, capacity: usize) -> Self {
        self.push_lane_capacity = capacity.max(1);
        self
    }

    /// The pure part of [`RpcServerConfig::with_env`], so the parsing rules are
    /// testable without mutating the process environment.
    fn apply_env(
        mut self,
        wire_mode: Option<String>,
        capacity: Option<String>,
    ) -> Result<Self, ConfigError> {
        if let Some(raw) = wire_mode {
            self.wire_mode = parse_wire_mode(&raw)?;
        }
        if let Some(raw) = capacity {
            let parsed: usize = raw
                .parse()
                .map_err(|_| ConfigError::PushLaneCapacity(raw.clone()))?;
            if parsed == 0 {
                return Err(ConfigError::PushLaneCapacity(raw));
            }
            self.push_lane_capacity = parsed;
        }
        Ok(self)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The fleet baseline these values encode is a contract, not a taste:
    /// the stall limit is a liveness guard (raising it to fit a slow upstream
    /// is exactly the mistake the deferred-op primitive exists to remove),
    /// and the client-facing deferred window must stay in the published
    /// 10–30 minute band. The wire defaults: dual (never strict implicitly)
    /// and a bounded, droppable push lane.
    #[test]
    fn defaults_pin_the_fleet_baseline() {
        let config = RpcServerConfig::default();
        assert_eq!(
            config.dispatch_stall_limit,
            Duration::from_secs(8),
            "the 8s stall limit is a liveness guard and must not be raised"
        );
        assert!(config.dispatch_stall_limit < Duration::from_secs(60));
        assert_eq!(config.deferred_ops.ttl, Duration::from_secs(30 * 60));
        assert_eq!(
            config.deferred_ops.ttl.as_secs(),
            plana::jsonrpc::deferred::DEFAULT_CLIENT_TTL_SECS
        );
        assert!(
            config.deferred_ops.ttl.as_secs() >= plana::jsonrpc::deferred::MIN_CLIENT_TTL_SECS
                && config.deferred_ops.ttl.as_secs()
                    <= plana::jsonrpc::deferred::MAX_CLIENT_TTL_SECS,
            "the client-facing window must stay inside the published 10-30 minute band"
        );
        assert!(config.deferred_ops.max_pending > 0);
        assert!(config.deferred_ops.max_retained >= config.deferred_ops.max_pending);
        assert_eq!(
            config.wire_mode,
            WireMode::Dual,
            "the migration default is dual; strict is never implicit"
        );
        assert_eq!(config.push_lane_capacity, 256);
        assert_eq!(config.data_lane_capacity, 64);
        assert!(config.data_lane_send_timeout > Duration::ZERO);
        assert_eq!(
            config.hub_max_topics_per_connection, 64,
            "the hub budget is a documented default, not an accident"
        );
    }

    #[test]
    fn wire_mode_spellings_match_the_wire_enum() {
        for (raw, mode) in [
            ("legacy", WireMode::Legacy),
            ("dual", WireMode::Dual),
            ("strict", WireMode::Strict),
        ] {
            assert_eq!(parse_wire_mode(raw), Ok(mode));
            assert_eq!(
                serde_json::to_value(mode).expect("serialize"),
                serde_json::Value::String(raw.to_string()),
                "the CLI/env spelling must be the serde spelling"
            );
        }
        for raw in ["", "Dual", "strict ", "v1", "off"] {
            assert_eq!(
                parse_wire_mode(raw),
                Err(ConfigError::WireMode(raw.to_string())),
                "{raw:?} must not be silently read as a mode"
            );
        }
    }

    #[test]
    fn env_overrides_are_opt_in() {
        let untouched = RpcServerConfig::default()
            .apply_env(None, None)
            .expect("no overrides");
        assert_eq!(untouched.wire_mode, WireMode::Dual);
        assert_eq!(untouched.push_lane_capacity, 256);

        let overridden = RpcServerConfig::default()
            .apply_env(Some("strict".into()), Some("17".into()))
            .expect("explicit overrides");
        assert_eq!(overridden.wire_mode, WireMode::Strict);
        assert_eq!(overridden.push_lane_capacity, 17);

        assert_eq!(
            RpcServerConfig::default()
                .apply_env(Some("stric".into()), None)
                .unwrap_err(),
            ConfigError::WireMode("stric".into()),
            "a typo must fail loudly, not fall back to dual"
        );
        for raw in ["0", "-1", "many"] {
            assert_eq!(
                RpcServerConfig::default()
                    .apply_env(None, Some(raw.into()))
                    .unwrap_err(),
                ConfigError::PushLaneCapacity(raw.into()),
                "{raw:?}"
            );
        }
    }

    #[test]
    fn capacity_setters_never_produce_a_zero_channel() {
        let config = RpcServerConfig::default().with_push_lane_capacity(0);
        assert_eq!(config.push_lane_capacity, 1);
        let config = RpcServerConfig::default().with_wire_mode(WireMode::Legacy);
        assert_eq!(config.wire_mode, WireMode::Legacy);
    }
}
