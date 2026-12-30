use std::path::Path;
use std::sync::{Arc, Mutex};

use crate::extract::Json;
use crate::extract::{Path as AxumPath, Query};
use axum::extract::State;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, patch, post, put};
use axum::Router;
use chrono::{SecondsFormat, Utc};
use robroz_contract::{
    AddMember, CreateGroup, CreateSchedule, CreateTask, ErrorBody, Event, Group, Groups, Member,
    Message, MessageKind, PostMessage, Schedule, Task, TaskState, WaitingFor,
};
use rusqlite::{params, Connection};
use uuid::Uuid;

mod approvals;
pub mod auth;
mod bro_runtime;
mod bros;
mod choices;
mod components;
mod context;
mod cross_tasks;
mod delegations;
pub mod drafts;
mod env_num;
mod error_code;
pub mod event_log;
mod extract;
mod failure;
pub(crate) mod follow_ups;
pub mod group_projection;
mod group_settings;
mod groups;
mod handoff;
mod images;
mod mcp;
mod mcp_proposals;
mod mcp_tools;
mod memories;
mod memory_retrieval;
mod model_settings;
mod progress;
mod proposals;
pub mod protocol_session;
mod pump;
pub mod push;
mod queue;
pub mod recorded_steps;
pub mod responder;
pub mod review;
mod router;
mod routine_proposals;
mod routines;
mod sandbox;
mod say;
mod schedule;
mod search;
mod secret_requests;
mod settings;
mod skills;
mod steps;
pub mod stream;
mod text;
mod threads;
mod timeouts;
mod tools;
mod triggers;
pub mod turns;
mod unread;
pub mod usage;
mod user_tokens;
mod users;
mod voice;
pub use users::{CurrentTokenId, CurrentUser};
pub mod watchdog;

pub use pump::{pump, pump_with, Db, PumpConfig};
pub use sandbox::DockerSandbox;
pub use schedule::{tick, TickReport};

use sandbox::Sandbox;

/// Default root for per-task control dirs, outside the group volumes.
pub const DEFAULT_CONTROL_ROOT: &str = "./data/control";

const TENANT_ID: &str = "local";

/// Check the process environment for a conflicting or invalid model key.
/// Incomplete model env (missing URL or name) is not an error.
pub fn validate_model_env() -> Result<(), String> {
    model_settings::env_key_conflict()
}

#[derive(Clone)]
pub struct Host {
    db: Arc<Mutex<Connection>>,
    volumes_root: std::path::PathBuf,
    control_root: std::path::PathBuf,
    image: String,
    get_limit: u64,
    token: Option<auth::ApiToken>,
    trusted_proxies: auth::TrustedProxies,
    model: Option<Arc<dyn robroz_model::Model>>,
    mcp: Arc<dyn crate::mcp_tools::McpRuntime>,
    /// Set by [`Host::with_offloaded_steps`]: model steps run off the pump
    /// thread, and [`Host::watchdog_once`] watches them.
    offload: Option<Arc<Mutex<pump::Offload>>>,
    /// Test hook: review with this instead of the configured model.
    reviewer: Option<Arc<dyn review::Reviewer>>,
    /// Test hook: let a [`Host::with_model`] fake split tasks too. A model
    /// from the settings or env always uses the Router.
    router_with_override: bool,
    /// Cancel a step past this ([`timeouts`]). Set by
    /// [`Host::with_offloaded_steps`] and [`Host::with_step_timeout`].
    step_timeout: Option<std::time::Duration>,
    /// One bro answers a group message that names nobody
    /// ([`responder`]). On by default; `ROBROZ_SINGLE_RESPONDER=0` turns it off.
    single_responder: bool,
    /// Test hook: pick the bro with this instead of a model.
    selector: Option<Arc<dyn responder::Selector>>,
    /// Poll, keep-alive, lifetime and count limits of live streams.
    stream: stream::StreamConfig,
    /// Live streams open right now, against [`stream::StreamConfig::max_streams`].
    open_streams: Arc<std::sync::atomic::AtomicUsize>,
    /// External sender for Wave 5 draft cards (`POST /api/drafts/{id}/send`).
    draft_sender: Arc<dyn drafts::DraftSender>,
    /// Web Push runtime (contract-v0.4.15): VAPID keys, resolver, transport, live SSE tracker.
    push: push::PushRuntime,
}

/// Mode 0600 on the database and its journal, so other users on the machine
/// cannot read it. The host process also sets umask 0077 in `main`, so a
/// newly created file is already 0600; this covers an older, looser file.
fn tighten_db_file_mode(db_path: &Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let path = db_path.to_string_lossy();
        for suffix in ["", "-wal", "-shm", "-journal"] {
            let p = std::path::PathBuf::from(format!("{path}{suffix}"));
            if let Ok(meta) = std::fs::metadata(&p) {
                let mut perm = meta.permissions();
                perm.set_mode(0o600);
                let _ = std::fs::set_permissions(&p, perm);
            }
        }
    }
    #[cfg(not(unix))]
    let _ = db_path;
}

impl Host {
    pub fn open(
        db_path: &Path,
        volumes_root: impl Into<std::path::PathBuf>,
        image: impl Into<String>,
    ) -> rusqlite::Result<Self> {
        let conn = Connection::open(db_path)?;
        conn.busy_timeout(std::time::Duration::from_secs(5))?;
        init_schema(&conn)?;
        // After schema setup so a WAL or SHM created on open is also 0600.
        tighten_db_file_mode(db_path);
        let push = push::PushRuntime::open(db_path).map_err(|msg| {
            rusqlite::Error::FromSqlConversionFailure(
                0,
                rusqlite::types::Type::Text,
                msg.into(),
            )
        })?;
        Ok(Self {
            db: Arc::new(Mutex::new(conn)),
            volumes_root: volumes_root.into(),
            control_root: std::path::PathBuf::from(DEFAULT_CONTROL_ROOT),
            image: image.into(),
            get_limit: get_limit_from_env(),
            token: None,
            trusted_proxies: auth::TrustedProxies::default(),
            model: None,
            mcp: crate::mcp_tools::real_mcp(),
            offload: None,
            reviewer: None,
            router_with_override: false,
            step_timeout: None,
            single_responder: true,
            selector: None,
            stream: stream::StreamConfig::default(),
            open_streams: Arc::default(),
            draft_sender: Arc::new(drafts::NoopDraftSender),
            push,
        })
    }

    /// Limits for `GET /api/groups/{id}/stream` ([`stream::StreamConfig`]).
    /// The binary passes [`stream::StreamConfig::from_env`].
    pub fn with_stream_config(mut self, config: stream::StreamConfig) -> Self {
        self.stream = config;
        self
    }

    /// Root for per-task control dirs (`{root}/{taskId}/takeover`). Only the host
    /// writes there; containers get their own task dir read-only at `/control`.
    pub fn with_control_root(mut self, control_root: impl Into<std::path::PathBuf>) -> Self {
        self.control_root = control_root.into();
        self
    }

    /// Require `Authorization: Bearer <token>` on every request. `None` keeps it open.
    pub fn with_token(mut self, token: Option<auth::ApiToken>) -> Self {
        self.token = token;
        self
    }

    /// Reverse proxies allowed to supply `X-Forwarded-For` for token rate limiting (#234).
    pub fn with_trusted_proxies(mut self, trusted_proxies: auth::TrustedProxies) -> Self {
        self.trusted_proxies = trusted_proxies;
        self
    }

    /// Let bros think with `model`. Tests pass a fake this way. Production
    /// leaves this unset so each pump reads the latest settings and env.
    pub fn with_model(mut self, model: Option<Arc<dyn robroz_model::Model>>) -> Self {
        self.model = model;
        self
    }

    /// Let the [`Host::with_model`] fake go through the Router ([`router`]).
    /// Off by default so tests with scripted models see no split call.
    pub fn with_router(mut self, on: bool) -> Self {
        self.router_with_override = on;
        self
    }

    /// Stop every pooled MCP server process. The binary calls this on
    /// SIGTERM / Ctrl-C before it exits. Blocks for at most a few seconds.
    pub fn shutdown_mcp(&self) {
        self.mcp.shutdown();
    }

    /// Swap the MCP connector. Tests pass a fake; production keeps the
    /// pooled official client ([`robroz_mcp::McpPool`]).
    pub fn with_mcp(mut self, mcp: Arc<dyn crate::mcp_tools::McpRuntime>) -> Self {
        self.mcp = mcp;
        self
    }

    /// Run each task's model call and tool calls on its own thread instead of
    /// the pump thread, and keep a [`watchdog::Watchdog`] with `cfg`. The
    /// binary turns this on; tests leave it off so one pump pass does a whole
    /// start.
    pub fn with_offloaded_steps(mut self, cfg: watchdog::WatchdogConfig) -> Self {
        self.offload = Some(Arc::new(Mutex::new(pump::Offload::new(cfg))));
        self.step_timeout = Some(cfg.step_timeout);
        self
    }

    /// Cancel a step that runs longer than `timeout`: its container is
    /// stopped and the task ends `done` + 「没写出结果」. `None` never cancels.
    /// [`Host::with_offloaded_steps`] sets this from its Watchdog config.
    pub fn with_step_timeout(mut self, timeout: Option<std::time::Duration>) -> Self {
        self.step_timeout = timeout;
        self
    }

    /// Let one bro answer a group message that names nobody (the default),
    /// or with `false` give every bro a turn as before ([`responder`]).
    pub fn with_single_responder(mut self, on: bool) -> Self {
        self.single_responder = on;
        self
    }

    /// Pick the answering bro with `selector` instead of a model. Tests only.
    #[cfg(test)]
    pub(crate) fn with_selector(mut self, selector: Arc<dyn responder::Selector>) -> Self {
        self.selector = Some(selector);
        self
    }

    /// Review with `reviewer` instead of the configured model. Tests pass a fake.
    pub fn with_reviewer(mut self, reviewer: Arc<dyn review::Reviewer>) -> Self {
        self.reviewer = Some(reviewer);
        self
    }

    /// Configure the external sender used by `POST /api/drafts/{id}/send`.
    pub fn with_draft_sender(mut self, sender: Arc<dyn drafts::DraftSender>) -> Self {
        self.draft_sender = sender;
        self
    }

    /// One auto-review pass at `now`: expire approval cards whose `expiresAt`
    /// has passed (`denied` + 「审批已过期」), then review cards waiting for
    /// review. Model calls happen without the DB lock. The binary runs this
    /// on its own thread so a slow review never holds up the pump.
    pub fn review_once(&self, now: chrono::DateTime<Utc>) -> rusqlite::Result<()> {
        {
            let mut conn = self.db.lock().expect("sqlite connection lock poisoned");
            for id in review::expire_due(&mut conn, &self.control_root, now)? {
                eprintln!("review: approval {id} expired");
            }
        }
        let waiting: i64 = {
            let conn = self.db.lock().expect("sqlite connection lock poisoned");
            conn.query_row(
                "SELECT COUNT(*) FROM approvals WHERE review_state = 'pending' AND decision IS NULL",
                [],
                |r| r.get(0),
            )?
        };
        if waiting == 0 {
            return Ok(());
        }
        let reviewer = {
            let conn = self.db.lock().expect("sqlite connection lock poisoned");
            review::reviewer_for(&conn, self.reviewer.as_ref(), self.model.as_ref())
        };
        review::run_pending(
            &self.db,
            &self.control_root,
            reviewer.as_deref(),
            review::approval_ttl(),
            now,
        )
        .map(|_| ())
    }

    /// Compact the live stream's change log and drop rows older than
    /// `retention` ([`event_log`]). The binary runs this once an hour.
    pub fn event_log_once(
        &self,
        now: chrono::DateTime<Utc>,
        retention: std::time::Duration,
    ) -> rusqlite::Result<event_log::MaintainReport> {
        let conn = self.db.lock().expect("sqlite connection lock poisoned");
        event_log::maintain(&conn, now, retention)
    }

    /// One Watchdog pass at `now`: end dead runs as `done` + 「没写出结果」,
    /// and log and hint slow steps and stalled containers. Without
    /// [`Self::with_offloaded_steps`] only dead runs are ended.
    pub fn watchdog_once(&self, now: std::time::Instant) -> rusqlite::Result<()> {
        // Same lock order as `pump_once`: offload state first, then the DB.
        match &self.offload {
            Some(offload) => {
                let mut state = offload.lock().expect("offload lock poisoned");
                let conn = self.db.lock().expect("sqlite connection lock poisoned");
                state.watchdog_once(&conn, now)
            }
            None => {
                let conn = self.db.lock().expect("sqlite connection lock poisoned");
                watchdog::end_dead_runs(&conn).map(|_| ())
            }
        }
    }

    pub fn router(&self) -> Router {
        let state = AppState {
            db: self.db.clone(),
            control_root: self.control_root.clone(),
            volumes_root: self.volumes_root.clone(),
            reviewer: self.reviewer.clone(),
            model: self.model.clone(),
            mcp: self.mcp.clone(),
            single_responder: self.single_responder,
            selector: self.selector.clone(),
            stream: self.stream,
            open_streams: self.open_streams.clone(),
            draft_sender: self.draft_sender.clone(),
            push: self.push.clone(),
        };
        let router = router_from(state.clone()).layer(axum::middleware::from_fn(users::identify));
        let authed = auth::require_token_with_user_tokens(
            router,
            self.token.clone(),
            auth::AuthRateLimiter::default(),
            self.trusted_proxies.clone(),
            Some(self.db.clone()),
        );
        // External webhook entry: authenticated solely by HMAC-SHA256 signature (no user token).
        let hooks = Router::new()
            .route("/api/hooks/{triggerId}", post(triggers::webhook_entry))
            .layer(axum::extract::DefaultBodyLimit::disable())
            .with_state(state);
        authed
            .merge(hooks)
            .layer(axum::middleware::from_fn(error_code::add_error_code))
    }

    /// One pass over queued and running tasks. The binary calls this in a loop on
    /// its own thread. The DB lock is only held for SQL, never across docker calls.
    /// Tests call [`pump`] directly and do not start that loop.
    pub fn pump_once(&self, sandbox: &mut dyn Sandbox) -> rusqlite::Result<()> {
        // The newest progress line the throttle held back, once it may go out.
        {
            let conn = self.db.lock().expect("sqlite connection lock poisoned");
            progress::flush_due(&conn)?;
        }
        let mut tools = crate::tools::ToolRegistry::new();
        crate::search::register_tools(&mut tools, self.db.clone());
        enum Slot {
            Override,
            Live(robroz_model::OpenAiCompat),
            Echo,
            Missing,
        }
        let slot = if self.model.is_some() {
            Slot::Override
        } else {
            let conn = self.db.lock().expect("sqlite connection lock poisoned");
            match crate::model_settings::live_model(&conn) {
                Ok(Some(cfg)) => Slot::Live(robroz_model::OpenAiCompat::new(cfg)),
                Ok(None) if crate::model_settings::echo_mode(&conn) => Slot::Echo,
                Ok(None) => Slot::Missing,
                Err(err) => {
                    eprintln!("pump: model config: {err}");
                    if crate::model_settings::echo_mode(&conn) {
                        Slot::Echo
                    } else {
                        Slot::Missing
                    }
                }
            }
        };
        let echo_prompt = matches!(slot, Slot::Echo);
        let router = match &slot {
            Slot::Override => self.router_with_override,
            Slot::Live(_) => true,
            Slot::Echo | Slot::Missing => false,
        };
        let model: Option<Arc<dyn robroz_model::Model>> = match slot {
            Slot::Override => self.model.clone(),
            Slot::Live(model) => Some(Arc::new(model)),
            Slot::Echo | Slot::Missing => None,
        };
        let cfg = PumpConfig {
            volumes_root: &self.volumes_root,
            control_root: &self.control_root,
            image: &self.image,
            get_limit: self.get_limit,
            model: model.as_deref(),
            echo_prompt,
            tools: &tools,
            mcp: Some(self.mcp.clone()),
            router,
            step_timeout: self.step_timeout,
        };
        match &self.offload {
            Some(offload) => {
                let mut state = offload.lock().expect("offload lock poisoned");
                pump::pump_offloaded(&self.db, sandbox, &cfg, model.clone(), &mut state)
            }
            None => pump_with(&*self.db, sandbox, &cfg),
        }
    }

    /// One scheduler pass at `now`. Only creates queued tasks; pump starts containers.
    pub fn tick_once(&self, now: chrono::DateTime<Utc>) -> rusqlite::Result<TickReport> {
        let conn = self.db.lock().expect("sqlite connection lock poisoned");
        tick(&conn, now)
    }

    /// Replace the Web Push DNS resolver (tests pass a fake).
    pub fn with_push_resolver(mut self, resolver: Arc<dyn push::transport::PushResolver>) -> Self {
        self.push.resolver = resolver;
        self
    }

    /// Replace the Web Push HTTP transport (tests pass a fake).
    pub fn with_push_transport(
        mut self,
        transport: Arc<dyn push::transport::PushTransport>,
    ) -> Self {
        self.push.transport = transport;
        self
    }

    /// One Web Push pass at `now`: prunes expired/revoked subscriptions, scans
    /// new events, and sends due notifications off the request path.
    pub fn push_once(&self, now: chrono::DateTime<Utc>) -> rusqlite::Result<()> {
        push::push_once(&self.db, &self.push, now)
    }
}

fn get_limit_from_env() -> u64 {
    std::env::var("ROBROZ_GET_LIMIT")
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(8)
}

#[derive(Clone)]
struct AppState {
    db: Arc<Mutex<Connection>>,
    control_root: std::path::PathBuf,
    /// Group volumes, so deleting a group can remove its files.
    volumes_root: std::path::PathBuf,
    /// Auto-review of bro-posted cards: test override and fixed model, as on [`Host`].
    reviewer: Option<Arc<dyn review::Reviewer>>,
    model: Option<Arc<dyn robroz_model::Model>>,
    /// To stop a pooled MCP process when its server is edited or deleted.
    mcp: Arc<dyn crate::mcp_tools::McpRuntime>,
    /// See [`Host::with_single_responder`] and the test hook behind it.
    single_responder: bool,
    selector: Option<Arc<dyn responder::Selector>>,
    /// See [`Host::with_stream_config`].
    stream: stream::StreamConfig,
    open_streams: Arc<std::sync::atomic::AtomicUsize>,
    draft_sender: Arc<dyn drafts::DraftSender>,
    push: push::PushRuntime,
}

/// Build the host router. Opens (and creates) the SQLite file at `db_path`
/// and ensures the node-2 schema. Callers, including tests, pass an explicit
/// path; this function does not read `ROBROZ_DB`.
pub fn router(db_path: &Path) -> rusqlite::Result<Router> {
    let host = Host::open(db_path, "./data/groups", "robroz-runner:local")?;
    Ok(host.router())
}

fn router_from(state: AppState) -> Router {
    Router::new()
        .route("/api/me", get(users::me))
        .route(
            "/api/push/vapid-public-key",
            get(push::get_vapid_public_key),
        )
        .route(
            "/api/me/push-subscriptions",
            post(push::create_subscription).get(push::list_subscriptions),
        )
        .route(
            "/api/me/push-subscriptions/{id}",
            axum::routing::delete(push::delete_subscription),
        )
        .route(
            "/api/me/tokens",
            post(user_tokens::create_my_token).get(user_tokens::list_my_tokens),
        )
        .route(
            "/api/users",
            post(user_tokens::create_user).get(user_tokens::list_users),
        )
        .route(
            "/api/users/{id}/tokens",
            post(user_tokens::create_token).get(user_tokens::list_tokens),
        )
        .route(
            "/api/tokens/{id}",
            axum::routing::delete(user_tokens::revoke_token),
        )
        .route("/api/groups", post(create_group).get(list_groups))
        .route(
            "/api/groups/{id}",
            patch(groups::rename_group).delete(groups::delete_group),
        )
        .route(
            "/api/groups/{id}/members",
            post(add_member).get(groups::list_members),
        )
        .route("/api/groups/{id}/search", get(groups::search_group))
        .route("/api/bros", post(bros::create_bro).get(bros::list_bros))
        .route("/api/bros/prefs", get(bros::list_prefs))
        .route("/api/bros/pause-all", post(bros::pause_all))
        .route("/api/bros/resume-all", post(bros::resume_all))
        .route(
            "/api/bros/{id}",
            get(bros::get_bro)
                .patch(bros::rename_bro)
                .delete(bros::delete_bro),
        )
        .route(
            "/api/bros/{id}/prefs",
            axum::routing::patch(bros::patch_prefs),
        )
        .route("/api/bros/{id}/pause", post(bros::pause_bro))
        .route("/api/bros/{id}/resume", post(bros::resume_bro))
        .route("/api/bros/{id}/copy", post(bros::copy_bro))
        .route("/api/bros/{id}/dm", post(bros::open_dm))
        .route(
            "/api/bros/{id}/runtime",
            get(bro_runtime::get_runtime).patch(bro_runtime::patch_runtime),
        )
        .route(
            "/api/bros/{id}/delegation-settings",
            patch(delegations::patch_delegation_settings),
        )
        .route("/api/groups/{id}/messages", post(post_message))
        .route("/api/groups/{id}/tasks", post(create_task))
        .route("/api/groups/{id}/say", post(say::say))
        .route("/api/queue/{id}/remove", post(queue::remove_route))
        .route(
            "/api/groups/{id}/bros/{bot_id}/context",
            get(context::get_context),
        )
        .route(
            "/api/groups/{id}/bros/{bot_id}/compact",
            post(context::compact_context),
        )
        .route(
            "/api/groups/{id}/galleries",
            post(components::create_gallery),
        )
        .route(
            "/api/groups/{id}/option-boards",
            post(components::create_option_board),
        )
        .route(
            "/api/option-boards/{id}/answer",
            post(components::answer_option_board),
        )
        .route("/api/groups/{id}/events", get(list_events))
        .route("/api/groups/{id}/threads", get(threads::list_threads))
        .route(
            "/api/groups/{id}/threads/{root_id}",
            get(threads::get_thread_events),
        )
        .route(
            "/api/groups/{id}/attachments/images",
            post(images::upload_image).layer(axum::extract::DefaultBodyLimit::max(
                images::UPLOAD_BODY_LIMIT,
            )),
        )
        .route(
            "/api/groups/{id}/attachments/images/{attachment_id}",
            get(images::get_image),
        )
        .route(
            "/api/groups/{id}/secret-requests",
            post(secret_requests::create).get(secret_requests::list),
        )
        .route(
            "/api/secret-requests/{id}/submit",
            post(secret_requests::submit),
        )
        .route(
            "/api/secret-requests/{id}/cancel",
            post(secret_requests::cancel),
        )
        .route(
            "/api/groups/{id}/mcp-proposals",
            post(mcp_proposals::create).get(mcp_proposals::list),
        )
        .route(
            "/api/mcp-proposals/{id}/accept",
            post(mcp_proposals::accept),
        )
        .route(
            "/api/mcp-proposals/{id}/dismiss",
            post(mcp_proposals::dismiss),
        )
        .route(
            "/api/groups/{id}/voice/transcribe",
            post(voice::transcribe).layer(axum::extract::DefaultBodyLimit::max(
                voice::UPLOAD_BODY_LIMIT,
            )),
        )
        .route(
            "/api/groups/{id}/handoffs/{handoff_id}/transcript",
            get(handoff::transcript_route),
        )
        .route("/api/groups/{id}/unread", get(unread::group_unread))
        .route("/api/groups/{id}/read", post(unread::mark_read))
        .route("/api/unread", get(unread::list_unread))
        .route("/api/usage", get(usage::get_usage))
        .route("/api/usage/csv", get(usage::get_usage_csv))
        .route("/api/groups/{id}/stream", get(stream::stream_events))
        .route("/api/tasks/{id}/resume", post(resume_task))
        .route("/api/tasks/{id}/rerun", post(rerun_task))
        .route("/api/tasks/{id}/steps", get(recorded_steps::get_task_steps))
        .route(
            "/api/tasks/{id}/delegations",
            post(delegations::create_delegation).get(delegations::list_delegations),
        )
        .route(
            "/api/sessions/{id}/protocol",
            get(protocol_session::get_protocol_session),
        )
        .route("/api/groups/{id}/leader", patch(groups::set_group_leader))
        .route(
            "/api/groups/{id}/settings",
            get(group_settings::get_settings).patch(group_settings::patch_settings),
        )
        .route(
            "/api/groups/{id}/drafts",
            post(drafts::create_draft).get(drafts::list_drafts),
        )
        .route("/api/drafts/{id}", patch(drafts::patch_draft))
        .route("/api/drafts/{id}/send", post(drafts::send_draft))
        .route("/api/drafts/{id}/discard", post(drafts::discard_draft))
        .route(
            "/api/groups/{id}/protocol-status",
            get(groups::get_group_protocol_status),
        )
        .route(
            "/api/tasks/{id}/skill",
            post(recorded_steps::save_task_skill),
        )
        .route("/api/schedules", post(create_schedule))
        .route("/api/groups/{id}/schedules", get(routines::list_schedules))
        .route("/api/schedules/{id}", patch(routines::update_schedule))
        .route("/api/schedules/{id}/runs", get(routines::list_runs))
        .route("/api/schedules/{id}/run", post(routines::run_now))
        .route(
            "/api/groups/{id}/routine-proposals",
            post(routine_proposals::create).get(routine_proposals::list),
        )
        .route(
            "/api/routine-proposals/{id}",
            patch(routine_proposals::edit),
        )
        .route(
            "/api/routine-proposals/{id}/accept",
            post(routine_proposals::accept),
        )
        .route(
            "/api/routine-proposals/{id}/dismiss",
            post(routine_proposals::dismiss),
        )
        .route("/api/triggers", post(triggers::create).get(triggers::list))
        .route(
            "/api/triggers/{id}",
            patch(triggers::patch).delete(triggers::delete),
        )
        .route("/api/groups/{id}/choices", post(choices::create_choice))
        .route("/api/choices/{id}/answer", post(choices::answer_choice))
        .route(
            "/api/groups/{id}/approvals",
            post(approvals::create_approval),
        )
        .route("/api/approvals/{id}", get(approvals::get_approval))
        .route("/api/approvals/{id}/approve", post(approvals::approve))
        .route("/api/approvals/{id}/deny", post(approvals::deny))
        .route(
            "/api/memories",
            get(memories::list_memories).post(memories::create_memory),
        )
        .route(
            "/api/memories/{id}",
            patch(memories::update_memory).delete(memories::forget_memory),
        )
        .route(
            "/api/skills",
            get(skills::list_skills).post(skills::create_skill),
        )
        .route(
            "/api/skills/{slug}",
            patch(skills::update_skill).delete(skills::forget_skill),
        )
        .route("/api/skills/{id}/scripts", get(skills::list_skill_scripts))
        .route(
            "/api/skills/{id}/scripts/{name}",
            get(skills::get_skill_script)
                .put(skills::upsert_skill_script)
                .delete(skills::delete_skill_script),
        )
        .route("/api/tasks", get(cross_tasks::list_tasks))
        .route("/api/groups/{id}/skills", get(skills::list_group_skills))
        .route(
            "/api/groups/{id}/skills/{slug}",
            put(skills::enable_skill).delete(skills::disable_skill),
        )
        .route(
            "/api/settings/search",
            get(search::get_search).put(search::put_search),
        )
        .route("/api/settings/search/test", post(search::test_search))
        .route(
            "/api/settings/model",
            get(model_settings::get_model).put(model_settings::put_model),
        )
        .route("/api/settings/model/test", post(model_settings::test_model))
        .route(
            "/api/settings/review-rules",
            get(review::rules::list_rules).post(review::rules::create_rule),
        )
        .route(
            "/api/settings/review-rules/pending",
            get(review::rules::list_pending),
        )
        .route(
            "/api/settings/review-rules/{id}",
            axum::routing::delete(review::rules::delete_rule),
        )
        .route(
            "/api/mcp/servers",
            get(mcp::list_servers).post(mcp::create_server),
        )
        .route(
            "/api/mcp/servers/{id}",
            patch(mcp::patch_server).delete(mcp::delete_server),
        )
        .route("/api/mcp/servers/{id}/tools", get(mcp::list_tools))
        .route("/api/mcp/servers/{id}/test", post(mcp::test_connection))
        .route(
            "/api/mcp/servers/{id}/approve-command",
            post(mcp::approve_command),
        )
        .route("/api/groups/{id}/mcp", get(mcp::list_group_mcp))
        .route(
            "/api/groups/{id}/mcp/{serverId}",
            get(mcp::get_group_mcp)
                .put(mcp::enable_group_mcp)
                .delete(mcp::disable_group_mcp),
        )
        .with_state(state)
}

fn init_schema(conn: &Connection) -> rusqlite::Result<()> {
    conn.execute_batch(
        "
        CREATE TABLE IF NOT EXISTS groups (
            id TEXT PRIMARY KEY,
            tenant_id TEXT NOT NULL,
            name TEXT NOT NULL,
            created_at TEXT NOT NULL
        );
        CREATE TABLE IF NOT EXISTS bots (
            id TEXT PRIMARY KEY,
            tenant_id TEXT NOT NULL,
            name TEXT NOT NULL
        );
        CREATE TABLE IF NOT EXISTS memberships (
            group_id TEXT NOT NULL,
            bot_id TEXT NOT NULL,
            PRIMARY KEY (group_id, bot_id)
        );
        CREATE TABLE IF NOT EXISTS messages (
            id TEXT PRIMARY KEY,
            group_id TEXT NOT NULL,
            kind TEXT NOT NULL,
            body TEXT NOT NULL,
            created_at TEXT NOT NULL
        );
        CREATE TABLE IF NOT EXISTS tasks (
            id TEXT PRIMARY KEY,
            group_id TEXT NOT NULL,
            assignee_bot_id TEXT NOT NULL,
            prompt TEXT NOT NULL,
            state TEXT NOT NULL,
            created_at TEXT NOT NULL,
            updated_at TEXT NOT NULL,
            container_up INTEGER NOT NULL DEFAULT 0,
            get_count INTEGER NOT NULL DEFAULT 0,
            briefing INTEGER NOT NULL DEFAULT 0,
            schedule_id TEXT,
            intent_kind TEXT,
            intent_line TEXT,
            intent_hash TEXT
        );
        CREATE TABLE IF NOT EXISTS deliveries (
            id TEXT PRIMARY KEY,
            group_id TEXT NOT NULL,
            task_id TEXT NOT NULL,
            summary TEXT NOT NULL,
            path TEXT NOT NULL,
            briefing INTEGER NOT NULL,
            created_at TEXT NOT NULL
        );
        CREATE TABLE IF NOT EXISTS schedules (
            id TEXT PRIMARY KEY,
            tenant_id TEXT NOT NULL,
            group_id TEXT NOT NULL,
            assignee_bot_id TEXT NOT NULL,
            cron TEXT NOT NULL,
            prompt TEXT NOT NULL,
            next_run_at TEXT NOT NULL,
            last_task_id TEXT,
            created_at TEXT NOT NULL,
            paused_at TEXT
        );
        ",
    )?;
    // Older databases created before node 4.
    let _ = conn.execute(
        "ALTER TABLE tasks ADD COLUMN container_up INTEGER NOT NULL DEFAULT 0",
        [],
    );
    let _ = conn.execute(
        "ALTER TABLE tasks ADD COLUMN get_count INTEGER NOT NULL DEFAULT 0",
        [],
    );
    // Node 5: scheduled tasks are briefing tasks.
    let _ = conn.execute(
        "ALTER TABLE tasks ADD COLUMN briefing INTEGER NOT NULL DEFAULT 0",
        [],
    );
    let _ = conn.execute("ALTER TABLE tasks ADD COLUMN schedule_id TEXT", []);
    // Blocked intent captured by the host at container exit; resume reads only this.
    for column in ["intent_kind", "intent_line", "intent_hash"] {
        let _ = conn.execute(&format!("ALTER TABLE tasks ADD COLUMN {column} TEXT"), []);
    }
    // Routines: a paused schedule is skipped by tick.
    let _ = conn.execute("ALTER TABLE schedules ADD COLUMN paused_at TEXT", []);
    conn.execute_batch(choices::SCHEMA)?;
    conn.execute_batch(approvals::SCHEMA)?;
    // Added later; ignore "duplicate column" on databases that have it.
    for table in ["choices", "approvals"] {
        let _ = conn.execute(
            &format!("ALTER TABLE {table} ADD COLUMN answered_by TEXT"),
            [],
        );
    }
    // Approval cards a blocked task raised: which task and which blocking line.
    for column in ["task_id", "intent_hash"] {
        let _ = conn.execute(
            &format!("ALTER TABLE approvals ADD COLUMN {column} TEXT"),
            [],
        );
    }
    // Confirm cards: what a bro proposed (`subject_kind`, `subject_id`).
    proposals::migrate(conn)?;
    // Why a run did not get done; copied from the task onto its delivery.
    for table in ["tasks", "deliveries"] {
        let _ = conn.execute(&format!("ALTER TABLE {table} ADD COLUMN failure TEXT"), []);
    }
    // #181: the typed failure next to the legacy text; old rows backfilled once.
    failure::migrate(conn)?;
    // What a running task is doing now, shown on its status card.
    let _ = conn.execute("ALTER TABLE tasks ADD COLUMN progress TEXT", []);
    progress::migrate(conn)?;
    // v0.2 accounts: users, then bro owners and per-(user, bro) DMs.
    users::migrate(conn)?;
    bros::migrate(conn)?;
    conn.execute_batch(unread::SCHEMA)?;
    conn.execute_batch(memories::SCHEMA)?;
    memories::migrate(conn)?;
    conn.execute_batch(skills::SCHEMA)?;
    skills::migrate(conn)?;
    conn.execute_batch(recorded_steps::SCHEMA)?;
    let _ = conn.execute("ALTER TABLE tasks ADD COLUMN needs_setup TEXT", []);
    // PR-C3: `Status.startedAt`, when the current round first ran. No
    // backfill: a task already past its claim gets it on its next claim.
    let _ = conn.execute("ALTER TABLE tasks ADD COLUMN started_at TEXT", []);
    let _ = conn.execute("ALTER TABLE deliveries ADD COLUMN needs_setup TEXT", []);
    crate::settings::migrate(conn)?;
    crate::search::migrate(conn)?;
    crate::mcp::migrate(conn)?;
    for column in ["mcp_server", "mcp_tool"] {
        let _ = conn.execute(
            &format!("ALTER TABLE approvals ADD COLUMN {column} TEXT"),
            [],
        );
    }
    // Auto-review: allow rules, card expiry and review state.
    review::migrate(conn)?;
    turns::migrate(conn)?;
    conn.execute_batch(follow_ups::SCHEMA)?;
    conn.execute_batch(queue::SCHEMA)?;
    conn.execute_batch(handoff::SCHEMA)?;
    conn.execute_batch(router::SCHEMA)?;
    conn.execute_batch(timeouts::SCHEMA)?;
    conn.execute_batch(protocol_session::SCHEMA)?;
    conn.execute_batch(group_projection::SCHEMA)?;
    conn.execute_batch(context::SCHEMA)?;
    conn.execute_batch(usage::SCHEMA)?;
    groups::migrate(conn)?;
    threads::migrate(conn)?;
    images::migrate(conn)?;
    secret_requests::migrate(conn)?;
    mcp_proposals::migrate(conn)?;
    // Wave 4 (contract-v0.4.7): manual rerun counter, schedule run history,
    // editable routine proposals, triggers & webhook deliveries.
    let _ = conn.execute(
        "ALTER TABLE tasks ADD COLUMN rerun_count INTEGER NOT NULL DEFAULT 0",
        [],
    );
    routines::migrate(conn)?;
    routine_proposals::migrate(conn)?;
    triggers::migrate(conn)?;
    // Wave 5 (contract-v0.4.8): group settings, draft cards, per-bot runtime isolation.
    group_settings::migrate(conn)?;
    drafts::migrate(conn)?;
    bro_runtime::migrate(conn)?;
    // Wave 6 (contract-v0.4.9): per-user tokens.
    user_tokens::migrate(conn)?;
    // v0.4.13: bro-to-bro task delegation schema (before event_log).
    delegations::migrate_schema(conn)?;
    components::migrate_schema(conn)?;
    push::migrate(conn)?;
    // Last: its triggers name columns the migrations above add.
    event_log::migrate(conn)?;
    // v0.4.13: delegation event-log triggers (after event_log creates group_changes).
    delegations::migrate_triggers(conn)?;
    Ok(())
}

fn now_rfc3339() -> String {
    Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true)
}

fn new_id() -> String {
    Uuid::new_v4().to_string()
}

fn error_response(status: StatusCode, message: &str) -> Response {
    (
        status,
        Json(ErrorBody {
            error: message.to_string(),
        }),
    )
        .into_response()
}

/// 403 with a stable `code` next to the host text. 401 stays "bad token".
fn forbidden(message: &str, code: &str) -> Response {
    (
        StatusCode::FORBIDDEN,
        Json(robroz_contract::CodedError {
            error: message.to_string(),
            code: code.to_string(),
        }),
    )
        .into_response()
}

fn db_error(err: rusqlite::Error) -> Response {
    eprintln!("sqlite error: {err}");
    error_response(
        StatusCode::INTERNAL_SERVER_ERROR,
        robroz_contract::host_text::DATABASE_ERROR,
    )
}

fn lock_db(state: &AppState) -> std::sync::MutexGuard<'_, Connection> {
    state.db.lock().expect("sqlite connection lock poisoned")
}

fn group_exists(conn: &Connection, id: &str) -> rusqlite::Result<bool> {
    let n: i64 = conn.query_row("SELECT COUNT(*) FROM groups WHERE id = ?1", [id], |row| {
        row.get(0)
    })?;
    Ok(n > 0)
}

fn parse_kind(value: String) -> rusqlite::Result<MessageKind> {
    MessageKind::parse(&value).ok_or_else(|| rusqlite::Error::InvalidParameterName(value))
}

fn parse_state(value: String) -> rusqlite::Result<TaskState> {
    TaskState::parse(&value).ok_or_else(|| rusqlite::Error::InvalidParameterName(value))
}

async fn list_groups(State(state): State<AppState>) -> Response {
    let conn = lock_db(&state);
    let result = (|| {
        let mut stmt = conn.prepare(
            "SELECT g.id, g.name, g.tenant_id, g.created_by, g.dm_bot_id IS NOT NULL
             FROM groups g
             LEFT JOIN bots b ON b.id = g.dm_bot_id
             WHERE g.tenant_id = ?1 AND (g.dm_bot_id IS NULL OR b.deleted_at IS NULL)
             ORDER BY g.created_at, g.rowid",
        )?;
        let rows = stmt.query_map([TENANT_ID], |row| {
            Ok(Group {
                id: row.get(0)?,
                name: row.get(1)?,
                tenant_id: row.get(2)?,
                created_by: row.get(3)?,
                dm: row.get(4)?,
            })
        })?;
        rows.collect::<rusqlite::Result<Vec<_>>>()
    })();
    drop(conn);
    match result {
        Ok(groups) => (StatusCode::OK, Json(Groups { groups })).into_response(),
        Err(err) => db_error(err),
    }
}

async fn create_group(
    State(state): State<AppState>,
    axum::Extension(user): axum::Extension<users::CurrentUser>,
    Json(body): Json<CreateGroup>,
) -> Response {
    let name = body.name.trim();
    if name.is_empty() {
        return error_response(
            StatusCode::BAD_REQUEST,
            robroz_contract::host_text::NEED_NAME,
        );
    }
    let id = new_id();
    let created_at = now_rfc3339();
    let conn = lock_db(&state);
    let result = conn.execute(
        "INSERT INTO groups (id, tenant_id, name, created_at, created_by) VALUES (?1, ?2, ?3, ?4, ?5)",
        params![id, TENANT_ID, name, created_at, user.0],
    );
    drop(conn);
    if let Err(err) = result {
        return db_error(err);
    }
    (
        StatusCode::CREATED,
        Json(Group {
            id,
            name: name.to_string(),
            tenant_id: TENANT_ID.to_string(),
            created_by: Some(user.0.clone()),
            dm: false,
        }),
    )
        .into_response()
}

async fn add_member(
    State(state): State<AppState>,
    axum::Extension(user): axum::Extension<users::CurrentUser>,
    AxumPath(group_id): AxumPath<String>,
    Json(body): Json<AddMember>,
) -> Response {
    let bot_id = body.bot_id.trim();
    let name = body.name.trim();
    if bot_id.is_empty() || name.is_empty() {
        return error_response(
            StatusCode::BAD_REQUEST,
            robroz_contract::host_text::NEED_NAME,
        );
    }
    if robroz_contract::is_reserved_bro_id(bot_id) {
        return error_response(
            StatusCode::BAD_REQUEST,
            robroz_contract::host_text::BRO_ID_RESERVED,
        );
    }

    let conn = lock_db(&state);
    enum AddMemberErr {
        NoGroup,
        BroDeleted,
        DmOneBro,
        NotOwner((Option<String>, Option<String>)),
    }
    let result: rusqlite::Result<Result<(bool, String), AddMemberErr>> = (|| {
        let tx = conn.unchecked_transaction()?;
        if !group_exists(&tx, &group_id)? {
            return Ok(Err(AddMemberErr::NoGroup));
        }
        if bros::is_deleted(&tx, bot_id)? {
            return Ok(Err(AddMemberErr::BroDeleted));
        }
        // A private chat keeps exactly its one bro.
        if bros::dm_bot(&tx, &group_id)?.is_some_and(|owner| owner != bot_id) {
            return Ok(Err(AddMemberErr::DmOneBro));
        }
        // Only the owner adds an existing bro to a group; a new id becomes
        // a bro owned by the caller.
        if bros::owned_by(&tx, bot_id, &user)? == Some(false) {
            return Ok(Err(AddMemberErr::NotOwner(users::owner_of(&tx, bot_id)?)));
        }
        tx.execute(
            "INSERT OR IGNORE INTO bots (id, tenant_id, name, owner_user_id) VALUES (?1, ?2, ?3, ?4)",
            params![bot_id, TENANT_ID, name, user.0],
        )?;
        let inserted = tx.execute(
            "INSERT OR IGNORE INTO memberships (group_id, bot_id) VALUES (?1, ?2)",
            params![group_id, bot_id],
        )?;
        let stored_name: String =
            tx.query_row("SELECT name FROM bots WHERE id = ?1", [bot_id], |row| {
                row.get(0)
            })?;
        tx.commit()?;
        Ok(Ok((inserted > 0, stored_name)))
    })();
    drop(conn);

    match result {
        Ok(Err(AddMemberErr::NoGroup)) => error_response(
            StatusCode::NOT_FOUND,
            robroz_contract::host_text::GROUP_NOT_FOUND,
        ),
        Ok(Err(AddMemberErr::BroDeleted)) => error_response(
            StatusCode::NOT_FOUND,
            robroz_contract::host_text::BRO_NOT_FOUND,
        ),
        Ok(Err(AddMemberErr::DmOneBro)) => {
            error_response(StatusCode::CONFLICT, robroz_contract::host_text::DM_ONE_BRO)
        }
        Ok(Err(AddMemberErr::NotOwner(owner))) => bros::not_owner(owner),
        Ok(Ok((created, stored_name))) => {
            let status = if created {
                StatusCode::CREATED
            } else {
                StatusCode::OK
            };
            (
                status,
                Json(Member {
                    group_id,
                    bot_id: bot_id.to_string(),
                    name: stored_name,
                }),
            )
                .into_response()
        }
        Err(err) => db_error(err),
    }
}

async fn post_message(
    State(state): State<AppState>,
    axum::Extension(user): axum::Extension<users::CurrentUser>,
    AxumPath(group_id): AxumPath<String>,
    Json(raw): Json<serde_json::Value>,
) -> Response {
    // Unknown kind stays 400 with the existing error. Serde would otherwise
    // reject MessageKind before the handler and return 422.
    let kind_is_known = raw
        .get("kind")
        .and_then(|value| value.as_str())
        .and_then(MessageKind::parse)
        .is_some();
    if raw.get("kind").is_some() && !kind_is_known {
        return error_response(
            StatusCode::BAD_REQUEST,
            robroz_contract::host_text::BAD_MESSAGE_KIND,
        );
    }
    let body: PostMessage = match serde_json::from_value(raw) {
        Ok(body) => body,
        Err(_) => {
            return (
                StatusCode::UNPROCESSABLE_ENTITY,
                Json(ErrorBody {
                    error: robroz_contract::host_text::BAD_REQUEST_FORMAT.to_string(),
                }),
            )
                .into_response();
        }
    };
    let text = body.body.trim();
    if text.is_empty() {
        return error_response(
            StatusCode::BAD_REQUEST,
            robroz_contract::host_text::NEED_TEXT,
        );
    }

    let conn = lock_db(&state);
    let result = (|| {
        if !group_exists(&conn, &group_id)? {
            return Ok(None);
        }
        let id = new_id();
        let created_at = now_rfc3339();
        conn.execute(
            "INSERT INTO messages (id, group_id, kind, body, created_at, author_user_id)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![id, group_id, body.kind.as_str(), text, created_at, user.0],
        )?;
        let author = users::load(&conn, &user.0)?;
        Ok(Some(Message {
            id,
            kind: body.kind,
            body: text.to_string(),
            created_at,
            author_user_id: Some(user.0.clone()),
            author_name: author.map(|(name, _)| name),
            thread_root_id: None,
            thread_reply_count: None,
            thread_last_reply_at: None,
            images: None,
        }))
    })();
    drop(conn);

    match result {
        Ok(None) => error_response(
            StatusCode::NOT_FOUND,
            robroz_contract::host_text::GROUP_NOT_FOUND,
        ),
        Ok(Some(message)) => (StatusCode::CREATED, Json(message)).into_response(),
        Err(err) => db_error(err),
    }
}

async fn create_task(
    State(state): State<AppState>,
    AxumPath(group_id): AxumPath<String>,
    Json(body): Json<CreateTask>,
) -> Response {
    let prompt = body.prompt.trim();
    if prompt.is_empty() {
        return error_response(
            StatusCode::BAD_REQUEST,
            robroz_contract::host_text::NEED_TEXT,
        );
    }
    let assignee = body.assignee_bot_id.trim();

    let conn = lock_db(&state);
    let result = (|| {
        if !group_exists(&conn, &group_id)? {
            return Ok(Err(error_response(
                StatusCode::NOT_FOUND,
                robroz_contract::host_text::GROUP_NOT_FOUND,
            )));
        }
        if bros::is_deleted(&conn, assignee)? {
            return Ok(Err(error_response(
                StatusCode::NOT_FOUND,
                robroz_contract::host_text::BRO_NOT_FOUND,
            )));
        }
        let member: i64 = conn.query_row(
            "SELECT COUNT(*) FROM memberships WHERE group_id = ?1 AND bot_id = ?2",
            params![group_id, assignee],
            |row| row.get(0),
        )?;
        if member == 0 {
            return Ok(Err(error_response(
                StatusCode::BAD_REQUEST,
                robroz_contract::host_text::BOT_NOT_IN_GROUP,
            )));
        }
        if bros::is_paused(&conn, assignee)? {
            return Ok(Err(error_response(
                StatusCode::CONFLICT,
                robroz_contract::host_text::BRO_PAUSED,
            )));
        }
        let id = new_id();
        let now = now_rfc3339();
        let state = TaskState::Queued;
        conn.execute(
            "INSERT INTO tasks (id, group_id, assignee_bot_id, prompt, state, created_at, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![id, group_id, assignee, prompt, state.as_str(), now, now],
        )?;
        Ok(Ok(Task {
            id,
            assignee_bot_id: assignee.to_string(),
            prompt: prompt.to_string(),
            state,
        }))
    })();
    drop(conn);

    match result {
        Ok(Ok(task)) => (StatusCode::CREATED, Json(task)).into_response(),
        Ok(Err(response)) => response,
        Err(err) => db_error(err),
    }
}

const RESUME_NO_INTENT: &str = robroz_contract::host_text::RESUME_NO_INTENT;
const RESUME_MARKER_FAILED: &str = robroz_contract::host_text::RESUME_MARKER_FAILED;
const RESUME_NEEDS_APPROVAL: &str = robroz_contract::host_text::RESUME_NEEDS_APPROVAL;

/// Resume a blocked task. Never reads the group volume.
///
/// 1. Take the blocking line the host computed when the container exited (from
///    the stored prompt and takeover hashes). None stored: 500, stays blocked.
/// 2. Append its sha256 to `{control_root}/{id}/takeover`. Only the host writes
///    there. Failure: 500, stays blocked.
/// 3. Clear the stored intent and set the task back to queued. The next pump
///    starts a container that mounts the control dir read-only and skips exactly
///    that line.
///
/// The DB lock is held throughout so two resumes can't race; this is only a
/// small local file write, never docker.
async fn resume_task(
    State(state): State<AppState>,
    AxumPath(task_id): AxumPath<String>,
) -> Response {
    let conn = lock_db(&state);
    let found = conn.query_row(
        "SELECT state, intent_hash, intent_kind FROM tasks WHERE id = ?1",
        [&task_id],
        |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, Option<String>>(1)?,
                row.get::<_, Option<String>>(2)?,
            ))
        },
    );
    let (task_state, intent_hash, intent_kind) = match found {
        Ok(row) => row,
        Err(rusqlite::Error::QueryReturnedNoRows) => {
            return error_response(
                StatusCode::NOT_FOUND,
                robroz_contract::host_text::TASK_NOT_FOUND,
            );
        }
        Err(err) => return db_error(err),
    };
    if task_state != TaskState::Blocked.as_str() {
        return error_response(
            StatusCode::CONFLICT,
            robroz_contract::host_text::CANT_RESUME,
        );
    }
    if intent_kind.as_deref() == Some("mcp") {
        return error_response(StatusCode::CONFLICT, RESUME_NEEDS_APPROVAL);
    }
    let Some(hash) = intent_hash else {
        eprintln!("resume {task_id}: no stored intent");
        return error_response(StatusCode::INTERNAL_SERVER_ERROR, RESUME_NO_INTENT);
    };

    let control_dir = state.control_root.join(&task_id);
    if let Err(err) = robroz_runner::append_takeover(&control_dir, &hash) {
        eprintln!(
            "resume {task_id}: write takeover in {}: {err}",
            control_dir.display()
        );
        return error_response(StatusCode::INTERNAL_SERVER_ERROR, RESUME_MARKER_FAILED);
    }

    let updated_at = now_rfc3339();
    if let Err(err) = conn.execute(
        "UPDATE tasks SET state = 'queued', container_up = 0, updated_at = ?1,
                          intent_kind = NULL, intent_line = NULL, intent_hash = NULL
         WHERE id = ?2 AND state = 'blocked'",
        params![updated_at, task_id],
    ) {
        return db_error(err);
    }
    // Taking over answers the approval card for the same line, if one is open.
    if let Err(err) = conn.execute(
        "UPDATE approvals SET decision = 'approved', answered_at = ?1
         WHERE task_id = ?2 AND intent_hash = ?3 AND decision IS NULL",
        params![updated_at, task_id, hash],
    ) {
        return db_error(err);
    }
    drop(conn);
    (
        StatusCode::OK,
        Json(serde_json::json!({ "id": task_id, "state": "queued" })),
    )
        .into_response()
}

/// `POST /api/tasks/{id}/rerun`: manually re-queue an interrupted task that is
/// `running` with `containerUp == false`. Any other state returns
/// `409 task_not_rerunnable`.
async fn rerun_task(
    State(state): State<AppState>,
    AxumPath(task_id): AxumPath<String>,
) -> Response {
    let conn = lock_db(&state);
    let found = conn.query_row(
        "SELECT state, container_up, COALESCE(rerun_count, 0), assignee_bot_id FROM tasks WHERE id = ?1",
        [&task_id],
        |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, i64>(1)?,
                row.get::<_, i64>(2)?,
                row.get::<_, String>(3)?,
            ))
        },
    );
    let (state_str, container_up_int, rerun_count, assignee_bot_id) = match found {
        Ok(row) => row,
        Err(rusqlite::Error::QueryReturnedNoRows) => {
            return error_response(
                StatusCode::NOT_FOUND,
                robroz_contract::host_text::TASK_NOT_FOUND,
            );
        }
        Err(err) => return db_error(err),
    };

    let Some(task_state) = TaskState::parse(&state_str) else {
        return error_response(
            StatusCode::CONFLICT,
            robroz_contract::host_text::TASK_NOT_RERUNNABLE,
        );
    };
    if !robroz_contract::is_task_rerunnable(task_state, container_up_int != 0) {
        return error_response(
            StatusCode::CONFLICT,
            robroz_contract::host_text::TASK_NOT_RERUNNABLE,
        );
    }
    match bros::is_deleted(&conn, &assignee_bot_id) {
        Ok(true) => {
            return error_response(
                StatusCode::NOT_FOUND,
                robroz_contract::host_text::BRO_NOT_FOUND,
            );
        }
        Ok(false) => {}
        Err(err) => return db_error(err),
    }
    match bros::is_paused(&conn, &assignee_bot_id) {
        Ok(true) => {
            return error_response(StatusCode::CONFLICT, robroz_contract::host_text::BRO_PAUSED);
        }
        Ok(false) => {}
        Err(err) => return db_error(err),
    }

    let next_count = (rerun_count.max(0) as u32).saturating_add(1);
    let updated_at = now_rfc3339();
    let changed = match conn.execute(
        "UPDATE tasks
         SET state = 'queued', container_up = 0, updated_at = ?1,
             failure = NULL, failure_data = NULL, progress = NULL,
             rerun_count = ?2
         WHERE id = ?3 AND state = 'running' AND container_up = 0",
        params![updated_at, next_count as i64, task_id],
    ) {
        Ok(n) => n,
        Err(err) => return db_error(err),
    };
    drop(conn);

    if changed == 0 {
        return error_response(
            StatusCode::CONFLICT,
            robroz_contract::host_text::TASK_NOT_RERUNNABLE,
        );
    }

    (
        StatusCode::ACCEPTED,
        Json(robroz_contract::RerunTaskResponse {
            task_id,
            state: TaskState::Queued,
            rerun_count: next_count,
        }),
    )
        .into_response()
}

async fn create_schedule(
    State(state): State<AppState>,
    Json(body): Json<CreateSchedule>,
) -> Response {
    let group_id = body.group_id.trim().to_string();
    let assignee = body.assignee_bot_id.trim().to_string();
    let prompt = body.prompt.trim().to_string();
    let cron_text = body.cron.trim().to_string();

    let conn = lock_db(&state);
    let result = (|| {
        if !group_exists(&conn, &group_id)? {
            return Ok(Err(error_response(
                StatusCode::NOT_FOUND,
                robroz_contract::host_text::GROUP_NOT_FOUND,
            )));
        }
        if bros::is_deleted(&conn, &assignee)? {
            return Ok(Err(error_response(
                StatusCode::NOT_FOUND,
                robroz_contract::host_text::BRO_NOT_FOUND,
            )));
        }
        let member: i64 = conn.query_row(
            "SELECT COUNT(*) FROM memberships WHERE group_id = ?1 AND bot_id = ?2",
            params![group_id, assignee],
            |row| row.get(0),
        )?;
        if member == 0 {
            return Ok(Err(error_response(
                StatusCode::BAD_REQUEST,
                robroz_contract::host_text::BOT_NOT_IN_GROUP,
            )));
        }
        if prompt.is_empty() {
            return Ok(Err(error_response(
                StatusCode::BAD_REQUEST,
                robroz_contract::host_text::NEED_TEXT,
            )));
        }
        let Some(next) = schedule::parse_cron(&cron_text)
            .and_then(|cron| schedule::next_after(&cron, Utc::now()))
        else {
            return Ok(Err(error_response(
                StatusCode::BAD_REQUEST,
                robroz_contract::host_text::BAD_CRON,
            )));
        };
        let id = new_id();
        let next_run_at = schedule::stamp(next);
        conn.execute(
            "INSERT INTO schedules (id, tenant_id, group_id, assignee_bot_id, cron, prompt,
                                    next_run_at, last_task_id, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, NULL, ?8)",
            params![
                id,
                TENANT_ID,
                group_id,
                assignee,
                cron_text,
                prompt,
                next_run_at,
                now_rfc3339()
            ],
        )?;
        Ok(Ok(Schedule {
            id,
            group_id: group_id.clone(),
            assignee_bot_id: assignee.clone(),
            cron: cron_text.clone(),
            prompt: prompt.clone(),
            next_run_at,
            last_task_id: None,
        }))
    })();
    drop(conn);

    match result {
        Ok(Ok(schedule)) => (StatusCode::CREATED, Json(schedule)).into_response(),
        Ok(Err(response)) => response,
        Err(err) => db_error(err),
    }
}

struct TimedEvent {
    created_at: String,
    /// When this card last changed: `updatedAt` for status cards, `answeredAt`
    /// for answered choices, otherwise `createdAt`. Drives `?since=`.
    changed_at: String,
    id: String,
    event: Event,
}

/// `GET /api/groups/{id}/events?since=<RFC3339>`: only cards that changed after
/// `since`. Same body shape; an empty list means nothing changed, so a client
/// polling with `since` has nothing to show and posts nothing.
type EventsQuery = std::collections::HashMap<String, String>;

fn parse_since(raw: Option<&str>) -> Result<Option<String>, ()> {
    match raw.map(str::trim).filter(|v| !v.is_empty()) {
        None => Ok(None),
        Some(v) => chrono::DateTime::parse_from_rfc3339(v)
            .map(|t| {
                Some(
                    t.with_timezone(&Utc)
                        .to_rfc3339_opts(SecondsFormat::Millis, true),
                )
            })
            .map_err(|_| ()),
    }
}

async fn list_events(
    State(state): State<AppState>,
    AxumPath(group_id): AxumPath<String>,
    Query(query): Query<EventsQuery>,
) -> Response {
    let Ok(since) = parse_since(query.get("since").map(String::as_str)) else {
        return error_response(
            StatusCode::BAD_REQUEST,
            robroz_contract::host_text::SINCE_INVALID,
        );
    };
    let include_thread_replies = query
        .get("includeThreadReplies")
        .map(|v| {
            let v = v.trim();
            v.eq_ignore_ascii_case("true") || v == "1"
        })
        .unwrap_or(false);
    let conn = lock_db(&state);
    let which = since.as_deref().map_or(Cards::All, Cards::Since);
    let result: rusqlite::Result<Option<Vec<serde_json::Value>>> = (|| {
        let Some(timed) =
            group_cards_with_threads(&conn, &group_id, which, include_thread_replies)?
        else {
            return Ok(None);
        };
        let delegations = delegations::group_delegation_events(&conn, &group_id, which)?;
        let mut values: Vec<serde_json::Value> = timed
            .into_iter()
            .map(|item| serde_json::to_value(&item.event).expect("contract events serialise"))
            .collect();
        values.extend(delegations.into_iter().map(|(_, _, v)| v));
        components::decorate_group_events(
            &conn,
            &group_id,
            which,
            include_thread_replies,
            &mut values,
        )?;
        Ok(Some(values))
    })();
    drop(conn);

    match result {
        Ok(None) => error_response(
            StatusCode::NOT_FOUND,
            robroz_contract::host_text::GROUP_NOT_FOUND,
        ),
        Ok(Some(events)) => (
            StatusCode::OK,
            Json(serde_json::json!({ "events": events })),
        )
            .into_response(),
        Err(err) => db_error(err),
    }
}

/// Every card in a group, oldest first, optionally only those that changed after
/// `since` (normalised RFC3339 millis). `None` when the group does not exist.
/// Shared by `GET …/events` and the live stream.
#[cfg(test)]
fn group_events(
    conn: &Connection,
    group_id: &str,
    since: Option<&str>,
) -> rusqlite::Result<Option<Vec<TimedEvent>>> {
    group_cards(conn, group_id, since.map_or(Cards::All, Cards::Since))
}

/// Which cards [`group_cards`] builds.
#[derive(Clone, Copy)]
pub(crate) enum Cards<'a> {
    All,
    /// Changed after this normalised RFC 3339 time (`?since=`).
    Since(&'a str),
    /// Only these card ids (the live stream, from [`event_log`]).
    Only(&'a std::collections::HashSet<String>),
}

/// [`group_events`] with a [`Cards`] filter. For [`Cards::Only`] the
/// messages, tasks and deliveries are filtered in SQL, so a stream rebuilds
/// only what changed instead of the whole group.
fn group_cards(
    conn: &Connection,
    group_id: &str,
    which: Cards<'_>,
) -> rusqlite::Result<Option<Vec<TimedEvent>>> {
    group_cards_with_threads(conn, group_id, which, true)
}

pub(crate) fn group_cards_with_threads(
    conn: &Connection,
    group_id: &str,
    which: Cards<'_>,
    include_thread_replies: bool,
) -> rusqlite::Result<Option<Vec<TimedEvent>>> {
    if !group_exists(conn, group_id)? {
        return Ok(None);
    }
    let root_stats = threads::load_root_stats(conn, group_id)?;
    let (hidden_thread_tasks, hidden_thread_queues) = if include_thread_replies {
        (
            std::collections::HashSet::new(),
            std::collections::HashSet::new(),
        )
    } else {
        threads::thread_card_ids(conn, group_id)?
    };
    let (since, only) = match which {
        Cards::All => (None, None),
        Cards::Since(since) => (Some(since), None),
        Cards::Only(ids) => (None, Some(ids)),
    };
    // `?2` is a JSON array of ids, so the statement text stays fixed.
    let only_json = only.map(|ids| serde_json::to_string(ids).expect("ids serialise"));
    let args: Vec<&str> = std::iter::once(group_id)
        .chain(only_json.as_deref())
        .collect();
    let args = || rusqlite::params_from_iter(args.iter());
    let id_filter = |column: &str| match only {
        Some(_) => format!(" AND {column} IN (SELECT value FROM json_each(?2))"),
        None => String::new(),
    };
    // With an id list, look rows up by primary key: a unary `+` keeps SQLite
    // from scanning the whole group through its `group_id` index instead.
    let by_group = |column: &str| match only {
        Some(_) => format!("+{column}"),
        None => column.to_string(),
    };
    let mut timed = Vec::new();

    {
        let thread_filter = if include_thread_replies {
            ""
        } else {
            " AND m.thread_root_id IS NULL"
        };
        let mut message_stmt = conn.prepare(&format!(
            "SELECT m.id, m.kind, m.body, m.created_at, m.author_user_id, u.name, m.thread_root_id
                 FROM messages m LEFT JOIN users u ON u.id = m.author_user_id
                 WHERE {} = ?1{}{}",
            by_group("m.group_id"),
            id_filter("m.id"),
            thread_filter
        ))?;
        let mut msg_ids = Vec::new();
        let messages = message_stmt.query_map(args(), |row| {
            let id: String = row.get(0)?;
            let created_at: String = row.get(3)?;
            let thread_root_id: Option<String> = row.get(6)?;
            let (thread_reply_count, thread_last_reply_at) = if thread_root_id.is_none() {
                root_stats
                    .get(&id)
                    .map(|(c, t)| (Some(*c), Some(t.clone())))
                    .unwrap_or((None, None))
            } else {
                (None, None)
            };
            Ok(TimedEvent {
                changed_at: created_at.clone(),
                created_at: created_at.clone(),
                id: id.clone(),
                event: Event::Message {
                    id,
                    kind: parse_kind(row.get(1)?)?,
                    body: row.get(2)?,
                    created_at,
                    author_user_id: row.get(4)?,
                    author_name: row.get(5)?,
                    thread_root_id,
                    thread_reply_count,
                    thread_last_reply_at,
                    images: None,
                },
            })
        })?;
        for item in messages {
            let ev = item?;
            msg_ids.push(ev.id.clone());
            timed.push(ev);
        }
        if !msg_ids.is_empty() {
            let mut img_map = images::load_for_messages(conn, group_id, &msg_ids)?;
            for item in &mut timed {
                if let Event::Message { id, images, .. } = &mut item.event {
                    *images = img_map.remove(id.as_str()).filter(|v| !v.is_empty());
                }
            }
        }
    }

    {
        let mut task_stmt = conn.prepare(&format!(
            "SELECT t.id, t.assignee_bot_id, b.name, t.state, t.created_at, t.updated_at, t.container_up, t.failure,
                    EXISTS(
                        SELECT 1 FROM approvals a
                        WHERE a.task_id = t.id AND a.intent_hash = t.intent_hash AND a.decision IS NULL
                    ),
                    t.progress, t.progress_data, t.failure_data, t.started_at, t.canceled_reason
             FROM tasks t
             JOIN bots b ON b.id = t.assignee_bot_id
             WHERE {} = ?1 AND t.turn_hidden = 0{}",
            by_group("t.group_id"),
            id_filter("t.id")
        ))?;
        let tasks = task_stmt.query_map(args(), |row| {
            let id: String = row.get(0)?;
            let created_at: String = row.get(4)?;
            let state = parse_state(row.get(3)?)?;
            let container_up: i64 = row.get(6)?;
            let container_up = container_up != 0;
            let updated_at: String = row.get(5)?;
            // Only a finished task reports why it was not done.
            let (failure, failure_data): (Option<String>, Option<String>) =
                if state == TaskState::Done {
                    (row.get(7)?, row.get(11)?)
                } else {
                    (None, None)
                };
            // Only a blocked task says whether it is waiting for approval or a takeover.
            let waiting_for = if state == TaskState::Blocked {
                let open_approval: i64 = row.get(8)?;
                Some(if open_approval != 0 {
                    WaitingFor::Approval
                } else {
                    WaitingFor::Takeover
                })
            } else {
                None
            };
            // v0.2: a group task's card stays in the group, so no
            // 「已发到主人私聊」 notice any more.
            let progress = progress::shown(state, container_up, row.get(9)?);
            let progress_data: Option<String> = row.get(10)?;
            let (progress_code, progress_params) =
                progress::codes(progress.as_deref(), progress_data.as_deref());
            let (failure_code, failure_detail) =
                failure::codes(failure.as_deref(), failure_data.as_deref());
            Ok(TimedEvent {
                changed_at: updated_at.clone(),
                created_at: created_at.clone(),
                id: id.clone(),
                event: Event::Status {
                    id: id.clone(),
                    task_id: id,
                    bot_id: row.get(1)?,
                    bot_name: row.get(2)?,
                    label: robroz_contract::legacy::status_line(state, container_up).to_string(),
                    state,
                    created_at,
                    updated_at,
                    container_up,
                    failure,
                    waiting_for,
                    progress,
                    status_code: Some(robroz_contract::CardStatusCode::of(state, container_up)),
                    failure_code,
                    failure_detail,
                    progress_code,
                    progress_params,
                    started_at: row.get(12)?,
                    canceled_reason: row.get(13)?,
                },
            })
        })?;
        for item in tasks {
            timed.push(item?);
        }
    }

    {
        let mut delivery_stmt = conn.prepare(&format!(
            "SELECT d.id, d.summary, d.path, d.briefing, d.created_at, d.failure, d.needs_setup,
                    d.task_id, t.assignee_bot_id, b.name, d.failure_data
             FROM deliveries d
             LEFT JOIN tasks t ON t.id = d.task_id
             LEFT JOIN bots b ON b.id = t.assignee_bot_id
             WHERE {} = ?1{}",
            by_group("d.group_id"),
            id_filter("d.id")
        ))?;
        let deliveries = delivery_stmt.query_map(args(), |row| {
            let id: String = row.get(0)?;
            let created_at: String = row.get(4)?;
            let briefing: i64 = row.get(3)?;
            let failure: Option<String> = row.get(5)?;
            let failure_data: Option<String> = row.get(10)?;
            let (failure_code, failure_detail) =
                failure::codes(failure.as_deref(), failure_data.as_deref());
            Ok(TimedEvent {
                changed_at: created_at.clone(),
                created_at: created_at.clone(),
                id: id.clone(),
                event: Event::Delivery {
                    id,
                    summary: row.get(1)?,
                    path: row.get(2)?,
                    briefing: briefing != 0,
                    created_at,
                    failure,
                    needs_setup: row.get(6)?,
                    task_id: row.get(7)?,
                    bot_id: row.get(8)?,
                    bot_name: row.get(9)?,
                    badge: (briefing != 0).then_some(robroz_contract::DeliveryBadge::Briefing),
                    failure_code,
                    failure_detail,
                },
            })
        })?;
        for item in deliveries {
            timed.push(item?);
        }
    }

    timed.extend(choices::timed_events(conn, group_id)?);
    timed.extend(approvals::timed_events(conn, group_id)?);
    timed.extend(approvals::reminder_events(conn, group_id)?);
    timed.extend(proposals::timed_events(conn, group_id)?);
    timed.extend(queue::timed_events(conn, group_id)?);
    timed.extend(handoff::timed_events(conn, group_id)?);
    if !hidden_thread_tasks.is_empty() || !hidden_thread_queues.is_empty() {
        timed.retain(|item| {
            if let Event::Queue { message_id, .. } = &item.event {
                if hidden_thread_queues.contains(message_id) {
                    return false;
                }
            }
            threads::event_task_id(&item.event)
                .map(|tid| !hidden_thread_tasks.contains(tid))
                .unwrap_or(true)
        });
    }
    if let Some(since) = since {
        timed.retain(|item| item.changed_at.as_str() > since);
    }
    // Choices, approvals, reminders, confirm, queue and hand-off cards are few; filter here.
    if let Some(ids) = only {
        timed.retain(|item| ids.contains(&item.id));
    }

    timed.sort_by(|a, b| {
        a.created_at
            .cmp(&b.created_at)
            .then_with(|| a.id.cmp(&b.id))
    });
    Ok(Some(timed))
}

#[cfg(test)]
mod owner_tests;
#[cfg(test)]
mod wave1_tests;
#[cfg(test)]
mod wave2_tests;
#[cfg(test)]
mod wave3_tests;
#[cfg(test)]
mod wave4_tests;
#[cfg(test)]
mod wave5_tests;
#[cfg(test)]
mod wave6_tests;

#[cfg(test)]
mod tests {
    use std::path::{Path, PathBuf};

    use axum::body::Body;
    use axum::http::{Request, Response, StatusCode};
    use axum::Router;
    use http_body_util::BodyExt;
    use rusqlite::Connection;
    use serde_json::{json, Value};
    use tower::ServiceExt;

    fn temp_db() -> PathBuf {
        let path = std::env::temp_dir().join(format!("robroz-test-{}.db", uuid::Uuid::new_v4()));
        assert_ne!(
            path,
            PathBuf::from("./robroz.db"),
            "tests must not use the default database path"
        );
        path
    }

    #[cfg(unix)]
    #[test]
    fn a_database_file_is_mode_0600_even_if_it_was_looser() {
        use std::os::unix::fs::PermissionsExt;
        let path = temp_db();
        std::fs::write(&path, b"").unwrap();
        let mut loose = std::fs::metadata(&path).unwrap().permissions();
        loose.set_mode(0o644);
        std::fs::set_permissions(&path, loose).unwrap();
        let _host = super::Host::open(&path, std::env::temp_dir(), "robroz-runner:local").unwrap();
        let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        let _ = std::fs::remove_file(&path);
        assert_eq!(mode, 0o600, "open tightens an existing file");
    }

    /// Volumes and control dirs go to temp, never `./data` in the repo.
    fn test_app(path: &Path) -> Router {
        app_on(path, &temp_volumes())
    }

    async fn call(app: &Router, request: Request<Body>) -> Response<Body> {
        app.clone().oneshot(request).await.expect("oneshot")
    }

    async fn read_json(response: Response<Body>) -> (StatusCode, Value) {
        let status = response.status();
        let bytes = response
            .into_body()
            .collect()
            .await
            .expect("body")
            .to_bytes();
        let value = serde_json::from_slice(&bytes).unwrap_or_else(|_| {
            panic!("response was not json: {}", String::from_utf8_lossy(&bytes))
        });
        (status, value)
    }

    fn post(uri: &str, body: Value) -> Request<Body> {
        Request::builder()
            .method("POST")
            .uri(uri)
            .header("content-type", "application/json")
            .body(Body::from(body.to_string()))
            .unwrap()
    }

    fn get(uri: &str) -> Request<Body> {
        Request::builder()
            .method("GET")
            .uri(uri)
            .body(Body::empty())
            .unwrap()
    }

    async fn create_group(app: &Router, name: &str) -> Value {
        let (status, body) =
            read_json(call(app, post("/api/groups", json!({ "name": name }))).await).await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
        body
    }

    async fn add_member(
        app: &Router,
        group_id: &str,
        bot_id: &str,
        name: &str,
    ) -> (StatusCode, Value) {
        read_json(
            call(
                app,
                post(
                    &format!("/api/groups/{group_id}/members"),
                    json!({ "botId": bot_id, "name": name }),
                ),
            )
            .await,
        )
        .await
    }

    #[tokio::test]
    async fn flow_message_and_one_queued_status() {
        let path = temp_db();
        let app = test_app(&path);

        let group = create_group(&app, "设计群").await;
        assert_eq!(group["tenantId"], "local");
        assert_eq!(group["name"], "设计群");
        let group_id = group["id"].as_str().unwrap();

        let (status, member) = add_member(&app, group_id, "bot-ada", "Ada").await;
        assert_eq!(status, StatusCode::CREATED, "{member}");
        assert_eq!(member["groupId"], group_id);
        assert_eq!(member["botId"], "bot-ada");
        assert_eq!(member["name"], "Ada");

        let (status, message) = read_json(
            call(
                &app,
                post(
                    &format!("/api/groups/{group_id}/messages"),
                    json!({ "kind": "text", "body": "hello" }),
                ),
            )
            .await,
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{message}");
        assert_eq!(message["kind"], "text");
        assert_eq!(message["body"], "hello");
        assert!(message["createdAt"].as_str().unwrap().contains('T'));

        let (status, task) = read_json(
            call(
                &app,
                post(
                    &format!("/api/groups/{group_id}/tasks"),
                    json!({ "assigneeBotId": "bot-ada", "prompt": "画一张草图" }),
                ),
            )
            .await,
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{task}");
        assert_eq!(
            task,
            json!({
                "id": task["id"],
                "assigneeBotId": "bot-ada",
                "prompt": "画一张草图",
                "state": "queued"
            })
        );

        let (status, events) =
            read_json(call(&app, get(&format!("/api/groups/{group_id}/events"))).await).await;
        assert_eq!(status, StatusCode::OK, "{events}");
        let list = events["events"].as_array().unwrap();
        assert_eq!(list.len(), 2, "{events}");

        let messages: Vec<&Value> = list.iter().filter(|e| e["type"] == "message").collect();
        let statuses: Vec<&Value> = list.iter().filter(|e| e["type"] == "status").collect();
        assert_eq!(messages.len(), 1);
        assert_eq!(statuses.len(), 1, "exactly one status card");
        assert_eq!(messages[0]["id"], message["id"]);
        assert_eq!(messages[0]["kind"], "text");
        assert_eq!(messages[0]["body"], "hello");
        assert_eq!(messages[0]["createdAt"], message["createdAt"]);

        let card = statuses[0];
        assert_eq!(card["id"], task["id"]);
        assert_eq!(card["taskId"], task["id"]);
        assert_eq!(card["botId"], "bot-ada");
        assert_eq!(card["botName"], "Ada");
        assert_eq!(card["state"], "queued");
        assert_eq!(card["label"], "排队");
        assert!(card["createdAt"].as_str().unwrap().contains('T'));
        assert!(card["updatedAt"].as_str().unwrap().contains('T'));

        let db = Connection::open(&path).unwrap();
        let tenant: String = db
            .query_row(
                "SELECT tenant_id FROM groups WHERE id = ?1",
                [group_id],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(tenant, "local");
        let bot_tenant: String = db
            .query_row(
                "SELECT tenant_id FROM bots WHERE id = 'bot-ada'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(bot_tenant, "local");
        let task_state: String = db
            .query_row("SELECT state FROM tasks", [], |row| row.get(0))
            .unwrap();
        assert_eq!(task_state, "queued");
    }

    #[tokio::test]
    async fn task_for_non_member_is_rejected_and_absent_from_events() {
        let path = temp_db();
        let app = test_app(&path);
        let group_id = create_group(&app, "空群").await["id"]
            .as_str()
            .unwrap()
            .to_string();

        let (status, body) = read_json(
            call(
                &app,
                post(
                    &format!("/api/groups/{group_id}/tasks"),
                    json!({ "assigneeBotId": "bot-missing", "prompt": "做点什么" }),
                ),
            )
            .await,
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(
            body,
            json!({ "error": "这个 Bot 不在群里", "code": "bot_not_in_group" })
        );

        let (status, events) =
            read_json(call(&app, get(&format!("/api/groups/{group_id}/events"))).await).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(events, json!({ "events": [] }));

        let db = Connection::open(&path).unwrap();
        let n: i64 = db
            .query_row("SELECT COUNT(*) FROM tasks", [], |row| row.get(0))
            .unwrap();
        assert_eq!(n, 0);
    }

    #[tokio::test]
    async fn two_tasks_produce_two_status_cards() {
        let path = temp_db();
        let app = test_app(&path);
        let group_id = create_group(&app, "双任务").await["id"]
            .as_str()
            .unwrap()
            .to_string();
        let (status, _) = add_member(&app, &group_id, "bot-ada", "Ada").await;
        assert_eq!(status, StatusCode::CREATED);
        let (status, _) = add_member(&app, &group_id, "bot-bea", "Bea").await;
        assert_eq!(status, StatusCode::CREATED);

        for (bot, prompt) in [("bot-ada", "第一件"), ("bot-bea", "第二件")] {
            let (status, task) = read_json(
                call(
                    &app,
                    post(
                        &format!("/api/groups/{group_id}/tasks"),
                        json!({ "assigneeBotId": bot, "prompt": prompt }),
                    ),
                )
                .await,
            )
            .await;
            assert_eq!(status, StatusCode::CREATED, "{task}");
            assert_eq!(task["state"], "queued");
        }

        let (status, events) =
            read_json(call(&app, get(&format!("/api/groups/{group_id}/events"))).await).await;
        assert_eq!(status, StatusCode::OK, "{events}");
        let list = events["events"].as_array().unwrap();
        assert_eq!(list.len(), 2, "{events}");
        assert!(list.iter().all(|e| e["type"] == "status"));
        assert!(list
            .iter()
            .all(|e| e["state"] == "queued" && e["label"] == "排队"));
        let mut bots: Vec<&str> = list.iter().map(|e| e["botId"].as_str().unwrap()).collect();
        bots.sort_unstable();
        assert_eq!(bots, ["bot-ada", "bot-bea"]);
        assert!(list.iter().all(|e| e["id"] == e["taskId"]));
        assert_ne!(list[0]["id"], list[1]["id"]);
        assert!(list[0]["createdAt"].as_str().unwrap() <= list[1]["createdAt"].as_str().unwrap());
    }

    #[tokio::test]
    async fn image_and_file_kinds_are_stored() {
        let path = temp_db();
        let app = test_app(&path);
        let group_id = create_group(&app, "附件群").await["id"]
            .as_str()
            .unwrap()
            .to_string();

        for (kind, body) in [("image", "pic.png"), ("file", "notes.pdf")] {
            let (status, message) = read_json(
                call(
                    &app,
                    post(
                        &format!("/api/groups/{group_id}/messages"),
                        json!({ "kind": kind, "body": body }),
                    ),
                )
                .await,
            )
            .await;
            assert_eq!(status, StatusCode::CREATED, "{message}");
            assert_eq!(message["kind"], kind);
            assert_eq!(message["body"], body);
        }

        let (status, events) =
            read_json(call(&app, get(&format!("/api/groups/{group_id}/events"))).await).await;
        assert_eq!(status, StatusCode::OK, "{events}");
        let list = events["events"].as_array().unwrap();
        assert_eq!(list.len(), 2);
        assert!(list.iter().all(|e| e["type"] == "message"));
        let image = list.iter().find(|e| e["kind"] == "image").unwrap();
        let file = list.iter().find(|e| e["kind"] == "file").unwrap();
        assert_eq!(image["body"], "pic.png");
        assert_eq!(file["body"], "notes.pdf");
        assert!(list[0]["createdAt"].as_str().unwrap() <= list[1]["createdAt"].as_str().unwrap());
    }

    #[tokio::test]
    async fn repeat_member_add_does_not_duplicate() {
        let path = temp_db();
        let app = test_app(&path);
        let group_id = create_group(&app, "成员群").await["id"]
            .as_str()
            .unwrap()
            .to_string();

        let (first_status, first) = add_member(&app, &group_id, "bot-ada", "Ada").await;
        assert_eq!(first_status, StatusCode::CREATED, "{first}");
        let (second_status, second) = add_member(&app, &group_id, "bot-ada", "Ada").await;
        assert_eq!(second_status, StatusCode::OK, "{second}");
        assert_eq!(first, second);

        let db = Connection::open(&path).unwrap();
        let memberships: i64 = db
            .query_row("SELECT COUNT(*) FROM memberships", [], |row| row.get(0))
            .unwrap();
        let bots: i64 = db
            .query_row("SELECT COUNT(*) FROM bots", [], |row| row.get(0))
            .unwrap();
        assert_eq!(memberships, 1);
        assert_eq!(bots, 1);
    }

    #[tokio::test]
    async fn validation_errors() {
        let path = temp_db();
        let app = test_app(&path);

        let (status, body) =
            read_json(call(&app, post("/api/groups", json!({ "name": "  " }))).await).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(body, json!({ "error": "请填写名称", "code": "need_name" }));

        let (status, body) = read_json(
            call(
                &app,
                post(
                    "/api/groups/missing/members",
                    json!({ "botId": "b", "name": "n" }),
                ),
            )
            .await,
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(
            body,
            json!({ "error": "群不存在", "code": "group_not_found" })
        );

        let group_id = create_group(&app, "校验").await["id"]
            .as_str()
            .unwrap()
            .to_string();

        let (status, body) = read_json(
            call(
                &app,
                post(
                    &format!("/api/groups/{group_id}/members"),
                    json!({ "botId": "", "name": "n" }),
                ),
            )
            .await,
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(body, json!({ "error": "请填写名称", "code": "need_name" }));

        let (status, body) = read_json(
            call(
                &app,
                post(
                    &format!("/api/groups/{group_id}/messages"),
                    json!({ "kind": "video", "body": "x" }),
                ),
            )
            .await,
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(
            body,
            json!({ "error": "kind 只能是 text、image 或 file", "code": "bad_message_kind" })
        );

        let (status, body) = read_json(
            call(
                &app,
                post(
                    &format!("/api/groups/{group_id}/messages"),
                    json!({ "kind": "text", "body": " " }),
                ),
            )
            .await,
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(body, json!({ "error": "请填写内容", "code": "need_text" }));

        let (status, body) = read_json(call(&app, get("/api/groups/missing/events")).await).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(
            body,
            json!({ "error": "群不存在", "code": "group_not_found" })
        );

        let (status, body) = read_json(
            call(
                &app,
                post(
                    &format!("/api/groups/{group_id}/tasks"),
                    json!({ "assigneeBotId": "bot-ada", "prompt": "" }),
                ),
            )
            .await,
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(body, json!({ "error": "请填写内容", "code": "need_text" }));
    }

    fn temp_volumes() -> PathBuf {
        let path = std::env::temp_dir().join(format!("robroz-vol-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&path).unwrap();
        path
    }

    fn pump_db(db: &Path, volumes: &Path, sandbox: &mut dyn super::Sandbox) {
        pump_db_limit(db, volumes, sandbox, 8);
    }

    fn pump_db_limit(db: &Path, volumes: &Path, sandbox: &mut dyn super::Sandbox, limit: u64) {
        let conn = Connection::open(db).unwrap();
        conn.busy_timeout(std::time::Duration::from_secs(5))
            .unwrap();
        super::pump(
            &conn,
            sandbox,
            volumes,
            &control_of(volumes),
            "robroz-runner:local",
            limit,
        )
        .unwrap();
    }

    fn post_empty(uri: &str) -> Request<Body> {
        Request::builder()
            .method("POST")
            .uri(uri)
            .body(Body::empty())
            .unwrap()
    }

    /// Control root next to (never inside) the test volumes root.
    fn control_of(volumes: &Path) -> PathBuf {
        volumes.with_extension("control")
    }

    fn app_on(db: &Path, volumes: &Path) -> Router {
        // These tests cover the turns every bro takes on a message that names
        // nobody, so they run with the single responder off. Its own tests
        // are in `responder/tests.rs`.
        super::Host::open(db, volumes, "robroz-runner:local")
            .unwrap()
            .with_single_responder(false)
            .with_control_root(control_of(volumes))
            .router()
    }

    fn statuses(events: &Value) -> Vec<&Value> {
        events["events"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|e| e["type"] == "status")
            .collect()
    }

    fn deliveries(events: &Value) -> Vec<&Value> {
        events["events"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|e| e["type"] == "delivery")
            .collect()
    }

    async fn events_of(app: &Router, group_id: &str) -> Value {
        let (status, events) =
            read_json(call(app, get(&format!("/api/groups/{group_id}/events"))).await).await;
        assert_eq!(status, StatusCode::OK, "{events}");
        events
    }

    async fn seed_task(app: &Router, group_name: &str, prompt: &str) -> (String, String) {
        let group_id = create_group(app, group_name).await["id"]
            .as_str()
            .unwrap()
            .to_string();
        let (status, _) = add_member(app, &group_id, "bot-ada", "Ada").await;
        assert_eq!(status, StatusCode::CREATED);
        let (status, task) = read_json(
            call(
                app,
                post(
                    &format!("/api/groups/{group_id}/tasks"),
                    json!({ "assigneeBotId": "bot-ada", "prompt": prompt }),
                ),
            )
            .await,
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{task}");
        assert_eq!(task["state"], "queued");
        (group_id, task["id"].as_str().unwrap().to_string())
    }

    #[tokio::test]
    async fn created_task_without_pump_stays_queued_without_delivery() {
        let path = temp_db();
        let app = test_app(&path);
        let (group_id, task_id) = seed_task(&app, "未推进", "先别跑").await;
        let events = events_of(&app, &group_id).await;
        let cards = statuses(&events);
        assert_eq!(cards.len(), 1);
        assert_eq!(cards[0]["id"], task_id);
        assert_eq!(cards[0]["state"], "queued");
        assert_eq!(cards[0]["label"], "排队");
        assert_eq!(cards[0]["containerUp"], false);
        assert!(deliveries(&events).is_empty());
    }

    #[tokio::test]
    async fn pump_finishes_container_keeps_file_and_delivers() {
        let path = temp_db();
        let volumes = temp_volumes();
        let app = test_app(&path);
        let prompt = "画一张草图";
        let (group_id, task_id) = seed_task(&app, "沙箱", prompt).await;
        let before = events_of(&app, &group_id).await;
        assert_eq!(statuses(&before)[0]["label"], "排队");
        assert_eq!(statuses(&before)[0]["statusCode"], "queued");
        let created_at = statuses(&before)[0]["createdAt"]
            .as_str()
            .unwrap()
            .to_string();
        let updated_queued = statuses(&before)[0]["updatedAt"]
            .as_str()
            .unwrap()
            .to_string();

        let mut fake = super::sandbox::FakeSandbox::new();
        pump_db(&path, &volumes, &mut fake);
        assert_eq!(fake.names(), vec![format!("robroz-{task_id}")]);

        let running = events_of(&app, &group_id).await;
        let cards = statuses(&running);
        assert_eq!(cards.len(), 1, "same status card, not one per state");
        assert_eq!(cards[0]["id"], task_id);
        assert_eq!(cards[0]["taskId"], task_id);
        assert_eq!(cards[0]["state"], "running");
        assert_eq!(cards[0]["label"], "进行");
        assert_eq!(cards[0]["statusCode"], "running");
        assert!(cards[0].get("failureCode").is_none());
        assert_eq!(cards[0]["containerUp"], true);
        assert_eq!(cards[0]["createdAt"], created_at);
        assert_ne!(cards[0]["updatedAt"], updated_queued);
        assert!(deliveries(&running).is_empty());

        fake.finish(0);
        let group_dir = fake.containers[0].group_dir.clone();
        let recorded = group_dir.join(format!("tasks/{task_id}/result.txt"));
        assert_eq!(std::fs::read(&recorded).unwrap(), prompt.as_bytes());
        assert!(group_dir.ends_with(&group_id));

        pump_db(&path, &volumes, &mut fake);
        assert!(
            fake.names().is_empty(),
            "container list is empty after finish"
        );
        assert!(group_dir.is_dir(), "group directory remains");
        assert!(
            recorded.is_file(),
            "file remains after the container is removed"
        );
        assert_eq!(std::fs::read(&recorded).unwrap(), prompt.as_bytes());

        let done = events_of(&app, &group_id).await;
        let cards = statuses(&done);
        assert_eq!(cards.len(), 1);
        assert_eq!(cards[0]["id"], task_id);
        assert_eq!(cards[0]["state"], "done");
        assert_eq!(cards[0]["label"], "完成");
        assert_eq!(cards[0]["statusCode"], "done");
        assert!(cards[0].get("failureCode").is_none());
        assert!(cards[0].get("failureDetail").is_none());
        assert_eq!(cards[0]["containerUp"], false);
        assert_eq!(cards[0]["createdAt"], created_at);
        assert_ne!(cards[0]["updatedAt"], created_at);
        let delivered = deliveries(&done);
        assert_eq!(delivered.len(), 1);
        let rel = format!("tasks/{task_id}/result.txt");
        assert_eq!(delivered[0]["path"], rel);
        assert!(!rel.starts_with('/'));
        assert!(!rel.contains("workspace"));
        assert_eq!(delivered[0]["summary"], "已写入结果");
        assert_eq!(delivered[0]["briefing"], false);
        assert_eq!(delivered[0]["type"], "delivery");
    }

    #[tokio::test]
    async fn delivery_from_a_task_carries_bot_name() {
        let path = temp_db();
        let volumes = temp_volumes();
        let app = test_app(&path);
        let (group_id, task_id) = seed_task(&app, "归属", "写结果").await;
        let mut fake = super::sandbox::FakeSandbox::new();
        pump_db(&path, &volumes, &mut fake);
        fake.finish(0);
        pump_db(&path, &volumes, &mut fake);
        let events = events_of(&app, &group_id).await;
        let delivered = deliveries(&events);
        assert_eq!(delivered.len(), 1);
        assert_eq!(delivered[0]["taskId"], task_id);
        assert_eq!(delivered[0]["botId"], "bot-ada");
        assert_eq!(delivered[0]["botName"], "Ada");
    }

    #[tokio::test]
    async fn start_failure_leaves_task_queued_without_delivery() {
        let path = temp_db();
        let volumes = temp_volumes();
        let app = test_app(&path);
        let (group_id, task_id) = seed_task(&app, "起不来", "不要容器").await;
        let mut fake = super::sandbox::FakeSandbox::new();
        fake.fail_start = true;
        pump_db(&path, &volumes, &mut fake);
        assert!(fake.names().is_empty());
        let events = events_of(&app, &group_id).await;
        let cards = statuses(&events);
        assert_eq!(cards.len(), 1);
        assert_eq!(cards[0]["id"], task_id);
        assert_eq!(cards[0]["state"], "queued");
        assert!(deliveries(&events).is_empty());
    }

    #[tokio::test]
    async fn nonzero_exit_removes_container_and_ends_as_dead_run() {
        let path = temp_db();
        let volumes = temp_volumes();
        let app = test_app(&path);
        let (group_id, _) = seed_task(&app, "失败退出", "会失败").await;
        let mut fake = super::sandbox::FakeSandbox::new();
        pump_db(&path, &volumes, &mut fake);
        fake.finish(1);
        pump_db(&path, &volumes, &mut fake);
        assert!(fake.names().is_empty());
        let events = events_of(&app, &group_id).await;
        assert_eq!(statuses(&events)[0]["state"], "done");
        assert_eq!(statuses(&events)[0]["failure"], "没写出结果");
        assert_eq!(statuses(&events)[0]["failureCode"], "no_result");
        assert!(statuses(&events)[0].get("failureDetail").is_none());
        assert_eq!(statuses(&events)[0]["statusCode"], "done");
        assert_eq!(statuses(&events)[0]["label"], "完成");
        assert_eq!(statuses(&events)[0]["containerUp"], false);
        assert!(deliveries(&events).is_empty());
    }

    #[tokio::test]
    async fn missing_file_removes_container_and_ends_as_dead_run() {
        let path = temp_db();
        let volumes = temp_volumes();
        let app = test_app(&path);
        let (group_id, _) = seed_task(&app, "没文件", "没有结果").await;
        let mut fake = super::sandbox::FakeSandbox::new();
        pump_db(&path, &volumes, &mut fake);
        fake.finish_without_output(0);
        pump_db(&path, &volumes, &mut fake);
        assert!(fake.names().is_empty());
        let events = events_of(&app, &group_id).await;
        assert_eq!(statuses(&events)[0]["state"], "done");
        assert_eq!(statuses(&events)[0]["failure"], "没写出结果");
        assert_eq!(statuses(&events)[0]["failureCode"], "no_result");
        assert!(statuses(&events)[0].get("failureDetail").is_none());
        assert_eq!(statuses(&events)[0]["statusCode"], "done");
        assert_eq!(statuses(&events)[0]["label"], "完成");
        assert_eq!(statuses(&events)[0]["containerUp"], false);
        assert!(deliveries(&events).is_empty());
    }

    #[tokio::test]
    async fn groups_do_not_share_a_volume() {
        let path = temp_db();
        let volumes = temp_volumes();
        let app = test_app(&path);
        let (group_a, _) = seed_task(&app, "甲", "a").await;
        let (group_b, _) = seed_task(&app, "乙", "b").await;
        let mut fake = super::sandbox::FakeSandbox::new();
        pump_db(&path, &volumes, &mut fake);
        assert_eq!(fake.containers.len(), 2);
        let dir_a = fake
            .containers
            .iter()
            .find(|c| c.group_dir.ends_with(&group_a))
            .unwrap()
            .group_dir
            .clone();
        let dir_b = fake
            .containers
            .iter()
            .find(|c| c.group_dir.ends_with(&group_b))
            .unwrap()
            .group_dir
            .clone();
        assert_ne!(dir_a, dir_b);
        assert!(dir_a.is_dir());
        assert!(dir_b.is_dir());

        let (status, _) = add_member(&app, &group_a, "bot-bea", "Bea").await;
        assert_eq!(status, StatusCode::CREATED);
        let (status, _) = read_json(
            call(
                &app,
                post(
                    &format!("/api/groups/{group_a}/tasks"),
                    json!({ "assigneeBotId": "bot-bea", "prompt": "again" }),
                ),
            )
            .await,
        )
        .await;
        assert_eq!(status, StatusCode::CREATED);
        pump_db(&path, &volumes, &mut fake);
        let again = fake
            .containers
            .iter()
            .find(|c| c.prompt == "again")
            .unwrap();
        assert_eq!(again.group_dir, dir_a);
    }

    #[tokio::test]
    async fn get_under_limit_still_finishes_done() {
        let path = temp_db();
        let volumes = temp_volumes();
        let app = test_app(&path);
        let prompt = "robroz-action:get\n画一张草图";
        let (group_id, task_id) = seed_task(&app, "配额内", prompt).await;
        let mut fake = super::sandbox::FakeSandbox::new();
        pump_db_limit(&path, &volumes, &mut fake, 8);
        assert_eq!(
            statuses(&events_of(&app, &group_id).await)[0]["containerUp"],
            true
        );
        fake.finish(0);
        let group_dir = fake.containers[0].group_dir.clone();
        pump_db_limit(&path, &volumes, &mut fake, 8);
        assert!(fake.names().is_empty());
        let events = events_of(&app, &group_id).await;
        assert_eq!(statuses(&events)[0]["state"], "done");
        assert_eq!(statuses(&events)[0]["label"], "完成");
        assert_eq!(statuses(&events)[0]["containerUp"], false);
        assert_eq!(deliveries(&events).len(), 1);
        assert_eq!(
            deliveries(&events)[0]["path"],
            format!("tasks/{task_id}/result.txt")
        );
        assert_eq!(
            std::fs::read(group_dir.join(format!("tasks/{task_id}/result.txt"))).unwrap(),
            prompt.as_bytes()
        );
        let conn = Connection::open(&path).unwrap();
        let gets: i64 = conn
            .query_row(
                "SELECT get_count FROM tasks WHERE id = ?1",
                [&task_id],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(gets, 1);
    }

    /// Tier Metered: the GETs of one run against `limit`, ending as done.
    async fn run_with_gets(
        gets: usize,
        limit: u64,
        extra: Option<&str>,
    ) -> (Router, String, String) {
        let path = temp_db();
        let volumes = temp_volumes();
        let app = test_app(&path);
        let prompt = vec!["robroz-action:get"; gets].join("\n") + "\n画一张草图";
        let (group_id, task_id) = seed_task(&app, "出网", &prompt).await;
        let mut fake = super::sandbox::FakeSandbox::new();
        pump_db_limit(&path, &volumes, &mut fake, limit);
        fake.finish(0);
        if let Some(line) = extra {
            let outbound = fake.containers[0]
                .group_dir
                .join(format!("tasks/{task_id}/outbound.txt"));
            std::fs::write(&outbound, line).unwrap();
        }
        pump_db_limit(&path, &volumes, &mut fake, limit);
        assert!(fake.names().is_empty(), "container removed");
        (app, group_id, task_id)
    }

    #[tokio::test]
    async fn get_at_limit_finishes_done() {
        let (app, group_id, _) = run_with_gets(2, 2, None).await;
        let events = events_of(&app, &group_id).await;
        assert_eq!(statuses(&events)[0]["state"], "done");
        assert!(statuses(&events)[0].get("failure").is_none());
        assert_eq!(deliveries(&events).len(), 1);
    }

    #[tokio::test]
    async fn get_over_limit_fails_done_not_blocked() {
        let (app, group_id, _) = run_with_gets(3, 2, None).await;
        let events = events_of(&app, &group_id).await;
        let card = statuses(&events)[0];
        assert_eq!(card["state"], "done");
        assert_eq!(card["failure"], "出网超额：已用 3 次，上限 2");
        assert_eq!(card["failureCode"], "outbound_over_quota");
        assert_eq!(card["failureDetail"], "3/2");
        assert_eq!(card["containerUp"], false);
        assert!(deliveries(&events).is_empty(), "no successful delivery");
        assert!(events["events"]
            .as_array()
            .unwrap()
            .iter()
            .all(|e| e["type"] != "approval"));
    }

    #[tokio::test]
    async fn non_get_outbound_fails_without_blocking() {
        let (app, group_id, _) = run_with_gets(0, 8, Some("POST\n")).await;
        let events = events_of(&app, &group_id).await;
        assert_eq!(statuses(&events)[0]["state"], "done");
        assert_eq!(statuses(&events)[0]["failure"], "出网只允许 GET：用了 POST");
        assert_eq!(statuses(&events)[0]["failureCode"], "outbound_not_get");
        assert_eq!(statuses(&events)[0]["failureDetail"], "POST");
        assert_eq!(statuses(&events)[0]["containerUp"], false);
        assert!(deliveries(&events).is_empty());
    }

    /// Tier Allow: a workspace write finishes without any card for a person.
    #[tokio::test]
    async fn workspace_write_needs_no_card() {
        let (app, group_id, _) = run_with_gets(0, 8, None).await;
        let events = events_of(&app, &group_id).await;
        let kinds: Vec<&str> = events["events"]
            .as_array()
            .unwrap()
            .iter()
            .map(|e| e["type"].as_str().unwrap())
            .collect();
        assert!(
            kinds
                .iter()
                .all(|k| matches!(*k, "message" | "status" | "delivery")),
            "{kinds:?}"
        );
        assert_eq!(statuses(&events)[0]["state"], "done");
        assert!(statuses(&events)[0].get("failure").is_none());
        assert_eq!(deliveries(&events).len(), 1);
    }

    #[tokio::test]
    async fn captcha_blocks_like_external() {
        let path = temp_db();
        let volumes = temp_volumes();
        let app = test_app(&path);
        let (group_id, task_id) = seed_task(&app, "验证码", "robroz-action:captcha").await;
        let mut fake = super::sandbox::FakeSandbox::new();
        pump_db(&path, &volumes, &mut fake);
        fake.finish(0);
        let group_dir = fake.containers[0].group_dir.clone();
        pump_db(&path, &volumes, &mut fake);
        assert!(fake.names().is_empty());
        assert!(!group_dir
            .join(format!("tasks/{task_id}/result.txt"))
            .exists());
        let events = events_of(&app, &group_id).await;
        assert_eq!(statuses(&events)[0]["state"], "blocked");
        assert_eq!(statuses(&events)[0]["label"], "卡住");
        assert_eq!(statuses(&events)[0]["statusCode"], "blocked");
        assert_eq!(statuses(&events)[0]["containerUp"], false);
        assert!(deliveries(&events).is_empty());
    }

    #[tokio::test]
    async fn external_blocks_then_resume_rewrites_on_same_directory() {
        let path = temp_db();
        let volumes = temp_volumes();
        let app = app_on(&path, &volumes);
        let prompt = "robroz-action:external\n画一张草图";
        let (group_id, task_id) = seed_task(&app, "外呼", prompt).await;

        let (status, body) =
            read_json(call(&app, post_empty("/api/tasks/missing/resume")).await).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(
            body,
            json!({ "error": "任务不存在", "code": "task_not_found" })
        );
        let (status, body) =
            read_json(call(&app, post_empty(&format!("/api/tasks/{task_id}/resume"))).await).await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(
            body,
            json!({ "error": "这次不能恢复", "code": "cant_resume" })
        );

        let mut fake = super::sandbox::FakeSandbox::new();
        pump_db(&path, &volumes, &mut fake);
        fake.finish(0);
        let group_dir = fake.containers[0].group_dir.clone();
        let intent =
            std::fs::read_to_string(group_dir.join(format!("tasks/{task_id}/intent"))).unwrap();
        assert_eq!(intent.lines().next(), Some("external"));
        assert!(!group_dir
            .join(format!("tasks/{task_id}/result.txt"))
            .exists());
        pump_db(&path, &volumes, &mut fake);
        assert!(fake.names().is_empty());
        let blocked = events_of(&app, &group_id).await;
        assert_eq!(statuses(&blocked)[0]["state"], "blocked");
        assert_eq!(statuses(&blocked)[0]["label"], "卡住");
        assert_eq!(statuses(&blocked)[0]["containerUp"], false);
        assert!(deliveries(&blocked).is_empty());

        let (status, body) =
            read_json(call(&app, post_empty(&format!("/api/tasks/{task_id}/resume"))).await).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body, json!({ "id": task_id, "state": "queued" }));
        assert!(!group_dir.join(format!("tasks/{task_id}/intent")).exists());
        let queued = events_of(&app, &group_id).await;
        assert_eq!(statuses(&queued)[0]["state"], "queued");
        assert_eq!(statuses(&queued)[0]["containerUp"], false);

        pump_db(&path, &volumes, &mut fake);
        assert_eq!(fake.containers.len(), 1);
        assert_eq!(fake.containers[0].group_dir, group_dir);
        fake.finish(0);
        pump_db(&path, &volumes, &mut fake);
        assert!(fake.names().is_empty());
        let result = group_dir.join(format!("tasks/{task_id}/result.txt"));
        assert_eq!(std::fs::read(&result).unwrap(), "画一张草图".as_bytes());
        assert!(group_dir.is_dir());
        let done = events_of(&app, &group_id).await;
        assert_eq!(statuses(&done)[0]["state"], "done");
        assert_eq!(statuses(&done)[0]["label"], "完成");
        assert_eq!(statuses(&done)[0]["containerUp"], false);
        assert_eq!(deliveries(&done).len(), 1);
        assert_eq!(
            deliveries(&done)[0]["path"],
            format!("tasks/{task_id}/result.txt")
        );
        assert_eq!(deliveries(&done)[0]["briefing"], false);
    }

    // ---- bros and private chats ----

    async fn new_bro(app: &Router, body: Option<Value>) -> (StatusCode, Value) {
        read_json(
            call(
                app,
                match body {
                    Some(b) => post("/api/bros", b),
                    None => post_empty("/api/bros"),
                },
            )
            .await,
        )
        .await
    }

    #[tokio::test]
    async fn new_bros_get_default_names_and_a_private_chat() {
        let app = test_app(&temp_db());
        let mut names = Vec::new();
        for _ in 0..3 {
            let (status, bro) = new_bro(&app, None).await;
            assert_eq!(status, StatusCode::CREATED, "{bro}");
            names.push(bro["name"].as_str().unwrap().to_string());
        }
        assert_eq!(names, ["bro", "bro 2", "bro 3"]);
        let (status, named) = new_bro(&app, Some(json!({ "name": "  小明 " }))).await;
        assert_eq!(status, StatusCode::CREATED);
        assert_eq!(named["name"], "小明");
        let (_, next) = new_bro(&app, Some(json!({}))).await;
        assert_eq!(next["name"], "bro 4");

        // The DM is an ordinary group with that one bro, usable for tasks right away.
        let dm = named["dmGroupId"].as_str().unwrap().to_string();
        let (_, groups) = read_json(call(&app, get("/api/groups")).await).await;
        assert!(groups["groups"]
            .as_array()
            .unwrap()
            .iter()
            .any(|g| g["id"] == dm && g["name"] == "小明"));
        let bro_id = named["id"].as_str().unwrap();
        let (status, task) = read_json(
            call(
                &app,
                post(
                    &format!("/api/groups/{dm}/tasks"),
                    json!({ "assigneeBotId": bro_id, "prompt": "你好" }),
                ),
            )
            .await,
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{task}");
        assert_eq!(statuses(&events_of(&app, &dm).await)[0]["botName"], "小明");

        let (status, list) = read_json(call(&app, get("/api/bros")).await).await;
        assert_eq!(status, StatusCode::OK);
        let listed: Vec<&str> = list["bros"]
            .as_array()
            .unwrap()
            .iter()
            .map(|b| b["name"].as_str().unwrap())
            .collect();
        assert_eq!(listed, ["bro", "bro 2", "bro 3", "小明", "bro 4"]);

        let (status, _) = new_bro(&app, Some(json!({ "name": "   " }))).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        let (status, _) = new_bro(&app, Some(json!({ "name": "x".repeat(65) }))).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn rename_bro_and_its_chat_follows() {
        let app = test_app(&temp_db());
        let (_, bro) = new_bro(&app, None).await;
        let id = bro["id"].as_str().unwrap();
        let patch = |name: &str| {
            Request::builder()
                .method("PATCH")
                .uri(format!("/api/bros/{id}"))
                .header("content-type", "application/json")
                .body(Body::from(json!({ "name": name }).to_string()))
                .unwrap()
        };
        let (status, renamed) = read_json(call(&app, patch("阿强")).await).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(renamed["name"], "阿强");
        assert_eq!(renamed["dmGroupId"], bro["dmGroupId"]);
        let (_, groups) = read_json(call(&app, get("/api/groups")).await).await;
        assert_eq!(groups["groups"][0]["name"], "阿强");
        let (_, next) = new_bro(&app, None).await;
        assert_eq!(next["name"], "bro", "the default name is free again");
        let (status, _) = read_json(call(&app, patch("")).await).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        let missing = Request::builder()
            .method("PATCH")
            .uri("/api/bros/nope")
            .header("content-type", "application/json")
            .body(Body::from(r#"{"name":"x"}"#))
            .unwrap();
        let (status, _) = read_json(call(&app, missing).await).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn private_chat_keeps_one_bro_and_existing_bots_can_open_one() {
        let app = test_app(&temp_db());
        let (_, bro) = new_bro(&app, None).await;
        let dm = bro["dmGroupId"].as_str().unwrap();
        let (status, body) = add_member(&app, dm, "bot-other", "Other").await;
        assert_eq!(status, StatusCode::CONFLICT, "{body}");
        let (status, _) = add_member(&app, dm, bro["id"].as_str().unwrap(), "bro").await;
        assert_eq!(status, StatusCode::OK, "re-adding its own bro is a no-op");

        // A bot that came in through a group gets its DM on demand, once.
        let group = create_group(&app, "大群").await["id"]
            .as_str()
            .unwrap()
            .to_string();
        add_member(&app, &group, "bot-ada", "Ada").await;
        let (status, first) = read_json(call(&app, post_empty("/api/bros/bot-ada/dm")).await).await;
        assert_eq!(status, StatusCode::CREATED);
        let (status, again) = read_json(call(&app, post_empty("/api/bros/bot-ada/dm")).await).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(first["dmGroupId"], again["dmGroupId"]);
        assert_ne!(first["dmGroupId"], json!(group));
        let (status, _) = read_json(call(&app, post_empty("/api/bros/nope/dm")).await).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        // Ordinary groups still take many bots.
        let (status, _) = add_member(&app, &group, "bot-bob", "Bob").await;
        assert_eq!(status, StatusCode::CREATED);
    }

    // ---- unread ----

    async fn unread_of(app: &Router, group_id: &str) -> Value {
        let (status, body) =
            read_json(call(app, get(&format!("/api/groups/{group_id}/unread"))).await).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        body
    }

    async fn mark_read(app: &Router, group_id: &str, body: Option<Value>) -> (StatusCode, Value) {
        let uri = format!("/api/groups/{group_id}/read");
        read_json(
            call(
                app,
                match body {
                    Some(b) => post(&uri, b),
                    None => post_empty(&uri),
                },
            )
            .await,
        )
        .await
    }

    #[tokio::test]
    async fn unread_counts_what_bros_sent_since_read() {
        let path = temp_db();
        let volumes = temp_volumes();
        let app = test_app(&path);
        let (group_id, _) = seed_task(&app, "未读", "robroz-action:captcha\n画一张草图").await;
        let fresh = unread_of(&app, &group_id).await;
        assert_eq!(fresh["readAt"], Value::Null);
        assert_eq!(
            fresh["unread"], 0,
            "a queued card and my own messages do not count"
        );
        assert!(fresh["lastActivityAt"].is_string());

        // Stuck task needs you: counts.
        let mut fake = super::sandbox::FakeSandbox::new();
        pump_db(&path, &volumes, &mut fake);
        assert_eq!(
            unread_of(&app, &group_id).await["unread"],
            0,
            "running does not count"
        );
        fake.finish(0);
        pump_db(&path, &volumes, &mut fake);
        assert_eq!(unread_of(&app, &group_id).await["unread"], 1);

        // Reading clears it; the response already carries the new count.
        let (status, read) = mark_read(&app, &group_id, None).await;
        assert_eq!(status, StatusCode::OK, "{read}");
        assert_eq!(read["unread"], 0);
        let read_at = read["readAt"].as_str().unwrap().to_string();

        // A choice card and a delivery after that count again.
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        let (status, _) = post_choice(
            &app,
            &group_id,
            json!({ "botId": "bot-ada", "prompt": "选一个", "options": [{ "id": "a", "label": "A" }, { "id": "b", "label": "B" }] }),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED);
        let (status, _) = resume(
            &app,
            statuses(&events_of(&app, &group_id).await)[0]["id"]
                .as_str()
                .unwrap(),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            unread_of(&app, &group_id).await["unread"],
            1,
            "resuming is not news"
        );
        pump_db(&path, &volumes, &mut fake);
        fake.finish(0);
        pump_db(&path, &volumes, &mut fake);
        assert_eq!(
            unread_of(&app, &group_id).await["unread"],
            2,
            "choice + delivery"
        );

        // Read position only moves forward.
        let (_, back) = mark_read(
            &app,
            &group_id,
            Some(json!({ "readAt": "2000-01-01T00:00:00Z" })),
        )
        .await;
        assert_eq!(back["readAt"], read_at);
        assert_eq!(back["unread"], 2);
    }

    #[tokio::test]
    async fn unread_list_sorts_by_activity_and_validates() {
        let path = temp_db();
        let app = test_app(&path);
        let quiet = create_group(&app, "安静").await["id"]
            .as_str()
            .unwrap()
            .to_string();
        let older = create_group(&app, "旧").await["id"]
            .as_str()
            .unwrap()
            .to_string();
        let newer = create_group(&app, "新").await["id"]
            .as_str()
            .unwrap()
            .to_string();
        for (g, text) in [(&older, "a"), (&newer, "b")] {
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            let (status, _) = read_json(
                call(
                    &app,
                    post(
                        &format!("/api/groups/{g}/messages"),
                        json!({ "kind": "text", "body": text }),
                    ),
                )
                .await,
            )
            .await;
            assert_eq!(status, StatusCode::CREATED);
        }
        let (status, body) = read_json(call(&app, get("/api/unread")).await).await;
        assert_eq!(status, StatusCode::OK);
        let order: Vec<&str> = body["groups"]
            .as_array()
            .unwrap()
            .iter()
            .map(|g| g["groupId"].as_str().unwrap())
            .collect();
        assert_eq!(order, [newer.as_str(), older.as_str(), quiet.as_str()]);
        assert_eq!(body["groups"][2]["lastActivityAt"], Value::Null);

        let (status, _) = read_json(call(&app, get("/api/groups/missing/unread")).await).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        let (status, _) = mark_read(&app, "missing", None).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        let (status, _) = mark_read(&app, &quiet, Some(json!({ "readAt": "soon" }))).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        let (status, _) = mark_read(&app, &quiet, Some(json!({}))).await;
        assert_eq!(status, StatusCode::OK);
    }

    #[test]
    fn unread_table_migrates_old_db() {
        let path = temp_db();
        {
            super::Host::open(&path, temp_volumes(), "x").unwrap();
        }
        Connection::open(&path)
            .unwrap()
            .execute("DROP TABLE group_reads", [])
            .unwrap();
        super::Host::open(&path, temp_volumes(), "x").unwrap();
        super::Host::open(&path, temp_volumes(), "x").unwrap();
        let n: i64 = Connection::open(&path)
            .unwrap()
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE name = 'group_reads'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(n, 1);
    }

    // ---- live stream ----

    /// Reads SSE frames until `n` `data:` events arrived or `wait` passed.
    pub(super) async fn sse_take(
        body: &mut Body,
        n: usize,
        wait: std::time::Duration,
    ) -> Vec<(String, String, Value)> {
        let mut out = Vec::new();
        let mut buf = String::new();
        let deadline = tokio::time::Instant::now() + wait;
        while out.len() < n {
            let Ok(Some(Ok(frame))) = tokio::time::timeout_at(deadline, body.frame()).await else {
                break;
            };
            let Ok(bytes) = frame.into_data() else {
                continue;
            };
            buf.push_str(std::str::from_utf8(&bytes).unwrap());
            while let Some(end) = buf.find("\n\n") {
                let block: String = buf.drain(..end + 2).collect();
                let (mut name, mut id, mut data) = (String::new(), String::new(), None);
                for line in block.lines() {
                    if let Some(v) = line.strip_prefix("event: ") {
                        name = v.into();
                    }
                    if let Some(v) = line.strip_prefix("id: ") {
                        id = v.into();
                    }
                    if let Some(v) = line.strip_prefix("data: ") {
                        data = Some(serde_json::from_str(v).unwrap());
                    }
                }
                if let Some(data) = data {
                    out.push((name, id, data));
                }
            }
        }
        out
    }

    async fn open_stream(app: &Router, group_id: &str, last_id: Option<&str>) -> Response<Body> {
        let mut b = Request::builder()
            .method("GET")
            .uri(format!("/api/groups/{group_id}/stream"));
        if let Some(id) = last_id {
            b = b.header("last-event-id", id);
        }
        call(app, b.body(Body::empty()).unwrap()).await
    }

    async fn say(app: &Router, group_id: &str, text: &str) {
        let (status, _) = read_json(
            call(
                app,
                post(
                    &format!("/api/groups/{group_id}/messages"),
                    json!({ "kind": "text", "body": text }),
                ),
            )
            .await,
        )
        .await;
        assert_eq!(status, StatusCode::CREATED);
    }

    /// Stream contract is the set of events, not their cross-type order.
    /// README「实时推送」promises framing, `Last-Event-ID` / `?since=`, and no
    /// push when nothing changed. It does not promise order across types. A
    /// single snapshot follows `GET …/events`: `createdAt`, then `id`.
    fn assert_events_once(events: &[(String, String, Value)], want: &[&str]) {
        let mut got: Vec<&str> = events.iter().map(|(name, _, _)| name.as_str()).collect();
        let mut expect = want.to_vec();
        got.sort_unstable();
        expect.sort_unstable();
        assert_eq!(got, expect, "complete and not repeated: {events:?}");
    }

    #[tokio::test]
    async fn stream_pushes_new_and_changed_cards_once() {
        let path = temp_db();
        let volumes = temp_volumes();
        let app = test_app(&path);
        let (group_id, task_id) = seed_task(&app, "推送", "画一张草图").await;
        say(&app, &group_id, "第一条").await;

        let resp = open_stream(&app, &group_id, None).await;
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(resp.headers()["content-type"], "text/event-stream");
        let mut body = resp.into_body();
        let wait = std::time::Duration::from_secs(3);
        let backlog = sse_take(&mut body, 2, wait).await;
        assert_events_once(&backlog, &["status", "message"]);
        let status = backlog
            .iter()
            .find(|(name, _, _)| name == "status")
            .unwrap();
        assert_eq!(status.2["state"], "queued");
        assert!(backlog
            .iter()
            .any(|(name, _, data)| name == "message" && data["body"] == "第一条"));

        // Nothing changed: nothing arrives.
        assert!(sse_take(&mut body, 1, super::stream::POLL * 4)
            .await
            .is_empty());

        // New message and a milestone on the same card are pushed.
        say(&app, &group_id, "第二条").await;
        let mut fake = super::sandbox::FakeSandbox::new();
        pump_db(&path, &volumes, &mut fake);
        let live = sse_take(&mut body, 2, wait).await;
        assert_eq!(live.len(), 2, "{live:?}");
        assert!(live
            .iter()
            .any(|(n, _, d)| n == "message" && d["body"] == "第二条"));
        let status = live
            .iter()
            .find(|(n, _, _)| n == "status")
            .expect("status pushed");
        assert_eq!(status.2["id"], task_id, "same card id, replaced in place");
        assert_eq!(status.2["state"], "running");
        assert!(
            sse_take(&mut body, 1, super::stream::POLL * 4)
                .await
                .is_empty(),
            "no repeats"
        );

        // Reconnect from the last id: only what changed afterwards.
        let last = live
            .iter()
            .rev()
            .find(|(_, id, _)| !id.is_empty())
            .map(|(_, id, _)| id.clone())
            .unwrap();
        assert!(last.parse::<i64>().is_ok(), "decimal cursor: {last}");
        drop(body);
        fake.finish(0);
        pump_db(&path, &volumes, &mut fake);
        let mut body = open_stream(&app, &group_id, Some(&last)).await.into_body();
        let resumed = sse_take(&mut body, 3, wait).await;
        assert_events_once(&resumed, &["status", "delivery"]);
        let status = resumed
            .iter()
            .find(|(name, _, _)| name == "status")
            .unwrap();
        assert_eq!(status.2["id"], task_id);
        assert_eq!(status.2["state"], "done");
    }

    fn stream_app(path: &Path, config: super::stream::StreamConfig) -> Router {
        super::Host::open(path, temp_volumes(), "robroz-runner:local")
            .unwrap()
            .with_stream_config(config)
            .router()
    }

    #[tokio::test]
    async fn stream_closes_cleanly_at_its_max_age_and_a_reconnect_misses_nothing() {
        let path = temp_db();
        let config = super::stream::StreamConfig {
            poll: std::time::Duration::from_millis(20),
            max_age: std::time::Duration::from_millis(300),
            ..Default::default()
        };
        let app = stream_app(&path, config);
        let group_id = create_group(&app, "寿命").await["id"]
            .as_str()
            .unwrap()
            .to_string();
        say(&app, &group_id, "一").await;
        let resp = open_stream(&app, &group_id, None).await;
        assert_eq!(resp.headers()["x-accel-buffering"], "no");
        let mut body = resp.into_body();
        let first = sse_take(&mut body, 1, std::time::Duration::from_secs(3)).await;
        let last = first[0].1.clone();
        // The body ends by itself shortly after max age.
        let ended = tokio::time::timeout(std::time::Duration::from_secs(3), async {
            while let Some(frame) = body.frame().await {
                frame.unwrap();
            }
        })
        .await;
        assert!(ended.is_ok(), "stream should end at max age");
        // Written while disconnected, delivered on reconnect. A seq cursor
        // does not resend the last card of the previous stream.
        assert!(last.parse::<i64>().is_ok(), "decimal cursor: {last}");
        say(&app, &group_id, "二").await;
        let mut body = open_stream(&app, &group_id, Some(&last)).await.into_body();
        let resumed = sse_take(&mut body, 2, std::time::Duration::from_secs(1)).await;
        assert_eq!(
            resumed.len(),
            1,
            "seq cursor does not resend the last card: {resumed:?}"
        );
        assert_eq!(resumed[0].2["body"], "二");
    }

    #[tokio::test]
    async fn one_stream_too_many_gets_503_with_retry_after_and_a_slot_frees_on_drop() {
        let path = temp_db();
        let config = super::stream::StreamConfig {
            max_streams: 2,
            ..Default::default()
        };
        let app = stream_app(&path, config);
        let group_id = create_group(&app, "满").await["id"]
            .as_str()
            .unwrap()
            .to_string();
        let a = open_stream(&app, &group_id, None).await;
        let b = open_stream(&app, &group_id, None).await;
        assert_eq!(a.status(), StatusCode::OK);
        assert_eq!(b.status(), StatusCode::OK);
        let c = open_stream(&app, &group_id, None).await;
        assert_eq!(c.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(c.headers()["retry-after"], "5");
        let (_, body) = read_json(c).await;
        assert_eq!(body["code"], super::stream::TOO_MANY_STREAMS);
        // A 404 does not take a slot either way; dropping a stream frees one.
        drop(a);
        let d = open_stream(&app, &group_id, None).await;
        assert_eq!(d.status(), StatusCode::OK);
        drop(b);
        drop(d);
        assert_eq!(
            open_stream(&app, &group_id, None).await.status(),
            StatusCode::OK
        );
    }

    #[tokio::test]
    async fn stream_keep_alive_follows_the_config() {
        let path = temp_db();
        let config = super::stream::StreamConfig {
            keep_alive: std::time::Duration::from_millis(100),
            ..Default::default()
        };
        let app = stream_app(&path, config);
        let group_id = create_group(&app, "保活").await["id"]
            .as_str()
            .unwrap()
            .to_string();
        let mut body = open_stream(&app, &group_id, None).await.into_body();
        let mut text = String::new();
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(2);
        while !text.contains(":") {
            let Ok(Some(Ok(frame))) = tokio::time::timeout_at(deadline, body.frame()).await else {
                break;
            };
            if let Ok(bytes) = frame.into_data() {
                text.push_str(std::str::from_utf8(&bytes).unwrap());
            }
        }
        assert!(
            text.starts_with(':'),
            "a keep-alive comment within 2s: {text:?}"
        );
    }

    #[tokio::test]
    async fn stream_ids_are_a_decimal_cursor_on_the_last_frame_of_a_batch() {
        let path = temp_db();
        let app = test_app(&path);
        let group_id = create_group(&app, "批").await["id"]
            .as_str()
            .unwrap()
            .to_string();
        for text in ["一", "二", "三"] {
            say(&app, &group_id, text).await;
        }
        let wait = std::time::Duration::from_secs(3);
        let mut body = open_stream(&app, &group_id, None).await.into_body();
        let snapshot = sse_take(&mut body, 3, wait).await;
        assert_eq!(snapshot.len(), 3);
        let ids: Vec<&str> = snapshot.iter().map(|(_, id, _)| id.as_str()).collect();
        assert_eq!(&ids[..2], ["", ""], "only the last frame carries the id");
        let cursor: i64 = ids[2].parse().expect("decimal id");
        drop(body);

        // Resuming from it: nothing new, nothing sent.
        let mut body = open_stream(&app, &group_id, Some(ids[2])).await.into_body();
        assert!(sse_take(&mut body, 1, super::stream::POLL * 4)
            .await
            .is_empty());
        say(&app, &group_id, "四").await;
        let live = sse_take(&mut body, 1, wait).await;
        assert_eq!(live[0].2["body"], "四");
        assert!(live[0].1.parse::<i64>().unwrap() > cursor);
        drop(body);

        // An older host's RFC 3339 id still works, by time.
        let mut body = open_stream(&app, &group_id, Some("2000-01-01T00:00:00Z"))
            .await
            .into_body();
        assert_eq!(sse_take(&mut body, 4, wait).await.len(), 4);
    }

    /// PR-C3: a cursor from before what the change log keeps gets a
    /// `resync` frame (no id) and then the full snapshot, its last frame
    /// carrying the id. A cursor the log still covers gets no resync, and a
    /// client that skips the unknown frame still has every card.
    #[tokio::test]
    async fn a_cursor_older_than_the_log_gets_resync_then_the_snapshot() {
        let path = temp_db();
        let app = test_app(&path);
        let group_id = create_group(&app, "重同步").await["id"]
            .as_str()
            .unwrap()
            .to_string();
        for text in ["一", "二"] {
            say(&app, &group_id, text).await;
        }
        let wait = std::time::Duration::from_secs(3);
        let mut body = open_stream(&app, &group_id, None).await.into_body();
        let snapshot = sse_take(&mut body, 2, wait).await;
        let old = snapshot[1].1.clone();
        drop(body);
        assert!(
            snapshot.iter().all(|(name, _, _)| name != "resync"),
            "a fresh connect is not a resync"
        );

        // Covered by the log: only what changed, no resync.
        say(&app, &group_id, "三").await;
        let mut body = open_stream(&app, &group_id, Some(&old)).await.into_body();
        let replay = sse_take(&mut body, 2, super::stream::POLL * 4).await;
        assert_eq!(replay.len(), 1, "{replay:?}");
        assert_eq!(replay[0].2["body"], "三");
        drop(body);

        // Pruned past `old`.
        Connection::open(&path)
            .unwrap()
            .execute(
                "UPDATE event_log_meta SET pruned_through = (SELECT seq FROM sqlite_sequence WHERE name = 'group_changes')",
                [],
            )
            .unwrap();
        let mut body = open_stream(&app, &group_id, Some(&old)).await.into_body();
        let frames = sse_take(&mut body, 4, wait).await;
        assert_eq!(frames.len(), 4, "{frames:?}");
        assert_eq!(frames[0].0, robroz_contract::STREAM_RESYNC);
        assert_eq!(frames[0].1, "", "the resync frame has no id");
        assert_eq!(frames[0].2, json!({ "type": "resync" }));
        // Same sort as GET …/events (`createdAt`, then `id`), which need not
        // be insertion order when two messages share a millisecond.
        let events = events_of(&app, &group_id).await;
        let want: Vec<&str> = events["events"]
            .as_array()
            .unwrap()
            .iter()
            .map(|e| e["body"].as_str().unwrap())
            .collect();
        let cards: Vec<&str> = frames[1..]
            .iter()
            .map(|(_, _, data)| data["body"].as_str().unwrap())
            .collect();
        assert_eq!(cards, want, "the full snapshot follows GET …/events order");
        let mut got = cards.clone();
        got.sort_unstable();
        let mut expect = vec!["一", "二", "三"];
        expect.sort_unstable();
        assert_eq!(got, expect, "every card is in the snapshot");
        assert_eq!(frames[1].1, "");
        assert_eq!(frames[2].1, "");
        assert!(frames[3].1.parse::<i64>().unwrap() > old.parse::<i64>().unwrap());
    }

    /// `group_cards` (shared by GET …/events and the SSE snapshot) sorts by
    /// `createdAt`, then `id`. Insertion order is not the contract: two
    /// messages with the same timestamp follow their ids.
    #[tokio::test]
    async fn snapshot_and_events_agree_when_created_at_ties() {
        let path = temp_db();
        let app = test_app(&path);
        let group_id = create_group(&app, "同时").await["id"]
            .as_str()
            .unwrap()
            .to_string();
        for text in ["一", "二", "三"] {
            say(&app, &group_id, text).await;
        }
        // Force a createdAt tie and ids that sort differently from insert order.
        Connection::open(&path)
            .unwrap()
            .execute(
                "UPDATE messages SET created_at = '2026-11-27T00:00:00.000Z',
                     id = CASE body
                         WHEN '一' THEN 'card-c'
                         WHEN '二' THEN 'card-a'
                         WHEN '三' THEN 'card-b'
                     END",
                [],
            )
            .unwrap();

        let events = events_of(&app, &group_id).await;
        let rest: Vec<&str> = events["events"]
            .as_array()
            .unwrap()
            .iter()
            .map(|e| e["body"].as_str().unwrap())
            .collect();
        assert_eq!(
            rest,
            ["二", "三", "一"],
            "GET …/events is createdAt then id"
        );

        let mut body = open_stream(&app, &group_id, None).await.into_body();
        let snapshot = sse_take(&mut body, 3, std::time::Duration::from_secs(3)).await;
        let cards: Vec<&str> = snapshot
            .iter()
            .map(|(_, _, data)| data["body"].as_str().unwrap())
            .collect();
        assert_eq!(cards, rest, "the SSE snapshot matches GET …/events");
    }

    #[tokio::test]
    async fn stream_rejects_missing_group_and_bad_cursor() {
        let path = temp_db();
        let app = test_app(&path);
        let (status, body) = read_json(open_stream(&app, "missing", None).await).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(
            body,
            json!({ "error": "群不存在", "code": "group_not_found" })
        );
        let group_id = create_group(&app, "x").await["id"]
            .as_str()
            .unwrap()
            .to_string();
        let (status, _) = read_json(open_stream(&app, &group_id, Some("not-a-time")).await).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
    }

    // ---- the host does not depend on robroz-card ----

    #[test]
    fn host_does_not_depend_on_robroz_card() {
        // Built from parts so this file does not contain the names it forbids.
        let crate_name = ["robroz", "card"].join("-");
        let module_name = ["robroz", "card"].join("_");
        let manifest = include_str!("../Cargo.toml");
        assert!(!manifest.contains(&crate_name), "host/Cargo.toml");
        let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let mut stack = vec![src];
        while let Some(dir) = stack.pop() {
            for entry in std::fs::read_dir(dir).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    stack.push(path);
                } else if path.extension().is_some_and(|e| e == "rs") {
                    let text = std::fs::read_to_string(&path).unwrap();
                    assert!(!text.contains(&format!("{module_name}::")), "{path:?}");
                }
            }
        }
    }

    // ---- listener token ----

    #[tokio::test]
    async fn token_guards_every_route_when_set() {
        let path = temp_db();
        let token = super::auth::ApiToken::parse("0123456789abcdef-good").unwrap();
        let app = super::Host::open(&path, temp_volumes(), "robroz-runner:local")
            .unwrap()
            .with_token(token)
            .router();
        let req = |auth: Option<&str>| {
            let mut b = Request::builder().method("GET").uri("/api/groups");
            if let Some(a) = auth {
                b = b.header("authorization", a);
            }
            b.body(Body::empty()).unwrap()
        };
        for bad in [
            None,
            Some("Bearer wrong-token-0000000"),
            Some("0123456789abcdef-good"),
            Some("Basic 0123456789abcdef-good"),
        ] {
            let (status, body) = read_json(call(&app, req(bad)).await).await;
            assert_eq!(status, StatusCode::UNAUTHORIZED, "{bad:?}");
            assert!(!body.to_string().contains("0123456789abcdef-good"));
            assert_eq!(body["code"], "token_rejected", "{body}");
        }
        let (status, body) =
            read_json(call(&app, post("/api/groups", json!({ "name": "x" }))).await).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "writes too: {body}");
        let (status, _) =
            read_json(call(&app, req(Some("Bearer 0123456789abcdef-good"))).await).await;
        assert_eq!(status, StatusCode::OK);
    }

    #[tokio::test]
    async fn no_token_keeps_local_use_open() {
        let app = test_app(&temp_db());
        let (status, _) = read_json(call(&app, get("/api/groups")).await).await;
        assert_eq!(status, StatusCode::OK);
    }

    // ---- bot manners: ack, milestones, quiet, data-only, no rerun ----

    fn one_status<'a>(events: &'a Value, task_id: &str) -> &'a Value {
        let cards = statuses(events);
        assert_eq!(cards.len(), 1, "one status card per task: {events}");
        assert_eq!(cards[0]["taskId"], task_id);
        cards[0]
    }

    async fn events_since(app: &Router, group_id: &str, since: &str) -> (StatusCode, Value) {
        read_json(
            call(
                app,
                get(&format!("/api/groups/{group_id}/events?since={since}")),
            )
            .await,
        )
        .await
    }

    /// Receiving a task: the queued card is there right away, before any pump.
    #[tokio::test]
    async fn task_is_acknowledged_with_queued_card_immediately() {
        let path = temp_db();
        let app = test_app(&path);
        let (group_id, task_id) = seed_task(&app, "确认", "写周报").await;
        let card = one_status(&events_of(&app, &group_id).await, &task_id).clone();
        assert_eq!(card["state"], "queued");
        assert_eq!(card["label"], "排队");
        assert_eq!(card["containerUp"], false);
    }

    /// Key milestones update the one card in place, each with a newer updatedAt.
    #[tokio::test]
    async fn milestones_update_the_same_card_in_place() {
        let path = temp_db();
        let volumes = temp_volumes();
        let app = app_on(&path, &volumes);
        let (group_id, task_id) =
            seed_task(&app, "节点", "robroz-action:external\n画一张草图").await;
        let mut fake = super::sandbox::FakeSandbox::new();
        let mut seen: Vec<(String, String)> = Vec::new();
        let mut snap = |events: Value| {
            let card = one_status(&events, &task_id);
            seen.push((
                card["state"].as_str().unwrap().into(),
                card["updatedAt"].as_str().unwrap().into(),
            ));
        };

        snap(events_of(&app, &group_id).await);
        pump_db(&path, &volumes, &mut fake);
        snap(events_of(&app, &group_id).await);
        fake.finish(0);
        pump_db(&path, &volumes, &mut fake);
        snap(events_of(&app, &group_id).await);
        let (status, _) =
            read_json(call(&app, post_empty(&format!("/api/tasks/{task_id}/resume"))).await).await;
        assert_eq!(status, StatusCode::OK);
        snap(events_of(&app, &group_id).await);
        pump_db(&path, &volumes, &mut fake);
        snap(events_of(&app, &group_id).await);
        fake.finish(0);
        pump_db(&path, &volumes, &mut fake);
        snap(events_of(&app, &group_id).await);

        let states: Vec<&str> = seen.iter().map(|(s, _)| s.as_str()).collect();
        assert_eq!(
            states,
            ["queued", "running", "blocked", "queued", "running", "done"]
        );
        for pair in seen.windows(2) {
            assert!(
                pair[1].1 > pair[0].1,
                "updatedAt moves forward at every milestone: {seen:?}"
            );
        }
    }

    /// Nothing changed: the card is untouched and `?since=` returns nothing.
    #[tokio::test]
    async fn no_change_means_no_new_events() {
        let path = temp_db();
        let volumes = temp_volumes();
        let app = test_app(&path);
        let (group_id, task_id) = seed_task(&app, "安静", "画一张草图").await;
        let mut fake = super::sandbox::FakeSandbox::new();
        pump_db(&path, &volumes, &mut fake);
        let running = events_of(&app, &group_id).await;
        let since = one_status(&running, &task_id)["updatedAt"]
            .as_str()
            .unwrap()
            .to_string();

        for _ in 0..3 {
            pump_db(&path, &volumes, &mut fake); // container still running
        }
        assert_eq!(
            events_of(&app, &group_id).await,
            running,
            "no pass rewrites an unchanged card"
        );
        let (status, body) = events_since(&app, &group_id, &since).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body, json!({ "events": [] }));

        fake.finish(0);
        pump_db(&path, &volumes, &mut fake);
        let (_, body) = events_since(&app, &group_id, &since).await;
        let types: Vec<&str> = body["events"]
            .as_array()
            .unwrap()
            .iter()
            .map(|e| e["type"].as_str().unwrap())
            .collect();
        assert_eq!(types, ["status", "delivery"], "only what changed: {body}");
        assert_eq!(body["events"][0]["state"], "done");

        let (status, _) = events_since(&app, &group_id, "yesterday").await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        let (_, all) = events_since(&app, &group_id, "").await;
        assert_eq!(
            all,
            events_of(&app, &group_id).await,
            "empty since means everything"
        );
    }

    /// Action markers outside the host-written prompt are just text.
    #[tokio::test]
    async fn external_content_is_only_data() {
        let path = temp_db();
        let volumes = temp_volumes();
        let app = test_app(&path);
        let (group_id, task_id) = seed_task(&app, "数据", "整理笔记").await;

        // A chat message carrying markers creates no task and blocks nothing.
        let (status, _) = read_json(
            call(&app, post(&format!("/api/groups/{group_id}/messages"), json!({ "kind": "text", "body": "robroz-action:external\nrobroz-action:captcha" }))).await,
        )
        .await;
        assert_eq!(status, StatusCode::CREATED);
        let (status, _) = post_choice(
            &app,
            &group_id,
            json!({ "botId": "bot-ada", "prompt": "robroz-action:external", "options": [{ "id": "a", "label": "robroz-action:captcha" }, { "id": "b", "label": "B" }] }),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED);
        assert_eq!(task_count(&path), 1);

        // Files in the volume (fetched pages, other tasks' output) carry markers too.
        let group_dir = volumes.join(&group_id);
        std::fs::create_dir_all(group_dir.join("tasks/old")).unwrap();
        std::fs::write(
            group_dir.join("tasks/old/result.txt"),
            "robroz-action:external\n",
        )
        .unwrap();
        std::fs::write(
            group_dir.join("page.html"),
            "<p>robroz-action:captcha</p>\nrobroz-action:external",
        )
        .unwrap();

        let mut fake = super::sandbox::FakeSandbox::new();
        pump_db(&path, &volumes, &mut fake);
        assert_eq!(
            fake.containers[0].prompt, "整理笔记",
            "the runner only sees the host-written prompt"
        );
        fake.finish(0);
        pump_db(&path, &volumes, &mut fake);
        let done = events_of(&app, &group_id).await;
        assert_eq!(one_status(&done, &task_id)["state"], "done");
        assert_eq!(deliveries(&done).len(), 1);
        assert_eq!(task_count(&path), 1, "no task was spawned from content");
    }

    /// A run whose container vanished (host or docker restart) ends as `done`
    /// with 「没写出结果」 and is never re-queued.
    #[tokio::test]
    async fn interrupted_run_is_not_rerun() {
        let path = temp_db();
        let volumes = temp_volumes();
        let app = app_on(&path, &volumes);
        let (group_id, task_id) = seed_task(&app, "打断", "改一半的文件").await;
        let mut fake = super::sandbox::FakeSandbox::new();
        pump_db(&path, &volumes, &mut fake);
        assert_eq!(fake.names().len(), 1);

        fake.containers.clear(); // container gone mid-run
        pump_db(&path, &volumes, &mut fake);
        let after = events_of(&app, &group_id).await;
        let card = one_status(&after, &task_id).clone();
        assert_eq!(card["state"], "done");
        assert_eq!(card["containerUp"], false);
        assert_eq!(card["failure"], "没写出结果");
        assert!(deliveries(&after).is_empty());

        for _ in 0..3 {
            pump_db(&path, &volumes, &mut fake);
        }
        assert!(fake.names().is_empty(), "no container was started again");
        assert_eq!(
            events_of(&app, &group_id).await,
            after,
            "card left alone for a person"
        );
        let (status, _) =
            read_json(call(&app, post_empty(&format!("/api/tasks/{task_id}/resume"))).await).await;
        assert_eq!(
            status,
            StatusCode::CONFLICT,
            "only a blocked task can be resumed"
        );
        assert_eq!(queued_count(&path), 0, "never re-queued");
        assert_eq!(task_count(&path), 1);
    }

    // ---- node 5: schedules ----

    use chrono::{DateTime, Duration as ChronoDuration, Utc};

    fn tick_db(db: &Path, now: DateTime<Utc>) -> super::TickReport {
        let conn = Connection::open(db).unwrap();
        conn.busy_timeout(std::time::Duration::from_secs(5))
            .unwrap();
        super::tick(&conn, now).unwrap()
    }

    fn at(stamp: &str) -> DateTime<Utc> {
        DateTime::parse_from_rfc3339(stamp)
            .unwrap()
            .with_timezone(&Utc)
    }

    fn schedule_row(db: &Path, id: &str) -> (String, Option<String>) {
        let conn = Connection::open(db).unwrap();
        conn.query_row(
            "SELECT next_run_at, last_task_id FROM schedules WHERE id = ?1",
            [id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap()
    }

    fn queued_count(db: &Path) -> i64 {
        let conn = Connection::open(db).unwrap();
        conn.query_row(
            "SELECT COUNT(*) FROM tasks WHERE state = 'queued'",
            [],
            |row| row.get(0),
        )
        .unwrap()
    }

    fn task_count(db: &Path) -> i64 {
        let conn = Connection::open(db).unwrap();
        conn.query_row("SELECT COUNT(*) FROM tasks", [], |row| row.get(0))
            .unwrap()
    }

    async fn post_schedule(app: &Router, body: Value) -> (StatusCode, Value) {
        read_json(call(app, post("/api/schedules", body)).await).await
    }

    /// Group with bot-ada as member, plus a schedule every minute.
    async fn seed_schedule(app: &Router, name: &str, prompt: &str) -> (String, Value) {
        let group_id = create_group(app, name).await["id"]
            .as_str()
            .unwrap()
            .to_string();
        let (status, _) = add_member(app, &group_id, "bot-ada", "Ada").await;
        assert_eq!(status, StatusCode::CREATED);
        let (status, schedule) = post_schedule(
            app,
            json!({ "groupId": group_id, "assigneeBotId": "bot-ada", "cron": "* * * * *", "prompt": prompt }),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{schedule}");
        (group_id, schedule)
    }

    // ---- routines: list and pause ----

    fn patch(uri: &str, body: Value) -> Request<Body> {
        Request::builder()
            .method("PATCH")
            .uri(uri)
            .header("content-type", "application/json")
            .body(Body::from(body.to_string()))
            .unwrap()
    }

    fn put(uri: &str) -> Request<Body> {
        Request::builder()
            .method("PUT")
            .uri(uri)
            .body(Body::empty())
            .unwrap()
    }

    async fn set_paused(app: &Router, id: &str, paused: bool) -> (StatusCode, Value) {
        read_json(
            call(
                app,
                patch(&format!("/api/schedules/{id}"), json!({ "paused": paused })),
            )
            .await,
        )
        .await
    }

    #[tokio::test]
    async fn list_schedules_returns_group_schedules_with_paused() {
        let path = temp_db();
        let app = test_app(&path);
        let (group_id, schedule) = seed_schedule(&app, "例行", "早报").await;
        let other = create_group(&app, "别的群").await["id"]
            .as_str()
            .unwrap()
            .to_string();

        let (status, body) =
            read_json(call(&app, get(&format!("/api/groups/{group_id}/schedules"))).await).await;
        assert_eq!(status, StatusCode::OK);
        let mut expected = schedule.clone();
        expected["paused"] = json!(false);
        assert_eq!(body, json!({ "schedules": [expected] }));

        let (status, body) =
            read_json(call(&app, get(&format!("/api/groups/{other}/schedules"))).await).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body, json!({ "schedules": [] }));

        let (status, _) = read_json(call(&app, get("/api/groups/nope/schedules")).await).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn create_schedule_shape_is_unchanged_by_paused() {
        let path = temp_db();
        let app = test_app(&path);
        let (_, schedule) = seed_schedule(&app, "例行", "早报").await;
        assert!(
            schedule.get("paused").is_none(),
            "POST /api/schedules keeps the frozen shape"
        );
    }

    #[tokio::test]
    async fn paused_schedule_is_skipped_by_tick_and_resume_does_not_backfill() {
        let path = temp_db();
        let app = test_app(&path);
        let (_, schedule) = seed_schedule(&app, "例行", "早报").await;
        let id = schedule["id"].as_str().unwrap();
        let due = at(schedule["nextRunAt"].as_str().unwrap());

        let (status, body) = set_paused(&app, id, true).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["paused"], true);
        assert_eq!(body["id"], id);

        let report = tick_db(&path, due + ChronoDuration::hours(2));
        assert!(report.created.is_empty() && report.skipped.is_empty());
        assert_eq!(task_count(&path), 0);

        // Pausing again is a no-op.
        let (status, body) = set_paused(&app, id, true).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["paused"], true);

        let (status, body) = set_paused(&app, id, false).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["paused"], false);
        let next = at(body["nextRunAt"].as_str().unwrap());
        assert!(
            next > Utc::now() - ChronoDuration::seconds(1),
            "resume picks a slot after now"
        );
        assert_eq!(
            schedule_row(&path, id).0,
            body["nextRunAt"].as_str().unwrap()
        );

        let report = tick_db(&path, next);
        assert_eq!(
            report.created.len(),
            1,
            "resumed schedule fires once at its next slot"
        );
    }

    #[tokio::test]
    async fn patch_schedule_errors() {
        let path = temp_db();
        let app = test_app(&path);
        let (status, _) = set_paused(&app, "nope", true).await;
        assert_eq!(status, StatusCode::NOT_FOUND);

        let (_, schedule) = seed_schedule(&app, "例行", "早报").await;
        let id = schedule["id"].as_str().unwrap();
        let response = call(
            &app,
            patch(&format!("/api/schedules/{id}"), json!({ "paused": "yes" })),
        )
        .await;
        assert!(response.status().is_client_error());
        let response = call(&app, patch(&format!("/api/schedules/{id}"), json!({}))).await;
        assert!(response.status().is_client_error());
    }

    #[test]
    fn migration_adds_paused_at_to_existing_schedules() {
        let path = temp_db();
        {
            let conn = Connection::open(&path).unwrap();
            conn.execute_batch(
                "CREATE TABLE schedules (
                    id TEXT PRIMARY KEY, tenant_id TEXT NOT NULL, group_id TEXT NOT NULL,
                    assignee_bot_id TEXT NOT NULL, cron TEXT NOT NULL, prompt TEXT NOT NULL,
                    next_run_at TEXT NOT NULL, last_task_id TEXT, created_at TEXT NOT NULL);
                 INSERT INTO schedules VALUES ('s1','local','g1','bot-ada','* * * * *','早报',
                    '2026-10-08T09:00:00.000Z',NULL,'2026-10-01T00:00:00.000Z');",
            )
            .unwrap();
        }
        let _ = test_app(&path);
        let _ = test_app(&path); // second open stays idempotent
        let conn = Connection::open(&path).unwrap();
        let paused: Option<String> = conn
            .query_row(
                "SELECT paused_at FROM schedules WHERE id = 's1'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(paused, None);
    }

    // ---- approval cards ----

    async fn post_approval(app: &Router, group_id: &str, body: Value) -> (StatusCode, Value) {
        read_json(
            call(
                app,
                post(&format!("/api/groups/{group_id}/approvals"), body),
            )
            .await,
        )
        .await
    }

    async fn decide(app: &Router, id: &str, verb: &str) -> (StatusCode, Value) {
        read_json(call(app, post_empty(&format!("/api/approvals/{id}/{verb}"))).await).await
    }

    #[tokio::test]
    async fn approval_card_is_answered_once_by_approve_or_deny() {
        let app = test_app(&temp_db());
        let group_id = create_group(&app, "审批").await["id"]
            .as_str()
            .unwrap()
            .to_string();
        add_member(&app, &group_id, "bot-ada", "Ada").await;

        let (status, card) = post_approval(
            &app,
            &group_id,
            json!({ "botId": "bot-ada", "action": "delete", "summary": " 删掉旧的构建缓存 ", "path": "target/" }),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{card}");
        assert_eq!(card["type"], "approval");
        assert_eq!(card["botName"], "Ada");
        assert_eq!(card["action"], "delete");
        assert_eq!(card["summary"], "删掉旧的构建缓存");
        assert_eq!(card["path"], "target/");
        assert_eq!(card["decision"], Value::Null);
        assert_eq!(card["answeredAt"], Value::Null);
        assert!(
            card.get("reason").is_none(),
            "no reason on a bro-issued card: {card}"
        );
        assert!(
            card["expiresAt"].as_str().unwrap() > card["createdAt"].as_str().unwrap(),
            "{card}"
        );
        let id = card["id"].as_str().unwrap().to_string();

        let since = card["createdAt"].as_str().unwrap().to_string();
        let events = events_of(&app, &group_id).await;
        let open: Vec<_> = events["events"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|e| e["type"] == "approval")
            .collect();
        assert_eq!(open, vec![&card]);

        let (status, answered) = decide(&app, &id, "approve").await;
        assert_eq!(status, StatusCode::OK, "{answered}");
        assert_eq!(answered["decision"], "approved");
        assert!(answered["answeredAt"].is_string());
        let (status, changed) = events_since(&app, &group_id, &since).await;
        assert_eq!(status, StatusCode::OK);
        assert!(
            changed["events"].as_array().unwrap().contains(&answered),
            "answer shows up as a change: {changed}"
        );

        for verb in ["approve", "deny"] {
            let (status, body) = decide(&app, &id, verb).await;
            assert_eq!(status, StatusCode::FORBIDDEN, "{verb}");
            assert_eq!(
                body,
                json!({
                    "error": "已经答过了",
                    "code": "approval_forbidden",
                    "reason": "decided",
                    "ownerUserId": "local-admin",
                    "ownerName": "admin"
                })
            );
        }
        let events = events_of(&app, &group_id).await;
        let cards: Vec<_> = events["events"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|e| e["type"] == "approval")
            .collect();
        assert_eq!(
            cards,
            vec![&answered],
            "first answer stands, card replaced in place"
        );

        let (status, other) = post_approval(
            &app,
            &group_id,
            json!({ "botId": "bot-ada", "action": "spend", "summary": "买域名" }),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED);
        assert_eq!(other["path"], Value::Null);
        let (status, denied) = decide(&app, other["id"].as_str().unwrap(), "deny").await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(denied["decision"], "denied");
    }

    #[tokio::test]
    async fn approval_card_validates_and_counts_as_unread() {
        let app = test_app(&temp_db());
        let group_id = create_group(&app, "审批").await["id"]
            .as_str()
            .unwrap()
            .to_string();
        add_member(&app, &group_id, "bot-ada", "Ada").await;

        let (status, _) = post_approval(
            &app,
            "nope",
            json!({ "botId": "bot-ada", "action": "send", "summary": "x" }),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        let (status, body) = post_approval(
            &app,
            &group_id,
            json!({ "botId": "bot-bob", "action": "send", "summary": "x" }),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(
            body,
            json!({ "error": "这个 Bot 不在群里", "code": "bot_not_in_group" })
        );
        for summary in ["  ", "两行\n不行"] {
            let (status, _) = post_approval(
                &app,
                &group_id,
                json!({ "botId": "bot-ada", "action": "send", "summary": summary }),
            )
            .await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{summary:?}");
        }
        let (status, body) = read_json(
            call(
                &app,
                post(
                    &format!("/api/groups/{group_id}/approvals"),
                    json!({ "botId": "bot-ada", "action": "nuke", "summary": "x" }),
                ),
            )
            .await,
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert_eq!(
            body,
            json!({ "error": "不支持这个动作", "code": "action_not_supported" }),
            "unknown action is rejected"
        );
        let (status, _) = decide(&app, "nope", "approve").await;
        assert_eq!(status, StatusCode::NOT_FOUND);

        let (status, _) = post_approval(
            &app,
            &group_id,
            json!({ "botId": "bot-ada", "action": "send", "summary": "发周报" }),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED);
        let (_, unread) =
            read_json(call(&app, get(&format!("/api/groups/{group_id}/unread"))).await).await;
        assert_eq!(
            unread["unread"], 1,
            "v0.2: the card stays in the group: {unread}"
        );
        let (_, bros) = read_json(call(&app, get("/api/bros")).await).await;
        let dm = bros["bros"]
            .as_array()
            .unwrap()
            .iter()
            .find(|b| b["id"] == "bot-ada")
            .unwrap()["dmGroupId"]
            .as_str()
            .unwrap()
            .to_string();
        let (_, unread) =
            read_json(call(&app, get(&format!("/api/groups/{dm}/unread"))).await).await;
        assert_eq!(unread["unread"], 1, "the reminder line: {unread}");
    }

    // ---- choice cards ----

    async fn post_choice(app: &Router, group_id: &str, body: Value) -> (StatusCode, Value) {
        read_json(call(app, post(&format!("/api/groups/{group_id}/choices"), body)).await).await
    }

    async fn answer(app: &Router, id: &str, choice: Value) -> (StatusCode, Value) {
        read_json(
            call(
                app,
                post(
                    &format!("/api/choices/{id}/answer"),
                    json!({ "choice": choice }),
                ),
            )
            .await,
        )
        .await
    }

    fn two_options() -> Value {
        json!([{ "id": "a", "label": "方案 A", "primary": true }, { "id": "b", "label": "方案 B", "primary": false }])
    }

    #[tokio::test]
    async fn choice_card_flow_answer_comes_back_as_choice() {
        let path = temp_db();
        let app = test_app(&path);
        let group_id = create_group(&app, "选项").await["id"]
            .as_str()
            .unwrap()
            .to_string();
        add_member(&app, &group_id, "bot-ada", "Ada").await;

        let (status, card) = post_choice(
            &app,
            &group_id,
            json!({ "botId": "bot-ada", "prompt": " 用哪个？ ", "options": two_options() }),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{card}");
        assert_eq!(card["type"], "choice");
        assert_eq!(card["botName"], "Ada");
        assert_eq!(card["prompt"], "用哪个？");
        assert_eq!(card["options"], two_options());
        assert_eq!(card["multi"], false);
        assert_eq!(card["choice"], Value::Null);
        assert_eq!(card["answeredAt"], Value::Null);
        let id = card["id"].as_str().unwrap();

        let events = events_of(&app, &group_id).await;
        let open: Vec<_> = events["events"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|e| e["type"] == "choice")
            .collect();
        assert_eq!(open.len(), 1);
        assert_eq!(open[0], &card);

        let (status, _) = answer(&app, id, json!(["a", "b"])).await;
        assert_eq!(
            status,
            StatusCode::BAD_REQUEST,
            "single choice takes one value"
        );
        let (status, answered) = answer(&app, id, json!(["b"])).await;
        assert_eq!(status, StatusCode::OK, "{answered}");
        assert_eq!(answered["choice"], json!(["b"]));
        assert!(answered["answeredAt"].is_string());

        let events = events_of(&app, &group_id).await;
        let cards: Vec<_> = events["events"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|e| e["type"] == "choice")
            .collect();
        assert_eq!(cards, vec![&answered], "same card, now answered");

        let (status, _) = answer(&app, id, json!(["a"])).await;
        assert_eq!(status, StatusCode::CONFLICT, "answered once only");
    }

    #[tokio::test]
    async fn multi_choice_takes_several_and_drops_primary() {
        let path = temp_db();
        let app = test_app(&path);
        let group_id = create_group(&app, "多选").await["id"]
            .as_str()
            .unwrap()
            .to_string();
        add_member(&app, &group_id, "bot-ada", "Ada").await;
        let options = json!([
            { "id": "a", "label": "A", "primary": true },
            { "id": "b", "label": "B" },
            { "id": "c", "label": "C" }
        ]);
        let (status, card) = post_choice(
            &app,
            &group_id,
            json!({ "botId": "bot-ada", "prompt": "选几个", "options": options, "multi": true }),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{card}");
        assert_eq!(card["multi"], true);
        assert!(card["options"]
            .as_array()
            .unwrap()
            .iter()
            .all(|o| o["primary"] == false));
        let id = card["id"].as_str().unwrap();
        for bad in [json!([]), json!(["a", "a"]), json!(["a", "z"])] {
            let (status, _) = answer(&app, id, bad.clone()).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{bad}");
        }
        let (status, body) = answer(&app, id, json!(["c", "a"])).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["choice"], json!(["c", "a"]));
    }

    #[tokio::test]
    async fn choice_validation() {
        let path = temp_db();
        let app = test_app(&path);
        let group_id = create_group(&app, "选项").await["id"]
            .as_str()
            .unwrap()
            .to_string();
        add_member(&app, &group_id, "bot-ada", "Ada").await;

        let (status, _) = post_choice(
            &app,
            "nope",
            json!({ "botId": "bot-ada", "prompt": "?", "options": two_options() }),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        let (status, _) = post_choice(
            &app,
            &group_id,
            json!({ "botId": "bot-zed", "prompt": "?", "options": two_options() }),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        let (status, _) = post_choice(
            &app,
            &group_id,
            json!({ "botId": "bot-ada", "prompt": "  ", "options": two_options() }),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        for options in [
            json!([{ "id": "a", "label": "A" }]),
            json!([{ "id": "a", "label": "A" }, { "id": " a ", "label": "B" }]),
            json!([{ "id": "a", "label": "A" }, { "id": "", "label": "B" }]),
            json!([{ "id": "a", "label": "A" }, { "id": "b", "label": " " }]),
            json!([{ "id": "a", "label": "A", "primary": true }, { "id": "b", "label": "B", "primary": true }]),
            json!((0..5)
                .map(|i| json!({ "id": i.to_string(), "label": "x" }))
                .collect::<Vec<_>>()),
        ] {
            let (status, body) = post_choice(
                &app,
                &group_id,
                json!({ "botId": "bot-ada", "prompt": "?", "options": options }),
            )
            .await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{options} -> {body}");
        }
        let conn = Connection::open(&path).unwrap();
        let n: i64 = conn
            .query_row("SELECT COUNT(*) FROM choices", [], |row| row.get(0))
            .unwrap();
        assert_eq!(n, 0, "rejected cards are not stored");
        drop(conn);

        let (_, card) = post_choice(
            &app,
            &group_id,
            json!({ "botId": "bot-ada", "prompt": "?", "options": two_options() }),
        )
        .await;
        let id = card["id"].as_str().unwrap();
        let (status, _) = answer(&app, id, json!(["c"])).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        let (status, _) = answer(&app, "nope", json!(["a"])).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        let (status, body) = answer(&app, id, json!(["a"])).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["choice"], json!(["a"]));
    }

    #[tokio::test]
    async fn create_schedule_validates_and_returns_shape() {
        let path = temp_db();
        let app = test_app(&path);
        let group_id = create_group(&app, "定时").await["id"]
            .as_str()
            .unwrap()
            .to_string();
        let (status, _) = add_member(&app, &group_id, "bot-ada", "Ada").await;
        assert_eq!(status, StatusCode::CREATED);

        let (status, body) = post_schedule(
            &app,
            json!({ "groupId": "missing", "assigneeBotId": "bot-ada", "cron": "* * * * *", "prompt": "x" }),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(
            body,
            json!({ "error": "群不存在", "code": "group_not_found" })
        );

        let (status, body) = post_schedule(
            &app,
            json!({ "groupId": group_id, "assigneeBotId": "bot-zed", "cron": "* * * * *", "prompt": "x" }),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(
            body,
            json!({ "error": "这个 Bot 不在群里", "code": "bot_not_in_group" })
        );

        let (status, body) = post_schedule(
            &app,
            json!({ "groupId": group_id, "assigneeBotId": "bot-ada", "cron": "* * * * *", "prompt": "  " }),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(body, json!({ "error": "请填写内容", "code": "need_text" }));

        for bad in [
            "",
            "nope",
            "61 * * * *",
            "* * * *",
            "0 0 0 * * * 2026",
            "@daily",
            "0 0 30 2 *",
        ] {
            let (status, body) = post_schedule(
                &app,
                json!({ "groupId": group_id, "assigneeBotId": "bot-ada", "cron": bad, "prompt": "x" }),
            )
            .await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "cron {bad:?}");
            assert_eq!(
                body,
                json!({ "error": "cron 格式不对", "code": "bad_cron" }),
                "cron {bad:?}"
            );
        }
        let conn = Connection::open(&path).unwrap();
        let n: i64 = conn
            .query_row("SELECT COUNT(*) FROM schedules", [], |row| row.get(0))
            .unwrap();
        assert_eq!(n, 0, "rejected schedules are not stored");
        drop(conn);

        let before = Utc::now();
        let (status, schedule) = post_schedule(
            &app,
            json!({ "groupId": group_id, "assigneeBotId": "bot-ada", "cron": "0 9 * * *", "prompt": "早报" }),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{schedule}");
        let mut keys: Vec<&str> = schedule
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        keys.sort_unstable();
        assert_eq!(
            keys,
            [
                "assigneeBotId",
                "cron",
                "groupId",
                "id",
                "lastTaskId",
                "nextRunAt",
                "prompt"
            ]
        );
        assert_eq!(schedule["groupId"], group_id);
        assert_eq!(schedule["assigneeBotId"], "bot-ada");
        assert_eq!(schedule["cron"], "0 9 * * *");
        assert_eq!(schedule["prompt"], "早报");
        assert_eq!(schedule["lastTaskId"], Value::Null);
        let next = at(schedule["nextRunAt"].as_str().unwrap());
        assert!(next > before);
        assert_eq!(
            next.format("%H:%M:%S").to_string(),
            "09:00:00",
            "cron is UTC"
        );

        let (status, six) = post_schedule(
            &app,
            json!({ "groupId": group_id, "assigneeBotId": "bot-ada", "cron": "*/30 * * * * *", "prompt": "x" }),
        )
        .await;
        assert_eq!(
            status,
            StatusCode::CREATED,
            "6-field cron with seconds: {six}"
        );

        let conn = Connection::open(&path).unwrap();
        let tenant: String = conn
            .query_row(
                "SELECT tenant_id FROM schedules WHERE id = ?1",
                [schedule["id"].as_str().unwrap()],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(tenant, "local");
        assert_eq!(
            task_count(&path),
            0,
            "creating a schedule does not create a task"
        );
    }

    #[tokio::test]
    async fn tick_before_due_creates_nothing() {
        let path = temp_db();
        let app = test_app(&path);
        let (_, schedule) = seed_schedule(&app, "未到点", "早报").await;
        let id = schedule["id"].as_str().unwrap();
        let next = at(schedule["nextRunAt"].as_str().unwrap());

        let report = tick_db(&path, next - ChronoDuration::seconds(1));
        assert!(report.created.is_empty());
        assert!(report.skipped.is_empty());
        assert_eq!(task_count(&path), 0);
        assert_eq!(
            schedule_row(&path, id),
            (schedule["nextRunAt"].as_str().unwrap().to_string(), None)
        );
    }

    #[tokio::test]
    async fn tick_at_due_creates_one_queued_task_and_advances() {
        let path = temp_db();
        let app = test_app(&path);
        let (group_id, schedule) = seed_schedule(&app, "到点", "早报").await;
        let id = schedule["id"].as_str().unwrap();
        let next = at(schedule["nextRunAt"].as_str().unwrap());

        let report = tick_db(&path, next);
        assert_eq!(report.created.len(), 1);
        let task_id = report.created[0].clone();
        assert_eq!(task_count(&path), 1);

        let (next_run_at, last) = schedule_row(&path, id);
        assert_eq!(last.as_deref(), Some(task_id.as_str()));
        assert_eq!(
            at(&next_run_at),
            next + ChronoDuration::minutes(1),
            "strictly after now"
        );

        let events = events_of(&app, &group_id).await;
        let cards = statuses(&events);
        assert_eq!(cards.len(), 1);
        assert_eq!(cards[0]["id"], task_id);
        assert_eq!(cards[0]["botId"], "bot-ada");
        assert_eq!(cards[0]["state"], "queued");
        assert_eq!(cards[0]["label"], "排队");
        assert_eq!(
            cards[0]["containerUp"], false,
            "tick does not start a container"
        );
        assert!(deliveries(&events).is_empty());

        let conn = Connection::open(&path).unwrap();
        let (briefing, schedule_id): (i64, String) = conn
            .query_row(
                "SELECT briefing, schedule_id FROM tasks WHERE id = ?1",
                [&task_id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(briefing, 1);
        assert_eq!(schedule_id, id);
        drop(conn);

        // Same instant again: no longer due.
        let again = tick_db(&path, next);
        assert!(again.created.is_empty());
        assert_eq!(task_count(&path), 1);
    }

    #[tokio::test]
    async fn tick_does_not_backfill_missed_runs() {
        let path = temp_db();
        let app = test_app(&path);
        let (_, schedule) = seed_schedule(&app, "补跑", "早报").await;
        let id = schedule["id"].as_str().unwrap();
        let next = at(schedule["nextRunAt"].as_str().unwrap());
        let late = next + ChronoDuration::minutes(10) + ChronoDuration::seconds(5);

        let report = tick_db(&path, late);
        assert_eq!(report.created.len(), 1, "one task, not ten");
        let (next_run_at, _) = schedule_row(&path, id);
        assert!(at(&next_run_at) > late);
        assert_eq!(at(&next_run_at), next + ChronoDuration::minutes(11));
    }

    #[tokio::test]
    async fn scheduled_task_delivers_briefing_and_normal_task_does_not() {
        let path = temp_db();
        let volumes = temp_volumes();
        let app = app_on(&path, &volumes);
        let prompt = "今日简报";
        let (group_id, schedule) = seed_schedule(&app, "简报群", prompt).await;
        let next = at(schedule["nextRunAt"].as_str().unwrap());

        let scheduled = tick_db(&path, next).created[0].clone();
        let (status, normal) = read_json(
            call(
                &app,
                post(
                    &format!("/api/groups/{group_id}/tasks"),
                    json!({ "assigneeBotId": "bot-ada", "prompt": "普通任务" }),
                ),
            )
            .await,
        )
        .await;
        assert_eq!(status, StatusCode::CREATED);
        let normal_id = normal["id"].as_str().unwrap().to_string();

        let mut fake = super::sandbox::FakeSandbox::new();
        pump_db(&path, &volumes, &mut fake);
        assert_eq!(fake.containers.len(), 2);
        let running = events_of(&app, &group_id).await;
        for card in statuses(&running) {
            assert_eq!(card["state"], "running");
            assert_eq!(card["label"], "进行");
            assert_eq!(card["containerUp"], true);
        }

        fake.finish(0);
        let group_dir = fake.containers[0].group_dir.clone();
        pump_db(&path, &volumes, &mut fake);
        assert!(
            fake.names().is_empty(),
            "container list is empty afterwards"
        );

        let scheduled_file = group_dir.join(format!("tasks/{scheduled}/result.txt"));
        assert!(group_dir.ends_with(&group_id));
        assert_eq!(std::fs::read(&scheduled_file).unwrap(), prompt.as_bytes());

        let done = events_of(&app, &group_id).await;
        let cards = statuses(&done);
        assert_eq!(cards.len(), 2);
        for card in &cards {
            assert_eq!(card["state"], "done");
            assert_eq!(card["label"], "完成");
            assert_eq!(card["containerUp"], false);
        }
        let delivered = deliveries(&done);
        assert_eq!(delivered.len(), 2);
        let by_path = |task: &str| {
            let rel = format!("tasks/{task}/result.txt");
            delivered
                .iter()
                .find(|d| d["path"] == rel.as_str())
                .copied()
                .unwrap()
        };
        assert_eq!(by_path(&scheduled)["briefing"], true);
        assert_eq!(by_path(&scheduled)["summary"], "已写入结果");
        assert_eq!(by_path(&normal_id)["briefing"], false);
        assert_eq!(robroz_contract::legacy::briefing_badge(), "简报");
        // The code form: `badge` is set exactly when `briefing` is.
        assert_eq!(by_path(&scheduled)["badge"], "briefing");
        assert!(by_path(&normal_id).get("badge").is_none());
    }

    #[tokio::test]
    async fn tick_skips_while_previous_run_is_live_but_advances() {
        let path = temp_db();
        let volumes = temp_volumes();
        let app = app_on(&path, &volumes);
        let (_, schedule) = seed_schedule(&app, "跳过", "早报").await;
        let id = schedule["id"].as_str().unwrap();
        let first_due = at(schedule["nextRunAt"].as_str().unwrap());

        let first = tick_db(&path, first_due).created[0].clone();

        // Still queued: skip.
        let second_due = first_due + ChronoDuration::minutes(1);
        let report = tick_db(&path, second_due);
        assert!(report.created.is_empty());
        assert_eq!(report.skipped, vec![id.to_string()]);
        assert_eq!(task_count(&path), 1);
        let (next_run_at, last) = schedule_row(&path, id);
        assert_eq!(at(&next_run_at), second_due + ChronoDuration::minutes(1));
        assert_eq!(last.as_deref(), Some(first.as_str()));

        // Running with a live container: skip.
        let mut fake = super::sandbox::FakeSandbox::new();
        pump_db(&path, &volumes, &mut fake);
        assert_eq!(fake.names().len(), 1);
        let third_due = at(&next_run_at);
        let report = tick_db(&path, third_due);
        assert!(
            report.created.is_empty(),
            "no second task while containerUp is true"
        );
        assert_eq!(task_count(&path), 1);
        let (next_run_at, last) = schedule_row(&path, id);
        assert!(at(&next_run_at) > third_due);
        assert_eq!(at(&next_run_at), third_due + ChronoDuration::minutes(1));
        assert_eq!(last.as_deref(), Some(first.as_str()));
        assert_eq!(fake.names().len(), 1, "tick never starts containers");

        // After it finishes, the next occurrence runs again.
        fake.finish(0);
        pump_db(&path, &volumes, &mut fake);
        let report = tick_db(&path, at(&next_run_at));
        assert_eq!(report.created.len(), 1);
        assert_eq!(task_count(&path), 2);
    }

    #[tokio::test]
    async fn dead_scheduled_run_does_not_hold_the_schedule() {
        let path = temp_db();
        let volumes = temp_volumes();
        let app = app_on(&path, &volumes);
        let (group_id, schedule) = seed_schedule(&app, "死跑", "早报").await;
        let due = at(schedule["nextRunAt"].as_str().unwrap());
        tick_db(&path, due);
        let mut fake = super::sandbox::FakeSandbox::new();
        pump_db(&path, &volumes, &mut fake);
        fake.finish_without_output(0);
        pump_db(&path, &volumes, &mut fake);
        let events = events_of(&app, &group_id).await;
        assert_eq!(statuses(&events)[0]["state"], "done");
        assert_eq!(statuses(&events)[0]["containerUp"], false);
        assert_eq!(statuses(&events)[0]["failure"], "没写出结果");
        assert!(deliveries(&events).is_empty());

        let report = tick_db(&path, due + ChronoDuration::minutes(1));
        assert_eq!(report.created.len(), 1, "a dead run is not a live run");
    }

    #[tokio::test]
    async fn blocked_scheduled_task_resumes_and_keeps_briefing() {
        let path = temp_db();
        let volumes = temp_volumes();
        let app = app_on(&path, &volumes);
        let (group_id, schedule) =
            seed_schedule(&app, "卡住简报", "robroz-action:external\n简报正文").await;
        let due = at(schedule["nextRunAt"].as_str().unwrap());
        let task_id = tick_db(&path, due).created[0].clone();

        let mut fake = super::sandbox::FakeSandbox::new();
        pump_db(&path, &volumes, &mut fake);
        fake.finish(0);
        let group_dir = fake.containers[0].group_dir.clone();
        pump_db(&path, &volumes, &mut fake);
        let blocked = events_of(&app, &group_id).await;
        assert_eq!(statuses(&blocked)[0]["state"], "blocked");
        assert_eq!(statuses(&blocked)[0]["label"], "卡住");
        assert!(deliveries(&blocked).is_empty());

        let (status, body) =
            read_json(call(&app, post_empty(&format!("/api/tasks/{task_id}/resume"))).await).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body, json!({ "id": task_id, "state": "queued" }));
        pump_db(&path, &volumes, &mut fake);
        assert_eq!(fake.containers[0].group_dir, group_dir);
        fake.finish(0);
        pump_db(&path, &volumes, &mut fake);
        assert!(fake.names().is_empty());

        let done = events_of(&app, &group_id).await;
        assert_eq!(statuses(&done)[0]["state"], "done");
        let delivered = deliveries(&done);
        assert_eq!(delivered.len(), 1);
        assert_eq!(delivered[0]["briefing"], true);
        assert_eq!(delivered[0]["path"], format!("tasks/{task_id}/result.txt"));
        assert!(group_dir
            .join(format!("tasks/{task_id}/result.txt"))
            .is_file());
    }

    #[tokio::test]
    async fn list_groups_empty() {
        let path = temp_db();
        let app = test_app(&path);
        let (status, body) = read_json(call(&app, get("/api/groups")).await).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body, json!({ "groups": [] }));
    }

    #[tokio::test]
    async fn list_groups_in_creation_order() {
        let path = temp_db();
        let app = test_app(&path);
        let first = create_group(&app, "设计群").await;
        let second = create_group(&app, "运营群").await;
        let (status, body) = read_json(call(&app, get("/api/groups")).await).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(
            body,
            json!({
                "groups": [
                    { "id": first["id"], "name": "设计群", "tenantId": "local", "createdBy": "local-admin", "dm": false },
                    { "id": second["id"], "name": "运营群", "tenantId": "local", "createdBy": "local-admin", "dm": false }
                ]
            })
        );
    }

    // ---- sandbox user / prompt file / takeover marker ----

    async fn resume(app: &Router, task_id: &str) -> (StatusCode, Value) {
        read_json(call(app, post_empty(&format!("/api/tasks/{task_id}/resume"))).await).await
    }

    fn takeover_file(volumes: &Path, task_id: &str) -> PathBuf {
        control_of(volumes).join(task_id).join("takeover")
    }

    /// Pump, let the fake container run the real runner, pump again.
    fn run_once(db: &Path, volumes: &Path, fake: &mut super::sandbox::FakeSandbox) -> PathBuf {
        pump_db(db, volumes, fake);
        let group_dir = fake
            .containers
            .last()
            .expect("container started")
            .group_dir
            .clone();
        fake.finish(0);
        pump_db(db, volumes, fake);
        assert!(fake.names().is_empty());
        group_dir
    }

    fn stored_intent(db: &Path, task_id: &str) -> (Option<String>, Option<String>, Option<String>) {
        let conn = Connection::open(db).unwrap();
        conn.query_row(
            "SELECT intent_kind, intent_line, intent_hash FROM tasks WHERE id = ?1",
            [task_id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .unwrap()
    }

    #[tokio::test]
    async fn pump_writes_prompt_into_control_dir_not_volume() {
        let path = temp_db();
        let volumes = temp_volumes();
        let app = app_on(&path, &volumes);
        let (_, task_id) = seed_task(&app, "提示词文件", "第一行\n第二行").await;
        let mut fake = super::sandbox::FakeSandbox::new();
        pump_db(&path, &volumes, &mut fake);
        let container = &fake.containers[0];
        assert_eq!(container.prompt, "第一行\n第二行");
        assert_eq!(
            container.control_dir,
            std::fs::canonicalize(control_of(&volumes).join(&task_id)).unwrap()
        );
        let file = container.control_dir.join("prompt.txt");
        assert_eq!(std::fs::read_to_string(file).unwrap(), "第一行\n第二行");
        assert!(!container
            .group_dir
            .join(format!("tasks/{task_id}/prompt.txt"))
            .exists());
        assert!(!container.control_dir.starts_with(&container.group_dir));
        assert!(!container
            .control_dir
            .starts_with(std::fs::canonicalize(&volumes).unwrap()));
    }

    #[tokio::test]
    async fn resume_writes_marker_with_line_hash_and_reaches_done() {
        let path = temp_db();
        let volumes = temp_volumes();
        let app = app_on(&path, &volumes);
        let (group_id, task_id) = seed_task(&app, "接管", "robroz-action:external\n正文").await;
        let mut fake = super::sandbox::FakeSandbox::new();
        let group_dir = run_once(&path, &volumes, &mut fake);
        assert_eq!(
            statuses(&events_of(&app, &group_id).await)[0]["state"],
            "blocked"
        );
        assert!(
            !takeover_file(&volumes, &task_id).exists(),
            "no marker before resume"
        );
        // Captured into the DB at container exit; the volume file is gone.
        let hash = robroz_runner::action_hash("robroz-action:external");
        assert_eq!(
            stored_intent(&path, &task_id),
            (
                Some("external".into()),
                Some("robroz-action:external".into()),
                Some(hash.clone())
            )
        );
        assert!(!group_dir.join(format!("tasks/{task_id}/intent")).exists());

        let (status, body) = resume(&app, &task_id).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(
            std::fs::read_to_string(takeover_file(&volumes, &task_id)).unwrap(),
            format!("{hash}\n")
        );
        assert_eq!(
            stored_intent(&path, &task_id),
            (None, None, None),
            "cleared after resume"
        );
        assert!(!group_dir.join(format!("tasks/{task_id}/takeover")).exists());

        run_once(&path, &volumes, &mut fake);
        let done = events_of(&app, &group_id).await;
        assert_eq!(statuses(&done).len(), 1, "same card");
        assert_eq!(statuses(&done)[0]["state"], "done");
        assert_eq!(deliveries(&done).len(), 1);
        assert_eq!(
            std::fs::read_to_string(group_dir.join(format!("tasks/{task_id}/result.txt"))).unwrap(),
            "正文"
        );
    }

    /// PR-C3: `startedAt` is absent while queued, set by the claim, and not
    /// reset by blocking or by a resume; `createdAt` never moves.
    #[tokio::test]
    async fn started_at_is_set_on_claim_and_kept_through_blocked_and_resume() {
        let path = temp_db();
        let volumes = temp_volumes();
        let app = app_on(&path, &volumes);
        let (group_id, task_id) = seed_task(&app, "时长", "robroz-action:external\n正文").await;
        let card = |events: &Value| statuses(events)[0].clone();
        let queued = card(&events_of(&app, &group_id).await);
        assert_eq!(queued["state"], "queued");
        assert!(queued.get("startedAt").is_none(), "{queued}");
        let created_at = queued["createdAt"].clone();

        let mut fake = super::sandbox::FakeSandbox::new();
        pump_db(&path, &volumes, &mut fake);
        let running = card(&events_of(&app, &group_id).await);
        assert_eq!(running["state"], "running");
        let started_at = running["startedAt"]
            .as_str()
            .expect("set on claim")
            .to_string();
        assert!(started_at.as_str() >= created_at.as_str().unwrap());

        fake.finish(0);
        pump_db(&path, &volumes, &mut fake);
        let blocked = card(&events_of(&app, &group_id).await);
        assert_eq!(blocked["state"], "blocked");
        assert_eq!(blocked["startedAt"], started_at.as_str());

        assert_eq!(resume(&app, &task_id).await.0, StatusCode::OK);
        let requeued = card(&events_of(&app, &group_id).await);
        assert_eq!(requeued["state"], "queued");
        assert_eq!(
            requeued["startedAt"],
            started_at.as_str(),
            "a resume keeps it"
        );

        run_once(&path, &volumes, &mut fake);
        let done = card(&events_of(&app, &group_id).await);
        assert_eq!(done["state"], "done");
        assert_eq!(
            done["startedAt"],
            started_at.as_str(),
            "the claim after a resume keeps it"
        );
        assert_eq!(done["createdAt"], created_at);
    }

    #[tokio::test]
    async fn forged_marker_in_volume_does_not_skip() {
        let path = temp_db();
        let volumes = temp_volumes();
        let app = app_on(&path, &volumes);
        let (group_id, task_id) = seed_task(&app, "伪造", "robroz-action:external\n正文").await;
        // What a bot in the group volume could write for itself.
        let task_dir = volumes.join(&group_id).join("tasks").join(&task_id);
        std::fs::create_dir_all(&task_dir).unwrap();
        let hash = robroz_runner::action_hash("robroz-action:external");
        std::fs::write(task_dir.join("takeover"), format!("{hash}\n")).unwrap();
        std::fs::write(
            volumes.join(&group_id).join("takeover"),
            format!("{hash}\n"),
        )
        .unwrap();

        let mut fake = super::sandbox::FakeSandbox::new();
        let group_dir = run_once(&path, &volumes, &mut fake);
        let events = events_of(&app, &group_id).await;
        assert_eq!(statuses(&events)[0]["state"], "blocked");
        assert_eq!(statuses(&events)[0]["label"], "卡住");
        assert!(!group_dir
            .join(format!("tasks/{task_id}/result.txt"))
            .exists());
        assert!(deliveries(&events).is_empty());
    }

    #[tokio::test]
    async fn marker_skips_only_its_line_second_action_still_blocks() {
        let path = temp_db();
        let volumes = temp_volumes();
        let app = app_on(&path, &volumes);
        let prompt = "robroz-action:external\n正文\nrobroz-action:captcha";
        let (group_id, task_id) = seed_task(&app, "两步", prompt).await;
        let mut fake = super::sandbox::FakeSandbox::new();

        run_once(&path, &volumes, &mut fake);
        assert_eq!(
            statuses(&events_of(&app, &group_id).await)[0]["state"],
            "blocked"
        );
        assert_eq!(resume(&app, &task_id).await.0, StatusCode::OK);

        run_once(&path, &volumes, &mut fake);
        let events = events_of(&app, &group_id).await;
        assert_eq!(
            statuses(&events)[0]["state"],
            "blocked",
            "captcha was not taken over yet"
        );
        assert_eq!(stored_intent(&path, &task_id).0.as_deref(), Some("captcha"));
        assert!(deliveries(&events).is_empty());

        assert_eq!(resume(&app, &task_id).await.0, StatusCode::OK);
        let marker = std::fs::read_to_string(takeover_file(&volumes, &task_id)).unwrap();
        assert_eq!(
            marker,
            format!(
                "{}\n{}\n",
                robroz_runner::action_hash("robroz-action:external"),
                robroz_runner::action_hash("robroz-action:captcha")
            )
        );
        run_once(&path, &volumes, &mut fake);
        let done = events_of(&app, &group_id).await;
        assert_eq!(statuses(&done).len(), 1);
        assert_eq!(statuses(&done)[0]["state"], "done");
        assert_eq!(deliveries(&done).len(), 1);
    }

    #[tokio::test]
    async fn volume_intent_edited_after_exit_does_not_change_approval() {
        let path = temp_db();
        let volumes = temp_volumes();
        let app = app_on(&path, &volumes);
        let prompt = "robroz-action:external\n正文\nrobroz-action:captcha";
        let (group_id, task_id) = seed_task(&app, "改意图", prompt).await;
        let mut fake = super::sandbox::FakeSandbox::new();
        let group_dir = run_once(&path, &volumes, &mut fake);
        assert_eq!(
            stored_intent(&path, &task_id).0.as_deref(),
            Some("external")
        );

        // After exit, something in the group rewrites intent to the other real
        // blocking line, hoping resume approves that one instead.
        let intent = group_dir.join(format!("tasks/{task_id}/intent"));
        std::fs::write(
            &intent,
            robroz_runner::format_intent("captcha", "robroz-action:captcha"),
        )
        .unwrap();

        assert_eq!(resume(&app, &task_id).await.0, StatusCode::OK);
        assert_eq!(
            std::fs::read_to_string(takeover_file(&volumes, &task_id)).unwrap(),
            format!("{}\n", robroz_runner::action_hash("robroz-action:external")),
            "resume approves only the line captured at exit"
        );

        // The forged file is cleared before the next start; captcha still blocks.
        run_once(&path, &volumes, &mut fake);
        assert_eq!(
            statuses(&events_of(&app, &group_id).await)[0]["state"],
            "blocked"
        );
        assert_eq!(stored_intent(&path, &task_id).0.as_deref(), Some("captcha"));
    }

    #[tokio::test]
    async fn resume_without_stored_intent_is_500_and_stays_blocked() {
        let path = temp_db();
        let volumes = temp_volumes();
        let app = app_on(&path, &volumes);
        let (group_id, task_id) = seed_task(&app, "没记录", "robroz-action:external\n正文").await;
        let mut fake = super::sandbox::FakeSandbox::new();
        let group_dir = run_once(&path, &volumes, &mut fake);
        assert_eq!(
            statuses(&events_of(&app, &group_id).await)[0]["state"],
            "blocked"
        );
        Connection::open(&path)
            .unwrap()
            .execute(
                "UPDATE tasks SET intent_kind = NULL, intent_line = NULL, intent_hash = NULL WHERE id = ?1",
                [&task_id],
            )
            .unwrap();
        // A valid-looking intent in the volume is not used as a fallback.
        std::fs::write(
            group_dir.join(format!("tasks/{task_id}/intent")),
            robroz_runner::format_intent("external", "robroz-action:external"),
        )
        .unwrap();
        // Snapshot after the setup wipe: resume must not change the card.
        let blocked = statuses(&events_of(&app, &group_id).await)[0].clone();
        assert_eq!(blocked["state"], "blocked");

        let (status, body) = resume(&app, &task_id).await;
        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
        assert_eq!(
            body,
            json!({ "error": "恢复失败，找不到卡住记录", "code": "resume_no_intent" })
        );
        let after = statuses(&events_of(&app, &group_id).await)[0].clone();
        assert_eq!(after, blocked, "state and updatedAt unchanged");
        assert!(
            !takeover_file(&volumes, &task_id).exists(),
            "no marker written"
        );
        pump_db(&path, &volumes, &mut fake);
        assert!(fake.names().is_empty(), "nothing queued");
    }

    #[tokio::test]
    async fn intent_without_blocking_line_is_dead_run_not_blocked() {
        let path = temp_db();
        let volumes = temp_volumes();
        let app = app_on(&path, &volumes);
        let (group_id, task_id) = seed_task(&app, "乱写意图", "正文").await;
        let mut fake = super::sandbox::FakeSandbox::new();
        pump_db(&path, &volumes, &mut fake);
        let group_dir = fake.containers[0].group_dir.clone();
        // The container claims it is blocked on a line its prompt never had.
        fake.finish_without_output(0);
        std::fs::create_dir_all(group_dir.join(format!("tasks/{task_id}"))).unwrap();
        std::fs::write(
            group_dir.join(format!("tasks/{task_id}/intent")),
            robroz_runner::format_intent("captcha", "robroz-action:captcha"),
        )
        .unwrap();
        pump_db(&path, &volumes, &mut fake);
        assert!(fake.names().is_empty());
        let events = events_of(&app, &group_id).await;
        let card = statuses(&events)[0];
        assert_eq!(card["state"], "done");
        assert_eq!(card["containerUp"], false);
        assert_eq!(card["failure"], "没写出结果");
        assert!(deliveries(&events).is_empty());
        assert_eq!(stored_intent(&path, &task_id), (None, None, None));
        assert!(!group_dir.join(format!("tasks/{task_id}/intent")).exists());
        assert_eq!(resume(&app, &task_id).await.0, StatusCode::CONFLICT);
        assert!(!takeover_file(&volumes, &task_id).exists());
    }

    #[tokio::test]
    async fn intent_after_every_line_taken_over_is_dead_run() {
        let path = temp_db();
        let volumes = temp_volumes();
        let app = app_on(&path, &volumes);
        let (group_id, task_id) = seed_task(&app, "全接管", "robroz-action:external\n正文").await;
        let mut fake = super::sandbox::FakeSandbox::new();
        run_once(&path, &volumes, &mut fake);
        assert_eq!(resume(&app, &task_id).await.0, StatusCode::OK);

        // Next run: the only blocking line is approved, yet the container still
        // drops an intent and writes no result.
        pump_db(&path, &volumes, &mut fake);
        let group_dir = fake.containers[0].group_dir.clone();
        fake.finish_without_output(0);
        std::fs::write(
            group_dir.join(format!("tasks/{task_id}/intent")),
            "external",
        )
        .unwrap();
        pump_db(&path, &volumes, &mut fake);
        let events = events_of(&app, &group_id).await;
        assert_eq!(statuses(&events)[0]["state"], "done");
        assert_eq!(statuses(&events)[0]["containerUp"], false);
        assert_eq!(statuses(&events)[0]["failure"], "没写出结果");
        assert_eq!(stored_intent(&path, &task_id), (None, None, None));
    }

    #[tokio::test]
    async fn forged_intent_content_at_exit_has_no_effect() {
        let path = temp_db();
        let volumes = temp_volumes();
        let app = app_on(&path, &volumes);
        let prompt = "robroz-action:external\n正文\nrobroz-action:captcha";
        let (group_id, task_id) = seed_task(&app, "伪造内容", prompt).await;
        let mut fake = super::sandbox::FakeSandbox::new();
        pump_db(&path, &volumes, &mut fake);
        let group_dir = fake.containers[0].group_dir.clone();
        fake.finish(0);
        // Before the host looks, the bot rewrites intent to the other real
        // blocking line, so that line would be the one approved.
        let intent = group_dir.join(format!("tasks/{task_id}/intent"));
        std::fs::write(
            &intent,
            robroz_runner::format_intent("captcha", "robroz-action:captcha"),
        )
        .unwrap();
        pump_db(&path, &volumes, &mut fake);

        let external = robroz_runner::action_hash("robroz-action:external");
        assert_eq!(
            statuses(&events_of(&app, &group_id).await)[0]["state"],
            "blocked"
        );
        assert_eq!(
            stored_intent(&path, &task_id),
            (
                Some("external".into()),
                Some("robroz-action:external".into()),
                Some(external.clone())
            ),
            "host computes the first unapproved line; intent content is ignored"
        );
        assert_eq!(resume(&app, &task_id).await.0, StatusCode::OK);
        assert_eq!(
            std::fs::read_to_string(takeover_file(&volumes, &task_id)).unwrap(),
            format!("{external}\n")
        );

        // Still needs a second takeover for captcha.
        run_once(&path, &volumes, &mut fake);
        assert_eq!(
            statuses(&events_of(&app, &group_id).await)[0]["state"],
            "blocked"
        );
        assert_eq!(stored_intent(&path, &task_id).0.as_deref(), Some("captcha"));
        assert_eq!(resume(&app, &task_id).await.0, StatusCode::OK);
        run_once(&path, &volumes, &mut fake);
        assert_eq!(
            statuses(&events_of(&app, &group_id).await)[0]["state"],
            "done"
        );
    }

    #[tokio::test]
    async fn leftover_intent_is_cleared_before_start() {
        let path = temp_db();
        let volumes = temp_volumes();
        let app = app_on(&path, &volumes);
        let (group_id, task_id) = seed_task(&app, "旧意图", "正文").await;
        let task_dir = volumes.join(&group_id).join("tasks").join(&task_id);
        std::fs::create_dir_all(&task_dir).unwrap();
        std::fs::write(task_dir.join("intent"), "external").unwrap();
        let mut fake = super::sandbox::FakeSandbox::new();
        run_once(&path, &volumes, &mut fake);
        assert_eq!(
            statuses(&events_of(&app, &group_id).await)[0]["state"],
            "done"
        );
    }

    #[tokio::test]
    async fn migration_adds_intent_columns_to_existing_db() {
        let path = temp_db();
        {
            // Tasks table as shipped before this change (node 5 / PR #7).
            let conn = Connection::open(&path).unwrap();
            conn.execute_batch(
                "CREATE TABLE groups (id TEXT PRIMARY KEY, tenant_id TEXT NOT NULL, name TEXT NOT NULL, created_at TEXT NOT NULL);
                 CREATE TABLE bots (id TEXT PRIMARY KEY, tenant_id TEXT NOT NULL, name TEXT NOT NULL);
                 CREATE TABLE memberships (group_id TEXT NOT NULL, bot_id TEXT NOT NULL, PRIMARY KEY (group_id, bot_id));
                 CREATE TABLE tasks (
                     id TEXT PRIMARY KEY, group_id TEXT NOT NULL, assignee_bot_id TEXT NOT NULL,
                     prompt TEXT NOT NULL, state TEXT NOT NULL, created_at TEXT NOT NULL, updated_at TEXT NOT NULL,
                     container_up INTEGER NOT NULL DEFAULT 0, get_count INTEGER NOT NULL DEFAULT 0,
                     briefing INTEGER NOT NULL DEFAULT 0, schedule_id TEXT);
                 INSERT INTO groups VALUES ('g1', 'local', '旧群', '2026-10-01T00:00:00.000Z');
                 INSERT INTO bots VALUES ('bot-ada', 'local', 'Ada');
                 INSERT INTO memberships VALUES ('g1', 'bot-ada');
                 INSERT INTO tasks (id, group_id, assignee_bot_id, prompt, state, created_at, updated_at)
                 VALUES ('t-old', 'g1', 'bot-ada', 'robroz-action:external', 'blocked',
                         '2026-10-01T00:00:01.000Z', '2026-10-01T00:00:02.000Z');",
            )
            .unwrap();
        }
        let volumes = temp_volumes();
        let app = app_on(&path, &volumes);
        // Opening twice must not fail on the existing columns.
        let app = {
            drop(app);
            app_on(&path, &volumes)
        };

        let conn = Connection::open(&path).unwrap();
        let mut stmt = conn
            .prepare("SELECT name FROM pragma_table_info('tasks')")
            .unwrap();
        let columns: Vec<String> = stmt
            .query_map([], |row| row.get(0))
            .unwrap()
            .map(Result::unwrap)
            .collect();
        for column in ["intent_kind", "intent_line", "intent_hash"] {
            assert!(
                columns.iter().any(|c| c == column),
                "missing {column}: {columns:?}"
            );
        }
        assert_eq!(stored_intent(&path, "t-old"), (None, None, None));

        let events = events_of(&app, "g1").await;
        assert_eq!(statuses(&events)[0]["id"], "t-old");
        assert_eq!(statuses(&events)[0]["state"], "blocked");
        // Blocked before the host stored intents: no approval to give.
        let (status, body) = resume(&app, "t-old").await;
        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
        assert_eq!(
            body,
            json!({ "error": "恢复失败，找不到卡住记录", "code": "resume_no_intent" })
        );
        assert_eq!(
            statuses(&events_of(&app, "g1").await)[0]["state"],
            "blocked"
        );
    }

    /// Schema shape from before later ALTER columns and some later tables,
    /// derived from the original CREATE TABLE / SCHEMA constants in this crate.
    /// Used to check that `init_schema` still upgrades a database from previous
    /// main and keeps existing rows.
    pub(super) const PREVIOUS_MAIN_SCHEMA: &str = "
        CREATE TABLE groups (
            id TEXT PRIMARY KEY,
            tenant_id TEXT NOT NULL,
            name TEXT NOT NULL,
            created_at TEXT NOT NULL
        );
        CREATE TABLE bots (
            id TEXT PRIMARY KEY,
            tenant_id TEXT NOT NULL,
            name TEXT NOT NULL
        );
        CREATE TABLE memberships (
            group_id TEXT NOT NULL,
            bot_id TEXT NOT NULL,
            PRIMARY KEY (group_id, bot_id)
        );
        CREATE TABLE messages (
            id TEXT PRIMARY KEY,
            group_id TEXT NOT NULL,
            kind TEXT NOT NULL,
            body TEXT NOT NULL,
            created_at TEXT NOT NULL
        );
        CREATE TABLE tasks (
            id TEXT PRIMARY KEY,
            group_id TEXT NOT NULL,
            assignee_bot_id TEXT NOT NULL,
            prompt TEXT NOT NULL,
            state TEXT NOT NULL,
            created_at TEXT NOT NULL,
            updated_at TEXT NOT NULL
        );
        CREATE TABLE deliveries (
            id TEXT PRIMARY KEY,
            group_id TEXT NOT NULL,
            task_id TEXT NOT NULL,
            summary TEXT NOT NULL,
            path TEXT NOT NULL,
            briefing INTEGER NOT NULL,
            created_at TEXT NOT NULL
        );
        CREATE TABLE schedules (
            id TEXT PRIMARY KEY,
            tenant_id TEXT NOT NULL,
            group_id TEXT NOT NULL,
            assignee_bot_id TEXT NOT NULL,
            cron TEXT NOT NULL,
            prompt TEXT NOT NULL,
            next_run_at TEXT NOT NULL,
            last_task_id TEXT,
            created_at TEXT NOT NULL
        );
        CREATE TABLE choices (
            id TEXT PRIMARY KEY,
            group_id TEXT NOT NULL,
            bot_id TEXT NOT NULL,
            prompt TEXT NOT NULL,
            options TEXT NOT NULL,
            multi INTEGER NOT NULL DEFAULT 0,
            choice TEXT,
            created_at TEXT NOT NULL,
            answered_at TEXT
        );
        CREATE TABLE approvals (
            id TEXT PRIMARY KEY,
            group_id TEXT NOT NULL,
            bot_id TEXT NOT NULL,
            action TEXT NOT NULL,
            summary TEXT NOT NULL,
            path TEXT,
            decision TEXT,
            created_at TEXT NOT NULL,
            answered_at TEXT
        );
        CREATE TABLE settings (
            key TEXT PRIMARY KEY,
            value TEXT NOT NULL
        );
        CREATE TABLE mcp_servers (
            id TEXT PRIMARY KEY,
            name TEXT NOT NULL UNIQUE,
            transport TEXT NOT NULL,
            command TEXT,
            args TEXT,
            url TEXT,
            secrets TEXT NOT NULL DEFAULT '[]',
            enabled INTEGER NOT NULL DEFAULT 1,
            tool_count INTEGER,
            created_at TEXT NOT NULL,
            updated_at TEXT NOT NULL
        );
        CREATE TABLE group_mcp (
            group_id TEXT NOT NULL,
            server_id TEXT NOT NULL,
            created_at TEXT NOT NULL,
            PRIMARY KEY (group_id, server_id)
        );
        CREATE TABLE memories (
            id TEXT PRIMARY KEY,
            scope TEXT NOT NULL,
            kind TEXT NOT NULL,
            text TEXT NOT NULL,
            source TEXT NOT NULL,
            status TEXT NOT NULL,
            created_at TEXT NOT NULL,
            updated_at TEXT NOT NULL,
            forgotten_at TEXT
        );
        CREATE TABLE skills (
            id TEXT PRIMARY KEY,
            scope TEXT NOT NULL,
            slug TEXT NOT NULL,
            title TEXT NOT NULL,
            instruction TEXT NOT NULL,
            source TEXT NOT NULL,
            status TEXT NOT NULL,
            created_at TEXT NOT NULL,
            updated_at TEXT NOT NULL,
            forgotten_at TEXT
        );
        CREATE TABLE group_skills (
            group_id TEXT NOT NULL,
            slug TEXT NOT NULL,
            created_at TEXT NOT NULL,
            PRIMARY KEY (group_id, slug)
        );
        CREATE TABLE group_reads (
            group_id TEXT PRIMARY KEY,
            read_at TEXT NOT NULL
        );
    ";

    pub(super) const PREVIOUS_MAIN_ROWS: &str = "
        INSERT INTO groups VALUES ('g1', 'local', '旧群', '2026-10-01T00:00:00.000Z');
        INSERT INTO bots VALUES ('bot-ada', 'local', 'Ada');
        INSERT INTO memberships VALUES ('g1', 'bot-ada');
        INSERT INTO messages VALUES ('m1', 'g1', 'text', 'hello', '2026-10-01T00:00:01.000Z');
        INSERT INTO tasks (id, group_id, assignee_bot_id, prompt, state, created_at, updated_at)
            VALUES ('t-old', 'g1', 'bot-ada', '画一张草图', 'done',
                    '2026-10-01T00:00:02.000Z', '2026-10-01T00:00:03.000Z');
        INSERT INTO deliveries VALUES ('d1', 'g1', 't-old', '完成了', 'result.txt', 0, '2026-10-01T00:00:04.000Z');
        INSERT INTO schedules VALUES ('s1', 'local', 'g1', 'bot-ada', '0 9 * * *', '早报',
                    '2026-10-02T09:00:00.000Z', 't-old', '2026-10-01T00:00:05.000Z');
        INSERT INTO choices (id, group_id, bot_id, prompt, options, multi, created_at)
            VALUES ('c1', 'g1', 'bot-ada', '选一个', '[{\"id\":\"a\",\"label\":\"A\"}]', 0, '2026-10-01T00:00:06.000Z');
        INSERT INTO approvals (id, group_id, bot_id, action, summary, path, created_at)
            VALUES ('a1', 'g1', 'bot-ada', 'delete', '删一个文件', 'scratch.txt', '2026-10-01T00:00:07.000Z');
        INSERT INTO settings VALUES ('search.url', 'https://api.search.brave.com/res/v1/web/search');
        INSERT INTO mcp_servers (id, name, transport, command, args, secrets, enabled, tool_count, created_at, updated_at)
            VALUES ('mcp1', 'echo', 'stdio', 'echo', '[\"hello\"]', '[]', 1, 2,
                    '2026-10-01T00:00:08.000Z', '2026-10-01T00:00:08.000Z');
        INSERT INTO group_mcp VALUES ('g1', 'mcp1', '2026-10-01T00:00:09.000Z');
        INSERT INTO memories VALUES ('mem1', 'user', 'project', '正在做 robroz', 'user', 'kept',
                    '2026-10-01T00:00:10.000Z', '2026-10-01T00:00:10.000Z', NULL);
        INSERT INTO skills VALUES ('sk1', 'user', 'draft', 'Draft', '先写草稿', 'user', 'kept',
                    '2026-10-01T00:00:11.000Z', '2026-10-01T00:00:11.000Z', NULL);
        INSERT INTO group_skills VALUES ('g1', 'draft', '2026-10-01T00:00:12.000Z');
        INSERT INTO group_reads VALUES ('g1', '2026-10-01T00:00:13.000Z');
    ";

    fn table_columns(conn: &Connection, table: &str) -> Vec<String> {
        let mut stmt = conn
            .prepare("SELECT name FROM pragma_table_info(?1)")
            .unwrap();
        stmt.query_map([table], |row| row.get(0))
            .unwrap()
            .map(Result::unwrap)
            .collect()
    }

    fn table_names(conn: &Connection) -> Vec<String> {
        let mut stmt = conn
            .prepare("SELECT name FROM sqlite_master WHERE type = 'table' ORDER BY name")
            .unwrap();
        stmt.query_map([], |row| row.get(0))
            .unwrap()
            .map(Result::unwrap)
            .collect()
    }

    fn assert_has_columns(conn: &Connection, table: &str, columns: &[&str]) {
        let have = table_columns(conn, table);
        for column in columns {
            assert!(
                have.iter().any(|c| c == column),
                "missing {table}.{column}: {have:?}"
            );
        }
    }

    fn assert_fixture_rows_survived(conn: &Connection) {
        let group: (String, String) = conn
            .query_row(
                "SELECT name, tenant_id FROM groups WHERE id = 'g1'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(group, ("旧群".into(), "local".into()));
        let bot: String = conn
            .query_row("SELECT name FROM bots WHERE id = 'bot-ada'", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(bot, "Ada");
        let n: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM memberships WHERE group_id = 'g1' AND bot_id = 'bot-ada'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(n, 1);
        let body: String = conn
            .query_row("SELECT body FROM messages WHERE id = 'm1'", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(body, "hello");
        let task: (String, String) = conn
            .query_row(
                "SELECT prompt, state FROM tasks WHERE id = 't-old'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(task, ("画一张草图".into(), "done".into()));
        let delivery: (String, String) = conn
            .query_row(
                "SELECT summary, path FROM deliveries WHERE id = 'd1'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(delivery, ("完成了".into(), "result.txt".into()));
        let cron: String = conn
            .query_row("SELECT cron FROM schedules WHERE id = 's1'", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(cron, "0 9 * * *");
        let prompt: String = conn
            .query_row("SELECT prompt FROM choices WHERE id = 'c1'", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(prompt, "选一个");
        let summary: String = conn
            .query_row("SELECT summary FROM approvals WHERE id = 'a1'", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(summary, "删一个文件");
        let url: String = conn
            .query_row(
                "SELECT value FROM settings WHERE key = 'search.url'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(url, "https://api.search.brave.com/res/v1/web/search");
        let mcp: (String, String, Option<i64>) = conn
            .query_row(
                "SELECT name, command, tool_count FROM mcp_servers WHERE id = 'mcp1'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .unwrap();
        assert_eq!(mcp, ("echo".into(), "echo".into(), Some(2)));
        let linked: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM group_mcp WHERE group_id = 'g1' AND server_id = 'mcp1'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(linked, 1);
        let memory: (String, String) = conn
            .query_row(
                "SELECT kind, text FROM memories WHERE id = 'mem1'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(memory, ("project".into(), "正在做 robroz".into()));
        let skill: String = conn
            .query_row("SELECT slug FROM skills WHERE id = 'sk1'", [], |r| r.get(0))
            .unwrap();
        assert_eq!(skill, "draft");
        let enabled: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM group_skills WHERE group_id = 'g1' AND slug = 'draft'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(enabled, 1);
        let read_at: String = conn
            .query_row(
                "SELECT read_at FROM group_reads WHERE group_id = 'g1'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(read_at, "2026-10-01T00:00:13.000Z");
    }

    fn assert_migrated_schema(conn: &Connection) {
        for table in [
            "groups",
            "bots",
            "memberships",
            "messages",
            "tasks",
            "deliveries",
            "schedules",
            "choices",
            "approvals",
            "settings",
            "mcp_servers",
            "group_mcp",
            "memories",
            "skills",
            "group_skills",
            "group_reads",
        ] {
            let names = table_names(conn);
            assert!(
                names.iter().any(|n| n == table),
                "missing table {table}: {names:?}"
            );
        }
        assert_has_columns(
            conn,
            "tasks",
            &[
                "container_up",
                "get_count",
                "briefing",
                "schedule_id",
                "intent_kind",
                "intent_line",
                "intent_hash",
                "failure",
                "progress",
                "needs_setup",
            ],
        );
        assert_has_columns(conn, "deliveries", &["failure", "needs_setup"]);
        assert_has_columns(conn, "schedules", &["paused_at"]);
        assert_has_columns(conn, "groups", &["dm_bot_id"]);
        assert_has_columns(conn, "choices", &["answered_by"]);
        assert_has_columns(
            conn,
            "approvals",
            &[
                "answered_by",
                "task_id",
                "intent_hash",
                "subject_kind",
                "subject_id",
                "mcp_server",
                "mcp_tool",
            ],
        );
        assert_has_columns(
            conn,
            "mcp_servers",
            &["command_fingerprint", "command_approved_at"],
        );
    }

    fn write_previous_main_fixture(path: &Path) {
        let conn = Connection::open(path).unwrap();
        conn.execute_batch(PREVIOUS_MAIN_SCHEMA).unwrap();
        conn.execute_batch(PREVIOUS_MAIN_ROWS).unwrap();
    }

    #[test]
    fn migration_upgrades_previous_main_db_and_keeps_rows() {
        let path = temp_db();
        write_previous_main_fixture(&path);
        {
            let conn = Connection::open(&path).unwrap();
            super::init_schema(&conn).unwrap();
            assert_fixture_rows_survived(&conn);
            assert_migrated_schema(&conn);
        }
    }

    #[test]
    fn migration_is_idempotent() {
        let path = temp_db();
        write_previous_main_fixture(&path);
        let conn = Connection::open(&path).unwrap();
        super::init_schema(&conn).unwrap();
        super::init_schema(&conn).unwrap();
        assert_fixture_rows_survived(&conn);
        assert_migrated_schema(&conn);
    }

    #[test]
    fn migration_fresh_empty_db() {
        let path = temp_db();
        let conn = Connection::open(&path).unwrap();
        super::init_schema(&conn).unwrap();
        super::init_schema(&conn).unwrap();
        assert_migrated_schema(&conn);
        // A fresh database can take a row in each of the core tables.
        conn.execute_batch(
            "INSERT INTO groups (id, tenant_id, name, created_at)
                 VALUES ('g-new', 'local', '新群', '2026-11-01T00:00:00.000Z');
             INSERT INTO bots (id, tenant_id, name) VALUES ('bot-new', 'local', 'Neo');
             INSERT INTO memberships VALUES ('g-new', 'bot-new');",
        )
        .unwrap();
        let n: i64 = conn
            .query_row("SELECT COUNT(*) FROM memberships", [], |r| r.get(0))
            .unwrap();
        assert_eq!(n, 1);
    }

    /// Wraps the fake and records whether the DB lock was free during each docker call.
    struct LockProbe {
        db: std::sync::Arc<std::sync::Mutex<Connection>>,
        inner: super::sandbox::FakeSandbox,
        calls: usize,
        locked: usize,
    }

    impl LockProbe {
        fn check(&mut self) {
            self.calls += 1;
            if self.db.try_lock().is_err() {
                self.locked += 1;
            }
        }
    }

    impl super::Sandbox for LockProbe {
        fn start(
            &mut self,
            req: &super::sandbox::RunRequest<'_>,
        ) -> Result<(), super::sandbox::SandboxError> {
            self.check();
            self.inner.start(req)
        }
        fn phase(
            &mut self,
            name: &str,
        ) -> Result<super::sandbox::ContainerPhase, super::sandbox::SandboxError> {
            self.check();
            self.inner.phase(name)
        }
        fn remove(&mut self, name: &str) -> Result<(), super::sandbox::SandboxError> {
            self.check();
            self.inner.remove(name)
        }
    }

    #[tokio::test]
    async fn pump_once_does_not_hold_db_lock_during_docker_calls() {
        let path = temp_db();
        let volumes = temp_volumes();
        let host = super::Host::open(&path, &volumes, "robroz-runner:local")
            .unwrap()
            .with_control_root(control_of(&volumes));
        let app = host.router();
        let (group_id, _) = seed_task(&app, "锁", "画一张草图").await;
        let mut probe = LockProbe {
            db: host.db.clone(),
            inner: super::sandbox::FakeSandbox::new(),
            calls: 0,
            locked: 0,
        };
        host.pump_once(&mut probe).unwrap();
        probe.inner.finish(0);
        host.pump_once(&mut probe).unwrap();
        assert!(probe.calls >= 3, "start, inspect, remove");
        assert_eq!(probe.locked, 0, "DB lock held during a docker call");
        assert_eq!(
            statuses(&events_of(&app, &group_id).await)[0]["state"],
            "done"
        );
    }

    async fn say_in(app: &Router, group_id: &str, body: &str) -> (StatusCode, Value) {
        read_json(
            call(
                app,
                post(
                    &format!("/api/groups/{group_id}/say"),
                    json!({ "body": body }),
                ),
            )
            .await,
        )
        .await
    }

    #[tokio::test]
    async fn say_routes_mentions_and_dms_to_one_task() {
        let app = test_app(&temp_db());
        let group = create_group(&app, "研发").await["id"]
            .as_str()
            .unwrap()
            .to_string();
        add_member(&app, &group, "b1", "bro").await;
        add_member(&app, &group, "b2", "bro 2").await;

        let (status, plain) = say_in(&app, &group, "  大家好 ").await;
        assert_eq!(status, StatusCode::CREATED, "{plain}");
        assert_eq!(plain["message"]["body"], "大家好");
        assert_eq!(plain["message"]["kind"], "text");
        assert!(plain["task"].is_null());

        let (status, to_two) = say_in(&app, &group, "@bro 2 写 README").await;
        assert_eq!(status, StatusCode::CREATED);
        assert_eq!(to_two["message"]["body"], "@bro 2 写 README");
        assert_eq!(to_two["task"]["assigneeBotId"], "b2");
        assert_eq!(to_two["task"]["prompt"], "写 README");
        assert_eq!(to_two["task"]["state"], "queued");

        // Not a member, or no prompt: stored only.
        assert!(say_in(&app, &group, "@小明 你好").await.1["task"].is_null());
        assert!(say_in(&app, &group, "@bro").await.1["task"].is_null());

        let events = events_of(&app, &group).await;
        assert_eq!(
            events["events"]
                .as_array()
                .unwrap()
                .iter()
                .filter(|e| e["type"] == "message")
                .count(),
            4
        );
        let queued = statuses(&events);
        assert_eq!(queued.len(), 1);
        assert_eq!(queued[0]["botId"], "b2");

        // In a DM everything goes to its bro, no @ needed.
        let (_, bro) = new_bro(&app, Some(json!({ "name": "小明" }))).await;
        let dm = bro["dmGroupId"].as_str().unwrap();
        let (status, said) = say_in(&app, dm, "整理周报").await;
        assert_eq!(status, StatusCode::CREATED);
        assert_eq!(said["task"]["assigneeBotId"], bro["id"]);
        assert_eq!(said["task"]["prompt"], "整理周报");
    }

    #[tokio::test]
    async fn say_rejects_empty_and_unknown_group() {
        let app = test_app(&temp_db());
        let group = create_group(&app, "研发").await["id"]
            .as_str()
            .unwrap()
            .to_string();
        let (status, body) = say_in(&app, &group, "   ").await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(body["error"], "请填写内容");
        let (status, body) = say_in(&app, "nope", "你好").await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(body["error"], "群不存在");
        assert_eq!(
            events_of(&app, &group).await["events"]
                .as_array()
                .unwrap()
                .len(),
            0
        );
    }

    /// Fake model: answers or fails, and records each call's prompt and memory paragraph.
    struct FakeModel {
        answer: Result<String, robroz_model::ModelError>,
        calls: std::sync::atomic::AtomicUsize,
        seen: std::sync::Mutex<Vec<(String, Option<String>)>>,
    }

    impl FakeModel {
        fn new(answer: Result<String, String>) -> Self {
            Self {
                answer: answer.map_err(robroz_model::ModelError::new),
                calls: Default::default(),
                seen: Default::default(),
            }
        }

        fn failing(err: robroz_model::ModelError) -> Self {
            Self {
                answer: Err(err),
                calls: Default::default(),
                seen: Default::default(),
            }
        }

        fn memory_sections(&self) -> Vec<Option<String>> {
            self.seen
                .lock()
                .unwrap()
                .iter()
                .map(|(_, section)| section.clone())
                .collect()
        }
    }

    impl robroz_model::Model for FakeModel {
        fn reply(
            &self,
            prompt: &str,
            memory_section: Option<&str>,
        ) -> Result<String, robroz_model::ModelError> {
            self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            self.seen
                .lock()
                .unwrap()
                .push((prompt.to_string(), memory_section.map(str::to_string)));
            self.answer.clone().map(|a| format!("{a}（{prompt}）"))
        }
    }

    // ---- async steps and Watchdog ----

    /// Answers at once, except for prompts containing 「慢」: those wait
    /// until the test sends on the gate.
    struct GatedModel {
        gate: std::sync::Mutex<std::sync::mpsc::Receiver<()>>,
    }

    impl GatedModel {
        fn new() -> (std::sync::Arc<Self>, std::sync::mpsc::Sender<()>) {
            let (tx, rx) = std::sync::mpsc::channel();
            (
                std::sync::Arc::new(Self {
                    gate: std::sync::Mutex::new(rx),
                }),
                tx,
            )
        }

        fn answer(&self, prompt: &str) -> String {
            if prompt.contains('慢') {
                let _ = self.gate.lock().unwrap().recv();
            }
            format!("好了（{prompt}）")
        }
    }

    impl robroz_model::Model for GatedModel {
        fn reply(&self, prompt: &str, _: Option<&str>) -> Result<String, robroz_model::ModelError> {
            Ok(self.answer(prompt))
        }

        fn chat(
            &self,
            messages: &[robroz_model::ChatMessage],
            _: &[robroz_model::ToolDefinition],
        ) -> Result<robroz_model::AssistantTurn, robroz_model::ModelError> {
            let prompt = messages
                .iter()
                .rev()
                .find_map(|m| match m {
                    robroz_model::ChatMessage::User(text) => Some(text.clone()),
                    _ => None,
                })
                .unwrap_or_default();
            Ok(robroz_model::AssistantTurn::Text(self.answer(&prompt)))
        }
    }

    fn offloaded_host(
        db: &Path,
        volumes: &Path,
        model: std::sync::Arc<dyn robroz_model::Model>,
    ) -> super::Host {
        super::Host::open(db, volumes, "robroz-runner:local")
            .unwrap()
            .with_control_root(control_of(volumes))
            .with_model(Some(model))
            .with_offloaded_steps(crate::watchdog::WatchdogConfig::default())
    }

    /// Pump until `done` holds, at most five seconds.
    fn pump_until(
        host: &super::Host,
        fake: &mut super::sandbox::FakeSandbox,
        done: impl Fn(&super::sandbox::FakeSandbox) -> bool,
    ) {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while !done(fake) {
            assert!(std::time::Instant::now() < deadline, "pump never got there");
            host.pump_once(fake).unwrap();
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
    }

    fn progress_file(volumes: &Path, group_id: &str, task_id: &str, text: &str) {
        let path = robroz_runner::progress_path(&volumes.join(group_id), task_id);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }

    #[tokio::test]
    async fn slow_model_step_does_not_hold_up_other_tasks() {
        let path = temp_db();
        let volumes = temp_volumes();
        let app = app_on(&path, &volumes);
        let (group_id, slow) = seed_task(&app, "异步", "慢慢写").await;
        let (_, quick) = seed_task_in(&app, &group_id, "快写").await;
        let (model, gate) = GatedModel::new();
        let host = offloaded_host(&path, &volumes, model);
        let mut fake = super::sandbox::FakeSandbox::new();

        // The quick task gets its container while the slow one still waits on
        // the model, and the pump call returns right away each time.
        pump_until(&host, &mut fake, |f| f.names().len() == 1);
        assert_eq!(fake.containers[0].task_id, quick);
        let events = events_of(&app, &group_id).await;
        let card = status_of(&events, &slow);
        assert_eq!(card["state"], "running");
        assert_eq!(
            card["containerUp"], true,
            "a step in flight is not a dead run"
        );
        assert_eq!(card["progress"], "在想怎么回");
        for _ in 0..3 {
            host.pump_once(&mut fake).unwrap();
        }
        assert_eq!(
            status_of(&events_of(&app, &group_id).await, &slow)["state"],
            "running"
        );

        gate.send(()).unwrap();
        pump_until(&host, &mut fake, |f| f.names().len() == 2);
        fake.finish(0);
        host.pump_once(&mut fake).unwrap();
        let events = events_of(&app, &group_id).await;
        assert_eq!(status_of(&events, &slow)["state"], "done");
        assert_eq!(status_of(&events, &quick)["state"], "done");
        assert_eq!(deliveries(&events).len(), 2);
        let result = volumes
            .join(&group_id)
            .join(crate::sandbox::result_rel(&slow));
        assert_eq!(std::fs::read_to_string(result).unwrap(), "好了（慢慢写）");
    }

    #[tokio::test]
    async fn watchdog_hints_a_slow_step_without_changing_state() {
        let path = temp_db();
        let volumes = temp_volumes();
        let app = app_on(&path, &volumes);
        let (group_id, task_id) = seed_task(&app, "超时", "慢慢想").await;
        let (model, gate) = GatedModel::new();
        let host = offloaded_host(&path, &volumes, model);
        let mut fake = super::sandbox::FakeSandbox::new();
        host.pump_once(&mut fake).unwrap();

        let now = std::time::Instant::now();
        host.watchdog_once(now).unwrap();
        assert_eq!(
            status_of(&events_of(&app, &group_id).await, &task_id)["progress"],
            "在想怎么回"
        );
        host.watchdog_once(now + std::time::Duration::from_secs(11 * 60))
            .unwrap();
        let card = status_of(&events_of(&app, &group_id).await, &task_id).clone();
        assert_eq!(card["state"], "running");
        assert_eq!(card["containerUp"], true);
        assert_eq!(card["progress"], "模型和工具还没回，已等 11 分钟");
        assert_eq!(card["progressCode"], "step_timeout");
        assert_eq!(card["progressParams"], json!({ "minutes": 11 }));
        assert!(card.get("failure").is_none());
        assert_eq!(queued_count(&path), 0);

        // The step still finishes normally afterwards.
        gate.send(()).unwrap();
        pump_until(&host, &mut fake, |f| f.names().len() == 1);
        fake.finish(0);
        host.pump_once(&mut fake).unwrap();
        assert_eq!(
            status_of(&events_of(&app, &group_id).await, &task_id)["state"],
            "done"
        );
    }

    #[tokio::test]
    async fn watchdog_stall_hint_stays_until_new_progress() {
        let path = temp_db();
        let volumes = temp_volumes();
        let app = app_on(&path, &volumes);
        let (group_id, task_id) = seed_task(&app, "卡住", "写报告").await;
        let (model, _gate) = GatedModel::new();
        let host = offloaded_host(&path, &volumes, model);
        let mut fake = super::sandbox::FakeSandbox::new();
        pump_until(&host, &mut fake, |f| f.names().len() == 1);

        progress_file(&volumes, &group_id, &task_id, "第一步");
        host.pump_once(&mut fake).unwrap();
        let now = std::time::Instant::now();
        host.watchdog_once(now).unwrap();
        host.watchdog_once(now + std::time::Duration::from_secs(16 * 60))
            .unwrap();
        let progress = |events: &Value| status_of(events, &task_id)["progress"].clone();
        assert_eq!(
            progress(&events_of(&app, &group_id).await),
            "16 分钟没有新进度"
        );
        // The runner's old line does not overwrite the hint.
        host.pump_once(&mut fake).unwrap();
        assert_eq!(
            progress(&events_of(&app, &group_id).await),
            "16 分钟没有新进度"
        );
        assert_eq!(
            status_of(&events_of(&app, &group_id).await, &task_id)["state"],
            "running"
        );
        // A new line does.
        progress_file(&volumes, &group_id, &task_id, "第二步");
        host.pump_once(&mut fake).unwrap();
        assert_eq!(progress(&events_of(&app, &group_id).await), "第二步");
    }

    #[tokio::test]
    async fn host_restart_mid_step_ends_as_dead_run_without_requeue() {
        let path = temp_db();
        let volumes = temp_volumes();
        let app = app_on(&path, &volumes);
        let (group_id, task_id) = seed_task(&app, "重启", "慢慢跑").await;
        let (model, _gate) = GatedModel::new();
        let host = offloaded_host(&path, &volumes, model.clone());
        let mut fake = super::sandbox::FakeSandbox::new();
        host.pump_once(&mut fake).unwrap();
        assert_eq!(
            status_of(&events_of(&app, &group_id).await, &task_id)["containerUp"],
            true
        );

        // A new host process has no step in flight and finds no container.
        let restarted = offloaded_host(&path, &volumes, model);
        restarted.pump_once(&mut fake).unwrap();
        let card = status_of(&events_of(&app, &group_id).await, &task_id).clone();
        assert_eq!(card["state"], "done");
        assert_eq!(card["failure"], "没写出结果");
        for _ in 0..3 {
            restarted.pump_once(&mut fake).unwrap();
            restarted.watchdog_once(std::time::Instant::now()).unwrap();
        }
        assert!(fake.names().is_empty(), "no container was started");
        assert_eq!(queued_count(&path), 0, "never re-queued");
        assert_eq!(resume(&app, &task_id).await.0, StatusCode::CONFLICT);
    }

    #[tokio::test]
    async fn watchdog_ends_a_leftover_dead_run() {
        let path = temp_db();
        let volumes = temp_volumes();
        let app = app_on(&path, &volumes);
        let (group_id, task_id) = seed_task(&app, "旧数据", "写").await;
        // A dead run left by an older host: running with no container.
        let conn = Connection::open(&path).unwrap();
        conn.execute(
            "UPDATE tasks SET state = 'running', container_up = 0 WHERE id = ?1",
            [&task_id],
        )
        .unwrap();
        // Before the watchdog runs, old data still reads as a dead run, in both forms.
        let old = status_of(&events_of(&app, &group_id).await, &task_id).clone();
        assert_eq!(old["label"], "没写出结果");
        assert_eq!(old["statusCode"], "no_result");
        let host = super::Host::open(&path, &volumes, "robroz-runner:local").unwrap();
        host.watchdog_once(std::time::Instant::now()).unwrap();
        let card = status_of(&events_of(&app, &group_id).await, &task_id).clone();
        assert_eq!(card["state"], "done");
        assert_eq!(card["failure"], "没写出结果");
        assert_eq!(card["failureCode"], "no_result");
        assert!(deliveries(&events_of(&app, &group_id).await).is_empty());
        assert_eq!(queued_count(&path), 0);
    }

    fn pump_with_model(
        db: &Path,
        volumes: &Path,
        sandbox: &mut dyn super::Sandbox,
        model: &dyn robroz_model::Model,
    ) {
        let conn = Connection::open(db).unwrap();
        conn.busy_timeout(std::time::Duration::from_secs(5))
            .unwrap();
        let control = control_of(volumes);
        super::pump_with(
            &conn,
            sandbox,
            &super::PumpConfig {
                volumes_root: volumes,
                control_root: &control,
                image: "robroz-runner:local",
                get_limit: 8,
                model: Some(model),
                echo_prompt: false,
                tools: crate::tools::ToolRegistry::empty(),
                mcp: None,
                router: false,
                step_timeout: None,
            },
        )
        .unwrap();
    }

    #[tokio::test]
    async fn model_reply_becomes_the_result_once_per_start() {
        let path = temp_db();
        let volumes = temp_volumes();
        let app = test_app(&path);
        let (group_id, task_id) = seed_task(&app, "模型", "写周报").await;
        let model = FakeModel::new(Ok("周报写好了".into()));

        let mut fake = super::sandbox::FakeSandbox::new();
        pump_with_model(&path, &volumes, &mut fake, &model);
        assert_eq!(fake.containers[0].prompt, "写周报", "prompt.txt unchanged");
        let reply = control_of(&volumes).join(&task_id).join("reply.txt");
        assert!(
            !reply.starts_with(&volumes),
            "reply lives in the control dir, not the volume"
        );
        fake.finish(0);
        pump_with_model(&path, &volumes, &mut fake, &model);
        assert_eq!(
            model.calls.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "running tasks are not asked again"
        );

        let result = volumes
            .join(&group_id)
            .join(format!("tasks/{task_id}/result.txt"));
        assert_eq!(
            std::fs::read_to_string(result).unwrap(),
            "周报写好了（写周报）"
        );
        assert_eq!(
            statuses(&events_of(&app, &group_id).await)[0]["state"],
            "done"
        );
    }

    async fn post_memory(app: &Router, scope: &str, kind: &str, text: &str) {
        let (status, body) = read_json(
            call(
                app,
                post(
                    "/api/memories",
                    json!({ "scope": scope, "kind": kind, "text": text }),
                ),
            )
            .await,
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
    }

    #[tokio::test]
    async fn kept_memories_are_injected_into_the_system_prompt() {
        let path = temp_db();
        let volumes = temp_volumes();
        let app = test_app(&path);
        let (group_id, _) = seed_task(&app, "记忆注入", "先跑一次").await;
        let (status, _) = add_member(&app, &group_id, "bot-bob", "Bob").await;
        assert_eq!(status, StatusCode::CREATED);

        // No memories yet: the system prompt stays the opening only.
        let empty = FakeModel::new(Ok("好".into()));
        let mut fake = super::sandbox::FakeSandbox::new();
        pump_with_model(&path, &volumes, &mut fake, &empty);
        assert_eq!(empty.memory_sections(), [None]);
        assert_eq!(
            fake.containers[0].prompt, "先跑一次",
            "prompt.txt is still just the task"
        );
        fake.finish(0);
        pump_with_model(&path, &volumes, &mut fake, &empty);
        assert_eq!(
            empty.calls.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "done tasks are not asked again"
        );

        post_memory(&app, "user", "profile", "共享资料").await;
        post_memory(&app, "bot:bot-ada", "profile", "Ada 专用旧").await;
        post_memory(&app, "bot:bot-bob", "habit", "Bob 的，Ada 不该看到").await;
        post_memory(&app, "bot:bot-ada", "project", "Ada 专用新").await;
        post_memory(&app, "user", "profile", "忘掉的").await;
        let forgotten = memories_with(&app, "")
            .await
            .into_iter()
            .find(|m| m["text"] == "忘掉的")
            .unwrap();
        let resp = call(
            &app,
            delete_req(&format!(
                "/api/memories/{}",
                forgotten["id"].as_str().unwrap()
            )),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::NO_CONTENT);

        let conn = Connection::open(&path).unwrap();
        conn.busy_timeout(std::time::Duration::from_secs(5))
            .unwrap();
        for (id, scope, status, text) in [
            ("pending-row", "user", "pending", "还没点头"),
            ("rejected-row", "bot:bot-ada", "rejected", "被拒绝的"),
        ] {
            conn.execute(
                "INSERT INTO memories (id, scope, kind, text, source, status, created_at, updated_at, forgotten_at)
                 VALUES (?1, ?2, 'habit', ?3, 'user', ?4, '2026-01-01T00:00:09.000Z', '2026-01-01T00:00:09.000Z', NULL)",
                rusqlite::params![id, scope, status, text],
            )
            .unwrap();
        }

        let (_, next) = seed_task_in(&app, &group_id, "再写周报").await;
        let model = FakeModel::new(Ok("周报写好了".into()));
        pump_with_model(&path, &volumes, &mut fake, &model);
        let section = model.memory_sections()[0]
            .clone()
            .expect("kept memories go into the system prompt");
        assert_eq!(
            section,
            "About the user:\n[profile] 共享资料\n\nYou remember:\n[project] Ada 专用新\n[profile] Ada 专用旧"
        );
        assert!(
            !section.contains("Bob")
                && !section.contains("还没点头")
                && !section.contains("被拒绝的")
                && !section.contains("忘掉的")
        );
        let started = fake
            .containers
            .iter()
            .find(|c| c.task_id == next)
            .expect("second task started");
        assert_eq!(started.prompt, "再写周报", "user prompt unchanged");
    }

    fn status_of<'a>(events: &'a Value, task_id: &str) -> &'a Value {
        statuses(events)
            .into_iter()
            .find(|s| s["taskId"] == task_id)
            .expect("status card")
    }

    #[tokio::test]
    async fn running_status_carries_progress_and_only_changes_send_a_new_one() {
        let path = temp_db();
        let volumes = temp_volumes();
        let app = test_app(&path);
        let (group_id, task_id) = seed_task(&app, "进度", "写周报").await;
        let model = FakeModel::new(Ok("周报写好了".into()));
        let mut fake = super::sandbox::FakeSandbox::new();

        let events = events_of(&app, &group_id).await;
        assert!(
            status_of(&events, &task_id).get("progress").is_none(),
            "queued has no progress"
        );

        // Started: claimed, model answered, sandbox up.
        pump_with_model(&path, &volumes, &mut fake, &model);
        let events = events_of(&app, &group_id).await;
        let card = status_of(&events, &task_id).clone();
        assert_eq!(card["state"], "running");
        assert_eq!(card["progress"], "在沙箱里跑");
        assert_eq!(card["progressCode"], "in_sandbox");
        assert!(card.get("progressParams").is_none(), "{card}");
        let at = card["updatedAt"].as_str().unwrap().to_string();

        // The runner reports a step: same card, new text, newer updatedAt.
        let progress_file = volumes
            .join(&group_id)
            .join(format!("tasks/{task_id}/progress"));
        std::fs::create_dir_all(progress_file.parent().unwrap()).unwrap();
        std::fs::write(&progress_file, "在查资料").unwrap();
        pump_with_model(&path, &volumes, &mut fake, &model);
        let since = format!("/api/groups/{group_id}/events?since={at}");
        let (_, fresh) = read_json(call(&app, get(&since)).await).await;
        let changed = statuses(&fresh);
        assert_eq!(changed.len(), 1, "one new status for the new text: {fresh}");
        assert_eq!(changed[0]["taskId"], task_id.as_str());
        assert_eq!(changed[0]["progress"], "在查资料");
        assert_eq!(changed[0]["progressCode"], "custom");
        assert_eq!(changed[0]["progressParams"], json!({ "text": "在查资料" }));
        let at = changed[0]["updatedAt"].as_str().unwrap().to_string();

        // Same text again: nothing new to send.
        pump_with_model(&path, &volumes, &mut fake, &model);
        pump_with_model(&path, &volumes, &mut fake, &model);
        let since = format!("/api/groups/{group_id}/events?since={at}");
        let (_, fresh) = read_json(call(&app, get(&since)).await).await;
        assert!(
            statuses(&fresh).is_empty(),
            "same progress, no new status: {fresh}"
        );

        // Another step within `ROBROZ_PROGRESS_MIN_MS` of the last one: held
        // back, then written by the pump once the interval has passed.
        std::fs::write(&progress_file, "在排版").unwrap();
        pump_with_model(&path, &volumes, &mut fake, &model);
        let (_, fresh) = read_json(call(&app, get(&since)).await).await;
        assert!(statuses(&fresh).is_empty(), "throttled: {fresh}");
        let later = std::time::Instant::now() + std::time::Duration::from_secs(3600);
        let conn = Connection::open(&path).unwrap();
        assert_eq!(super::progress::flush_due_at(&conn, later).unwrap(), 1);
        drop(conn);
        let (_, fresh) = read_json(call(&app, get(&since)).await).await;
        assert_eq!(statuses(&fresh).len(), 1);
        assert_eq!(statuses(&fresh)[0]["progress"], "在排版");

        // Done: the card no longer carries progress, and the row is cleared.
        fake.finish(0);
        pump_with_model(&path, &volumes, &mut fake, &model);
        let events = events_of(&app, &group_id).await;
        let card = status_of(&events, &task_id);
        assert_eq!(card["state"], "done");
        assert!(card.get("progress").is_none(), "{card}");
        let stored: Option<String> = Connection::open(&path)
            .unwrap()
            .query_row(
                "SELECT progress FROM tasks WHERE id = ?1",
                [&task_id],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(stored, None);
    }

    #[tokio::test]
    async fn model_progress_line_goes_on_the_card_not_into_the_result() {
        let path = temp_db();
        let volumes = temp_volumes();
        let app = test_app(&path);
        let (group_id, task_id) = seed_task(&app, "进度", "写周报").await;
        let model = FakeModel::new(Ok("robroz-progress:在整理要点\n周报写好了".into()));
        let mut fake = super::sandbox::FakeSandbox::new();
        pump_with_model(&path, &volumes, &mut fake, &model);
        assert_eq!(
            status_of(&events_of(&app, &group_id).await, &task_id)["progress"],
            "在整理要点"
        );
        fake.finish(0);
        pump_with_model(&path, &volumes, &mut fake, &model);
        let result = volumes
            .join(&group_id)
            .join(format!("tasks/{task_id}/result.txt"));
        assert_eq!(
            std::fs::read_to_string(result).unwrap(),
            "周报写好了（写周报）"
        );
        let events = events_of(&app, &group_id).await;
        assert!(status_of(&events, &task_id).get("progress").is_none());
        assert_eq!(deliveries(&events).len(), 1);
    }

    #[tokio::test]
    async fn blocked_and_dead_runs_carry_no_progress() {
        let path = temp_db();
        let volumes = temp_volumes();
        let app = test_app(&path);
        let (group_id, blocked) = seed_task(&app, "进度", "登录\nrobroz-action:captcha").await;
        let mut fake = super::sandbox::FakeSandbox::new();
        run_once(&path, &volumes, &mut fake);
        let events = events_of(&app, &group_id).await;
        assert_eq!(status_of(&events, &blocked)["state"], "blocked");
        assert!(status_of(&events, &blocked).get("progress").is_none());

        let (_, dead) = seed_task_in(&app, &group_id, "写周报").await;
        pump_db(&path, &volumes, &mut fake);
        assert_eq!(
            status_of(&events_of(&app, &group_id).await, &dead)["progress"],
            "在沙箱里跑"
        );
        fake.finish_without_output(1);
        pump_db(&path, &volumes, &mut fake);
        let events = events_of(&app, &group_id).await;
        let card = status_of(&events, &dead);
        assert_eq!(card["state"], "done");
        assert_eq!(card["failure"], "没写出结果");
        assert!(card.get("progress").is_none(), "dead run: {card}");
    }

    async fn seed_task_in(app: &Router, group_id: &str, prompt: &str) -> (StatusCode, String) {
        let url = format!("/api/groups/{group_id}/tasks");
        let (status, task) = read_json(
            call(
                app,
                post(
                    &url,
                    json!({ "assigneeBotId": "bot-ada", "prompt": prompt }),
                ),
            )
            .await,
        )
        .await;
        (status, task["id"].as_str().unwrap().to_string())
    }

    #[tokio::test]
    async fn model_failure_is_written_as_the_result() {
        let path = temp_db();
        let volumes = temp_volumes();
        let app = test_app(&path);
        let (group_id, task_id) = seed_task(&app, "模型", "写周报").await;
        let model = FakeModel::failing(robroz_model::ModelError::from_http_status(401));
        let mut fake = super::sandbox::FakeSandbox::new();
        pump_with_model(&path, &volumes, &mut fake, &model);
        fake.finish(0);
        pump_with_model(&path, &volumes, &mut fake, &model);
        let result = volumes
            .join(&group_id)
            .join(format!("tasks/{task_id}/result.txt"));
        assert_eq!(
            std::fs::read_to_string(result).unwrap(),
            "模型没回：模型服务返回 401"
        );
        let events = events_of(&app, &group_id).await;
        assert_eq!(statuses(&events)[0]["state"], "done");
        assert_eq!(
            deliveries(&events)[0]["failure"],
            "模型没回：模型服务返回 401",
            "card can say it was not done"
        );
        // The code and only the raw status code: no host-written copy in the detail.
        assert_eq!(deliveries(&events)[0]["failureCode"], "model_no_reply");
        assert_eq!(deliveries(&events)[0]["failureDetail"], "401");
        assert_eq!(statuses(&events)[0]["failureCode"], "model_no_reply");
        assert_eq!(statuses(&events)[0]["failureDetail"], "401");
        assert_eq!(deliveries(&events)[0]["taskId"], task_id);
        assert_eq!(deliveries(&events)[0]["botId"], "bot-ada");
        assert_eq!(deliveries(&events)[0]["botName"], "Ada");
        assert_eq!(
            statuses(&events)[0]["failure"],
            "模型没回：模型服务返回 401",
            "status card too"
        );

        // The next task with a working model gets a normal delivery: no failure key at all.
        let ok = FakeModel::new(Ok("周报写好了".into()));
        let (_, next) = seed_task_in(&app, &group_id, "再写一次").await;
        pump_with_model(&path, &volumes, &mut fake, &ok);
        fake.finish(0);
        pump_with_model(&path, &volumes, &mut fake, &ok);
        let events = events_of(&app, &group_id).await;
        let delivered = deliveries(&events);
        assert_eq!(delivered.len(), 2, "{next}");
        assert!(
            delivered
                .iter()
                .filter(|d| d.get("failure").is_some())
                .count()
                == 1
        );
        assert!(
            statuses(&events)
                .iter()
                .filter(|t| t.get("failure").is_some())
                .count()
                == 1
        );
    }

    #[tokio::test]
    async fn answered_by_is_stored_when_sent_and_null_otherwise() {
        let app = test_app(&temp_db());
        let group_id = create_group(&app, "谁答的").await["id"]
            .as_str()
            .unwrap()
            .to_string();
        add_member(&app, &group_id, "bot-ada", "Ada").await;
        let card =
            |summary: &str| json!({ "botId": "bot-ada", "action": "send", "summary": summary });

        // Old request (no body): answeredBy null.
        let (_, a1) = post_approval(&app, &group_id, card("发周报")).await;
        assert_eq!(a1["answeredBy"], Value::Null);
        let (status, done) = decide(&app, a1["id"].as_str().unwrap(), "approve").await;
        assert_eq!(status, StatusCode::OK, "{done}");
        assert_eq!(done["answeredBy"], Value::Null);

        // With a body: trimmed and stored; the 403 `decided` for a second device keeps the first answer.
        let (_, a2) = post_approval(&app, &group_id, card("发邮件")).await;
        let id = a2["id"].as_str().unwrap();
        let url = format!("/api/approvals/{id}/deny");
        let (status, done) =
            read_json(call(&app, post(&url, json!({ "answeredBy": " Panda 的手机 " }))).await)
                .await;
        assert_eq!(status, StatusCode::OK, "{done}");
        assert_eq!(done["answeredBy"], "Panda 的手机");
        let approve = format!("/api/approvals/{id}/approve");
        let (status, _) =
            read_json(call(&app, post(&approve, json!({ "answeredBy": "Mac" }))).await).await;
        assert_eq!(status, StatusCode::FORBIDDEN);

        // Bad answeredBy: 400, card stays open.
        let (_, a3) = post_approval(&app, &group_id, card("付款")).await;
        let url = format!("/api/approvals/{}/approve", a3["id"].as_str().unwrap());
        let (status, body) =
            read_json(call(&app, post(&url, json!({ "answeredBy": "a\nb" }))).await).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        let (status, _) = read_json(call(&app, post(&url, json!({ "answeredBy": 3 }))).await).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
        let (status, _) = decide(&app, a3["id"].as_str().unwrap(), "approve").await;
        assert_eq!(status, StatusCode::OK, "still open after bad requests");

        // Choice cards take it next to `choice`.
        let (_, c) = post_choice(
            &app,
            &group_id,
            json!({ "botId": "bot-ada", "prompt": "哪个？", "options": two_options() }),
        )
        .await;
        let url = format!("/api/choices/{}/answer", c["id"].as_str().unwrap());
        let (status, picked) = read_json(
            call(
                &app,
                post(&url, json!({ "choice": ["a"], "answeredBy": "Mac" })),
            )
            .await,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{picked}");
        assert_eq!(picked["answeredBy"], "Mac");

        let events = events_of(&app, &group_id).await;
        let by: Vec<_> = events["events"]
            .as_array()
            .unwrap()
            .iter()
            .map(|e| e["answeredBy"].clone())
            .collect();
        assert!(by.contains(&json!("Panda 的手机")) && by.contains(&json!("Mac")));
    }

    #[test]
    fn answered_by_column_is_added_to_old_databases() {
        let path = temp_db();
        let conn = Connection::open(&path).unwrap();
        conn.execute_batch(
            "CREATE TABLE approvals (id TEXT PRIMARY KEY, group_id TEXT NOT NULL, bot_id TEXT NOT NULL, action TEXT NOT NULL,
               summary TEXT NOT NULL, path TEXT, decision TEXT, created_at TEXT NOT NULL, answered_at TEXT);
             CREATE TABLE choices (id TEXT PRIMARY KEY, group_id TEXT NOT NULL, bot_id TEXT NOT NULL, prompt TEXT NOT NULL,
               options TEXT NOT NULL, multi INTEGER NOT NULL DEFAULT 0, choice TEXT, created_at TEXT NOT NULL, answered_at TEXT);",
        )
        .unwrap();
        drop(conn);
        let _app = test_app(&path);
        let _again = test_app(&path);
        let conn = Connection::open(&path).unwrap();
        for table in ["approvals", "choices"] {
            conn.query_row(
                &format!("SELECT answered_by FROM {table} LIMIT 1"),
                [],
                |_| Ok(()),
            )
            .or_else(|e| match e {
                rusqlite::Error::QueryReturnedNoRows => Ok(()),
                e => Err(e),
            })
            .unwrap();
        }
    }

    /// `bot-ada`'s approval cards in any chat (v0.2: a task's card stays
    /// in the task's own group).
    async fn ada_dm_cards(app: &Router) -> Vec<Value> {
        let (_, groups) = read_json(call(app, get("/api/groups")).await).await;
        let mut cards: Vec<Value> = Vec::new();
        for g in groups["groups"].as_array().unwrap() {
            for card in approvals_in(&events_of(app, g["id"].as_str().unwrap()).await) {
                if card["botId"] == "bot-ada" && !cards.iter().any(|c| c["id"] == card["id"]) {
                    cards.push(card);
                }
            }
        }
        cards
    }

    /// `approval_reminder` lines in `bot-ada`'s DM with its owner.
    async fn ada_dm_reminders(app: &Router) -> Vec<Value> {
        let (status, bro) =
            read_json(call(app, post("/api/bros/bot-ada/dm", json!({}))).await).await;
        assert!(status.is_success(), "{bro}");
        events_of(app, bro["dmGroupId"].as_str().unwrap()).await["events"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|e| e["type"] == "approval_reminder")
            .cloned()
            .collect()
    }

    fn approvals_in(events: &Value) -> Vec<Value> {
        events["events"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|e| e["type"] == "approval")
            .cloned()
            .collect()
    }

    fn task_state(db: &Path, task_id: &str) -> String {
        Connection::open(db)
            .unwrap()
            .query_row("SELECT state FROM tasks WHERE id = ?1", [task_id], |r| {
                r.get(0)
            })
            .unwrap()
    }

    #[tokio::test]
    async fn external_write_raises_an_approval_card_and_approve_resumes() {
        let path = temp_db();
        let volumes = temp_volumes();
        let app = app_on(&path, &volumes);
        let (group_id, task_id) =
            seed_task(&app, "审批闸", "给客户发周报\nrobroz-action:external").await;
        let mut fake = super::sandbox::FakeSandbox::new();
        run_once(&path, &volumes, &mut fake);
        assert_eq!(task_state(&path, &task_id), "blocked");

        assert_eq!(
            approvals_in(&events_of(&app, &group_id).await).len(),
            1,
            "v0.2: the card stays in the task's group"
        );
        let reminders = ada_dm_reminders(&app).await;
        assert_eq!(reminders.len(), 1, "the owner's DM gets a reminder line");
        assert_eq!(reminders[0]["groupId"], group_id.as_str());
        let cards = ada_dm_cards(&app).await;
        assert_eq!(cards.len(), 1, "one card per blocking line");
        assert_eq!(cards[0]["action"], "send");
        assert_eq!(cards[0]["summary"], "要对外写入：给客户发周报");
        assert_eq!(cards[0]["decision"], Value::Null);
        let assignee = statuses(&events_of(&app, &group_id).await)[0]["botId"].clone();
        assert_eq!(cards[0]["botId"], assignee);

        let (status, answered) = decide(&app, cards[0]["id"].as_str().unwrap(), "approve").await;
        assert_eq!(status, StatusCode::OK, "{answered}");
        assert_eq!(task_state(&path, &task_id), "queued");
        let hash = robroz_policy::action_hash("robroz-action:external");
        assert!(std::fs::read_to_string(takeover_file(&volumes, &task_id))
            .unwrap()
            .contains(&hash));

        let group_dir = run_once(&path, &volumes, &mut fake);
        assert_eq!(task_state(&path, &task_id), "done");
        assert!(
            statuses(&events_of(&app, &group_id).await)[0]
                .get("failure")
                .is_none(),
            "approved run is a normal done"
        );
        assert_eq!(
            std::fs::read_to_string(group_dir.join(format!("tasks/{task_id}/result.txt"))).unwrap(),
            "给客户发周报"
        );
        assert_eq!(
            ada_dm_cards(&app).await.len(),
            1,
            "no second card after approval"
        );
        assert_eq!(ada_dm_reminders(&app).await[0]["state"], "approved");
        let (status, body) = decide(&app, cards[0]["id"].as_str().unwrap(), "deny").await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        assert_eq!(body["reason"], "decided");
    }

    #[tokio::test]
    async fn deny_ends_the_task_without_a_result() {
        let path = temp_db();
        let volumes = temp_volumes();
        let app = app_on(&path, &volumes);
        let (group_id, task_id) =
            seed_task(&app, "审批闸", "删远端分支\nrobroz-action:external").await;
        let mut fake = super::sandbox::FakeSandbox::new();
        run_once(&path, &volumes, &mut fake);
        let card = ada_dm_cards(&app).await[0].clone();
        let (status, _) = decide(&app, card["id"].as_str().unwrap(), "deny").await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(task_state(&path, &task_id), "done");
        assert_eq!(
            statuses(&events_of(&app, &group_id).await)[0]["failure"],
            "你拒绝了：删远端分支"
        );
        let card = statuses(&events_of(&app, &group_id).await)[0].clone();
        assert_eq!(card["failureCode"], "denied");
        assert_eq!(card["failureDetail"], "删远端分支");
        assert!(
            !takeover_file(&volumes, &task_id).exists(),
            "deny writes no marker"
        );
        pump_db(&path, &volumes, &mut fake);
        assert!(fake.names().is_empty(), "denied task never starts again");
        assert!(deliveries(&events_of(&app, &group_id).await).is_empty());
        let (status, _) = resume(&app, &task_id).await;
        assert_eq!(status, StatusCode::CONFLICT, "nothing left to resume");
    }

    #[tokio::test]
    async fn blocked_status_says_whether_it_is_waiting_for_approval_or_takeover() {
        let path = temp_db();
        let volumes = temp_volumes();
        let app = app_on(&path, &volumes);
        let (group_id, external) =
            seed_task(&app, "等什么", "发周报\nrobroz-action:external").await;
        let mut fake = super::sandbox::FakeSandbox::new();

        let events = events_of(&app, &group_id).await;
        assert!(
            statuses(&events)[0].get("waitingFor").is_none(),
            "queued has no waitingFor"
        );

        run_once(&path, &volumes, &mut fake);
        assert_eq!(task_state(&path, &external), "blocked");
        let events = events_of(&app, &group_id).await;
        assert_eq!(statuses(&events)[0]["waitingFor"], "approval");

        let (_, captcha) = seed_task_in(&app, &group_id, "登录\nrobroz-action:captcha").await;
        run_once(&path, &volumes, &mut fake);
        assert_eq!(task_state(&path, &captcha), "blocked");
        let events = events_of(&app, &group_id).await;
        let st = statuses(&events);
        let of = |id: &str| st.iter().find(|s| s["taskId"] == id).copied().unwrap();
        assert_eq!(of(&external)["waitingFor"], "approval");
        assert_eq!(of(&captcha)["waitingFor"], "takeover");

        let cards = ada_dm_cards(&app).await;
        let (status, _) = decide(&app, cards[0]["id"].as_str().unwrap(), "approve").await;
        assert_eq!(status, StatusCode::OK);
        run_once(&path, &volumes, &mut fake);
        assert_eq!(task_state(&path, &external), "done");
        let events = events_of(&app, &group_id).await;
        let st = statuses(&events);
        let of = |id: &str| st.iter().find(|s| s["taskId"] == id).copied().unwrap();
        assert!(
            of(&external).get("waitingFor").is_none(),
            "done has no waitingFor"
        );
        assert_eq!(of(&captcha)["waitingFor"], "takeover");
    }

    #[tokio::test]
    async fn captcha_keeps_takeover_and_resume_closes_an_open_card() {
        let path = temp_db();
        let volumes = temp_volumes();
        let app = app_on(&path, &volumes);
        let (group_id, captcha) = seed_task(&app, "审批闸", "登录\nrobroz-action:captcha").await;
        let mut fake = super::sandbox::FakeSandbox::new();
        run_once(&path, &volumes, &mut fake);
        assert_eq!(task_state(&path, &captcha), "blocked");
        assert!(
            approvals_in(&events_of(&app, &group_id).await).is_empty(),
            "captcha needs a person, not a card"
        );

        let (_, external) = seed_task_in(&app, &group_id, "发帖\nrobroz-action:external").await;
        run_once(&path, &volumes, &mut fake);
        let (status, _) = resume(&app, &external).await;
        assert_eq!(status, StatusCode::OK);
        let cards = ada_dm_cards(&app).await;
        assert_eq!(cards.len(), 1);
        assert_eq!(
            cards[0]["decision"], "approved",
            "taking over answers the card"
        );
        let (status, body) = decide(&app, cards[0]["id"].as_str().unwrap(), "deny").await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        assert_eq!(body["reason"], "decided");
        assert_eq!(task_state(&path, &external), "queued");
    }

    // ---- bro proposals and confirm cards ----

    fn confirms_in(events: &Value) -> Vec<Value> {
        events["events"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|e| e["type"] == "confirm")
            .cloned()
            .collect()
    }

    fn memory_line(kind: &str, text: &str) -> String {
        format!("robroz-memory:{}", json!({ "kind": kind, "text": text }))
    }

    async fn memories_with(app: &Router, query: &str) -> Vec<Value> {
        let (status, body) =
            read_json(call(app, get(&format!("/api/memories{query}"))).await).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        body["memories"].as_array().unwrap().clone()
    }

    fn delete_req(uri: &str) -> Request<Body> {
        Request::builder()
            .method("DELETE")
            .uri(uri)
            .body(Body::empty())
            .unwrap()
    }

    #[tokio::test]
    async fn proposal_raises_a_confirm_card_and_approve_keeps_it() {
        let path = temp_db();
        let volumes = temp_volumes();
        let app = app_on(&path, &volumes);
        let prompt = format!("{}\n写周报", memory_line("habit", "周报用中文"));
        let (group_id, task_id) = seed_task(&app, "记忆", &prompt).await;
        let mut fake = super::sandbox::FakeSandbox::new();
        let group_dir = run_once(&path, &volumes, &mut fake);
        assert_eq!(task_state(&path, &task_id), "done");
        assert_eq!(
            std::fs::read_to_string(group_dir.join(format!("tasks/{task_id}/result.txt"))).unwrap(),
            "写周报"
        );
        assert!(
            !group_dir
                .join(format!("tasks/{task_id}/proposals.jsonl"))
                .exists(),
            "read once, then removed"
        );

        let cards = confirms_in(&events_of(&app, &group_id).await);
        assert_eq!(cards.len(), 1, "{cards:?}");
        let card = &cards[0];
        assert_eq!(card["subject"], "memory");
        assert_eq!(card["kind"], "habit");
        assert_eq!(card["text"], "周报用中文");
        assert_eq!(
            card["scope"], "bot:bot-ada",
            "defaults to the bro that ran it"
        );
        assert_eq!(card["taskId"], task_id.as_str());
        assert_eq!(card["botId"], "bot-ada");
        assert_eq!(card["botName"], "Ada");
        assert_eq!(card["decision"], Value::Null);
        assert_eq!(card["answeredAt"], Value::Null);
        assert!(card.get("slug").is_none() && card.get("title").is_none());
        assert!(
            approvals_in(&events_of(&app, &group_id).await).is_empty(),
            "not an approval card"
        );
        let card_id = card["id"].as_str().unwrap().to_string();

        let pending = memories_with(&app, "?status=pending").await;
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0]["source"], "bot");
        assert_eq!(pending[0]["id"], card["memoryId"]);
        assert_eq!(
            pending[0]["sourceTaskId"],
            task_id.as_str(),
            "a bro's proposal records the task that proposed it"
        );
        assert_eq!(
            pending[0]["confirmId"],
            card_id.as_str(),
            "the memory page answers through this card"
        );
        let memory_id = pending[0]["id"].as_str().unwrap().to_string();

        // Editing while pending shows on the card, and the card is sent again.
        let before = card["createdAt"].as_str().unwrap().to_string();
        let resp = call(
            &app,
            patch(
                &format!("/api/memories/{memory_id}"),
                json!({ "text": "周报一律用中文" }),
            ),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::OK);
        let since = format!("/api/groups/{group_id}/events?since={before}");
        let (_, fresh) = read_json(call(&app, get(&since)).await).await;
        assert_eq!(confirms_in(&fresh)[0]["text"], "周报一律用中文");

        let (status, answered) = read_json(
            call(
                &app,
                post(
                    &format!("/api/approvals/{card_id}/approve"),
                    json!({ "answeredBy": "Mac" }),
                ),
            )
            .await,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{answered}");
        assert_eq!(answered["type"], "confirm");
        assert_eq!(answered["decision"], "approved");
        assert_eq!(answered["answeredBy"], "Mac");
        let kept = memories_with(&app, "?status=kept").await;
        assert_eq!(kept.len(), 1);
        assert_eq!(kept[0]["text"], "周报一律用中文");
        assert!(
            kept[0].get("confirmId").is_none(),
            "answered: nothing left to confirm"
        );

        for verb in ["approve", "deny"] {
            let (status, _) = decide(&app, &card_id, verb).await;
            assert_eq!(status, StatusCode::CONFLICT, "only one answer");
        }
        assert_eq!(
            memories_with(&app, "?status=kept").await.len(),
            1,
            "still kept"
        );
        assert_eq!(
            confirms_in(&events_of(&app, &group_id).await)[0]["decision"],
            "approved"
        );
    }

    #[tokio::test]
    async fn deny_rejects_and_a_repeat_raises_no_new_card() {
        let path = temp_db();
        let volumes = temp_volumes();
        let app = app_on(&path, &volumes);
        let prompt = format!(
            "{}\n{}\n写周报",
            memory_line("habit", "周报用中文"),
            memory_line("project", "robroz 用 Rust")
        );
        let (group_id, _) = seed_task(&app, "记忆", &prompt).await;
        let mut fake = super::sandbox::FakeSandbox::new();
        run_once(&path, &volumes, &mut fake);
        let cards = confirms_in(&events_of(&app, &group_id).await);
        assert_eq!(cards.len(), 2);
        let card = |text: &str| {
            cards.iter().find(|c| c["text"] == text).unwrap()["id"]
                .as_str()
                .unwrap()
                .to_string()
        };
        let (status, denied) = decide(&app, &card("周报用中文"), "deny").await;
        assert_eq!(status, StatusCode::OK, "{denied}");
        assert_eq!(denied["decision"], "denied");
        let (status, _) = decide(&app, &card("robroz 用 Rust"), "approve").await;
        assert_eq!(status, StatusCode::OK);

        let rejected = memories_with(&app, "?status=rejected").await;
        assert_eq!(rejected.len(), 1);
        assert_eq!(rejected[0]["text"], "周报用中文");
        assert!(
            memories_with(&app, "")
                .await
                .iter()
                .all(|m| m["text"] != "周报用中文"),
            "rejected is not in use"
        );

        // Same scope, kind and text (spaces aside), rejected or kept: no new card.
        let again = format!(
            "{}\n{}\n又写周报",
            memory_line("habit", "  周报用中文 "),
            memory_line("project", "robroz  用 Rust")
        );
        let (_, second) = seed_task_in(&app, &group_id, &again).await;
        run_once(&path, &volumes, &mut fake);
        assert_eq!(task_state(&path, &second), "done");
        assert_eq!(
            confirms_in(&events_of(&app, &group_id).await).len(),
            2,
            "no new card"
        );
        // Another kind is another memory.
        let other = format!("{}\n再写", memory_line("profile", "周报用中文"));
        seed_task_in(&app, &group_id, &other).await;
        run_once(&path, &volumes, &mut fake);
        assert_eq!(confirms_in(&events_of(&app, &group_id).await).len(), 3);
    }

    #[tokio::test]
    async fn bad_proposal_lines_are_skipped_and_one_task_is_capped() {
        let path = temp_db();
        let volumes = temp_volumes();
        let app = app_on(&path, &volumes);
        let lines = [
            "robroz-memory:不是 json".to_string(),
            r#"robroz-memory:{"kind":"mood","text":"x"}"#.to_string(),
            r#"robroz-memory:{"kind":"habit","text":"   "}"#.to_string(),
            r#"robroz-memory:{"kind":"habit"}"#.to_string(),
            r#"robroz-memory:{"kind":"habit","text":"x","scope":"bot:nobody"}"#.to_string(),
            r#"robroz-memory:{"kind":"habit","text":"x","scope":"group:g1"}"#.to_string(),
            format!(
                r#"robroz-memory:{{"kind":"habit","text":"{}"}}"#,
                "长".repeat(2001)
            ),
            r#"robroz-memory:{"kind":"profile","text":"叫 Panda","scope":"user"}"#.to_string(),
            "正文".to_string(),
        ];
        let (group_id, task_id) = seed_task(&app, "记忆", &lines.join("\n")).await;
        let mut fake = super::sandbox::FakeSandbox::new();
        let group_dir = run_once(&path, &volumes, &mut fake);
        assert_eq!(
            task_state(&path, &task_id),
            "done",
            "bad lines never fail the task"
        );
        assert_eq!(
            std::fs::read_to_string(group_dir.join(format!("tasks/{task_id}/result.txt"))).unwrap(),
            "正文"
        );
        let cards = confirms_in(&events_of(&app, &group_id).await);
        assert_eq!(cards.len(), 1, "{cards:?}");
        assert_eq!(
            cards[0]["scope"], "bot:bot-ada",
            "a bro's proposal with scope user lands in its own scope"
        );

        let many: Vec<String> = (0..25)
            .map(|i| memory_line("project", &format!("第 {i} 条")))
            .collect();
        seed_task_in(&app, &group_id, &format!("{}\n正文", many.join("\n"))).await;
        run_once(&path, &volumes, &mut fake);
        let cards = confirms_in(&events_of(&app, &group_id).await);
        assert_eq!(cards.len(), 1 + robroz_contract::PROPOSALS_PER_TASK_MAX);
        assert!(
            cards.iter().any(|c| c["text"] == "第 19 条")
                && !cards.iter().any(|c| c["text"] == "第 20 条"),
            "first 20 in order"
        );
    }

    #[tokio::test]
    async fn bro_proposal_naming_shared_lands_in_its_own_scope() {
        let path = temp_db();
        let volumes = temp_volumes();
        let app = app_on(&path, &volumes);
        let lines = [
            r#"robroz-memory:{"kind":"habit","text":"大家都记得","scope":"shared"}"#,
            "正文",
        ];
        let (group_id, _) = seed_task(
            &app,
            "记忆",
            &lines.join(
                "
",
            ),
        )
        .await;
        let mut fake = super::sandbox::FakeSandbox::new();
        run_once(&path, &volumes, &mut fake);
        let cards = confirms_in(&events_of(&app, &group_id).await);
        assert_eq!(cards.len(), 1, "{cards:?}");
        assert_eq!(
            cards[0]["scope"], "bot:bot-ada",
            "only a person writes shared memories"
        );
    }

    #[tokio::test]
    async fn model_reply_memory_line_raises_a_card_and_stays_out_of_the_result() {
        let path = temp_db();
        let volumes = temp_volumes();
        let app = test_app(&path);
        let (group_id, task_id) = seed_task(&app, "记忆", "写周报").await;
        let model = FakeModel::new(Ok(format!(
            "{}\n周报写好了",
            memory_line("habit", "周五交周报")
        )));
        let mut fake = super::sandbox::FakeSandbox::new();
        pump_with_model(&path, &volumes, &mut fake, &model);
        fake.finish(0);
        pump_with_model(&path, &volumes, &mut fake, &model);
        let result = volumes
            .join(&group_id)
            .join(format!("tasks/{task_id}/result.txt"));
        assert_eq!(
            std::fs::read_to_string(result).unwrap(),
            "周报写好了（写周报）"
        );
        let cards = confirms_in(&events_of(&app, &group_id).await);
        assert_eq!(cards.len(), 1);
        assert_eq!(cards[0]["text"], "周五交周报");
        assert_eq!(cards[0]["taskId"], task_id.as_str());

        // A run that did not get done proposes nothing.
        let failing = FakeModel::new(Err("模型服务返回 500".into()));
        seed_task_in(
            &app,
            &group_id,
            &format!("{}\n再写", memory_line("habit", "失败也想记")),
        )
        .await;
        pump_with_model(&path, &volumes, &mut fake, &failing);
        fake.finish(0);
        pump_with_model(&path, &volumes, &mut fake, &failing);
        assert_eq!(
            confirms_in(&events_of(&app, &group_id).await).len(),
            1,
            "failed run: no card"
        );
    }

    #[tokio::test]
    async fn forgetting_a_pending_memory_closes_its_card_and_patch_cannot_settle() {
        let path = temp_db();
        let volumes = temp_volumes();
        let app = app_on(&path, &volumes);
        let prompt = format!(
            "{}\n{}\n写",
            memory_line("habit", "A"),
            memory_line("habit", "B")
        );
        let (group_id, _) = seed_task(&app, "记忆", &prompt).await;
        let mut fake = super::sandbox::FakeSandbox::new();
        run_once(&path, &volumes, &mut fake);
        let pending = memories_with(&app, "?status=pending").await;
        assert_eq!(pending.len(), 2);
        let a = pending.iter().find(|m| m["text"] == "A").unwrap().clone();
        let b = pending.iter().find(|m| m["text"] == "B").unwrap().clone();

        // PATCH has no status: the body is "nothing to change", status stays pending.
        let resp = call(
            &app,
            patch(
                &format!("/api/memories/{}", b["id"].as_str().unwrap()),
                json!({ "status": "kept" }),
            ),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
        let resp = call(
            &app,
            patch(
                &format!("/api/memories/{}", b["id"].as_str().unwrap()),
                json!({ "status": "kept", "text": "B2" }),
            ),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::OK);
        let b_now = memories_with(&app, "?status=pending")
            .await
            .into_iter()
            .find(|m| m["id"] == b["id"])
            .unwrap();
        assert_eq!(
            (b_now["status"].clone(), b_now["text"].clone()),
            (json!("pending"), json!("B2"))
        );
        assert_eq!(b_now["confirmId"], b["confirmId"]);

        let resp = call(
            &app,
            delete_req(&format!("/api/memories/{}", a["id"].as_str().unwrap())),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::NO_CONTENT);
        let cards = confirms_in(&events_of(&app, &group_id).await);
        let closed = cards.iter().find(|c| c["memoryId"] == a["id"]).unwrap();
        assert_eq!(closed["decision"], "denied", "forgotten: closed as denied");
        assert_eq!(closed["answeredBy"], Value::Null);
        let (status, _) = decide(&app, a["confirmId"].as_str().unwrap(), "approve").await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert!(
            memories_with(&app, "?status=kept").await.is_empty(),
            "a forgotten one is never kept"
        );
        let open = cards.iter().find(|c| c["memoryId"] == b["id"]).unwrap();
        assert_eq!(open["decision"], Value::Null, "the other card is untouched");

        let (status, _) = decide(&app, "no-such-card", "approve").await;
        assert_eq!(status, StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn a_group_task_card_stays_in_the_group_and_both_streams_follow_it() {
        let path = temp_db();
        let volumes = temp_volumes();
        let app = app_on(&path, &volumes);
        let (group_id, task_id) =
            seed_task(&app, "审批闸", "给客户发周报\nrobroz-action:external").await;
        let mut fake = super::sandbox::FakeSandbox::new();
        run_once(&path, &volumes, &mut fake);

        // bot-ada was added by botId and had no DM: one is created for the reminder.
        let (_, bros) = read_json(call(&app, get("/api/bros")).await).await;
        let dm = bros["bros"]
            .as_array()
            .unwrap()
            .iter()
            .find(|b| b["id"] == "bot-ada")
            .unwrap()["dmGroupId"]
            .as_str()
            .unwrap()
            .to_string();
        assert_ne!(dm, group_id);

        let wait = std::time::Duration::from_millis(800);
        let mut group_stream = open_stream(&app, &group_id, None).await.into_body();
        let group_backlog = sse_take(&mut group_stream, 5, wait).await;
        let (_, _, card) = group_backlog
            .iter()
            .find(|(name, _, _)| name == "approval")
            .expect("card in the group stream");
        assert_eq!(card["taskId"], task_id.as_str());
        assert_eq!(card["ownerUserId"], robroz_contract::BOOTSTRAP_ADMIN_ID);
        assert_eq!(card["ownerName"], robroz_contract::BOOTSTRAP_ADMIN_NAME);
        let (_, _, status) = group_backlog
            .iter()
            .find(|(name, _, _)| name == "status")
            .unwrap();
        assert_eq!(status["waitingFor"], "approval");
        assert!(
            status.get("progress").is_none(),
            "no 「已发到主人私聊」 notice any more: {status}"
        );
        assert!(group_backlog
            .iter()
            .all(|(name, _, _)| name != "approval_reminder"));

        let mut dm_stream = open_stream(&app, &dm, None).await.into_body();
        let dm_backlog = sse_take(&mut dm_stream, 5, wait).await;
        assert!(
            dm_backlog.iter().all(|(name, _, _)| name != "approval"),
            "no actionable card in the DM: {dm_backlog:?}"
        );
        let (_, _, reminder) = dm_backlog
            .iter()
            .find(|(name, _, _)| name == "approval_reminder")
            .expect("reminder in the DM stream");
        assert_eq!(
            reminder["id"],
            format!("reminder:{}", card["id"].as_str().unwrap())
        );
        assert_eq!(reminder["approvalId"], card["id"]);
        assert_eq!(reminder["groupId"], group_id.as_str());
        assert_eq!(reminder["groupName"], "审批闸");
        assert_eq!(reminder["botId"], "bot-ada");
        assert_eq!(reminder["botName"], "Ada");
        assert_eq!(reminder["ownerUserId"], robroz_contract::BOOTSTRAP_ADMIN_ID);
        assert_eq!(reminder["state"], "waiting");
        assert!(reminder.get("answeredAt").is_none());
        let (_, unread) =
            read_json(call(&app, get(&format!("/api/groups/{dm}/unread"))).await).await;
        assert_eq!(
            unread["unread"], 1,
            "the reminder counts in the DM: {unread}"
        );

        // Approve in the group: both streams push the change.
        let (status, _) = decide(&app, card["id"].as_str().unwrap(), "approve").await;
        assert_eq!(status, StatusCode::OK);
        let group_after = sse_take(&mut group_stream, 3, wait).await;
        assert!(
            group_after
                .iter()
                .any(|(name, _, e)| name == "approval" && e["decision"] == "approved"),
            "{group_after:?}"
        );
        let dm_after = sse_take(&mut dm_stream, 3, wait).await;
        let (_, _, updated) = dm_after
            .iter()
            .find(|(name, _, _)| name == "approval_reminder")
            .expect("reminder pushed again");
        assert_eq!(updated["id"], reminder["id"], "replaced in place");
        assert_eq!(updated["state"], "approved");
        assert!(updated["answeredAt"].is_string());

        assert_eq!(task_state(&path, &task_id), "queued");
        let group_dir = run_once(&path, &volumes, &mut fake);
        assert_eq!(
            group_dir,
            volumes.join(&group_id),
            "runs in the group's volume"
        );
        assert_eq!(task_state(&path, &task_id), "done");
        let events = events_of(&app, &group_id).await;
        assert_eq!(
            deliveries(&events).len(),
            1,
            "result is delivered in the group"
        );
    }

    #[tokio::test]
    async fn a_card_raised_in_a_dm_stays_in_that_dm() {
        let path = temp_db();
        let volumes = temp_volumes();
        let app = app_on(&path, &volumes);
        let (_, bro) =
            read_json(call(&app, post("/api/bros", json!({ "name": "bob" }))).await).await;
        let (bot, dm) = (
            bro["id"].as_str().unwrap().to_string(),
            bro["dmGroupId"].as_str().unwrap().to_string(),
        );
        let (status, task) = read_json(
            call(
                &app,
                post(
                    &format!("/api/groups/{dm}/tasks"),
                    json!({ "assigneeBotId": bot, "prompt": "发周报\nrobroz-action:external" }),
                ),
            )
            .await,
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{task}");
        let mut fake = super::sandbox::FakeSandbox::new();
        run_once(&path, &volumes, &mut fake);
        let events = events_of(&app, &dm).await;
        let cards = approvals_in(&events);
        assert_eq!(cards.len(), 1);
        assert_eq!(cards[0]["taskId"], task["id"]);
        let status = statuses(&events)[0];
        assert_eq!(status["waitingFor"], "approval");
        assert!(
            status.get("progress").is_none(),
            "no notice when the card is right here: {status}"
        );
        assert!(
            events["events"]
                .as_array()
                .unwrap()
                .iter()
                .all(|e| e["type"] != "approval_reminder"),
            "a DM task's card has no reminder: {events}"
        );
        let (_, bros) = read_json(call(&app, get("/api/bros")).await).await;
        assert_eq!(
            bros["bros"].as_array().unwrap().len(),
            1,
            "no extra DM or bro"
        );
    }

    #[tokio::test]
    async fn approval_cards_carry_the_task_id_when_a_task_raised_them() {
        let path = temp_db();
        let volumes = temp_volumes();
        let app = app_on(&path, &volumes);
        let (group_id, task_id) = seed_task(&app, "审批闸", "发周报\nrobroz-action:external").await;
        let mut fake = super::sandbox::FakeSandbox::new();
        run_once(&path, &volumes, &mut fake);
        let (status, posted) = post_approval(
            &app,
            &group_id,
            json!({ "botId": "bot-ada", "action": "send", "summary": "发邮件" }),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED);
        assert!(
            posted.get("taskId").is_none(),
            "a bot's own card has no task"
        );
        let cards = approvals_in(&events_of(&app, &group_id).await);
        assert_eq!(cards.len(), 2, "both cards stay in the group");
        assert!(cards.iter().any(|c| c["id"] == posted["id"]));
        assert_eq!(ada_dm_reminders(&app).await.len(), 2);
        let dm_cards = ada_dm_cards(&app).await;
        assert_eq!(dm_cards.len(), 2);
        let gated = dm_cards.iter().find(|c| c.get("taskId").is_some()).unwrap();
        assert_eq!(gated["taskId"], task_id.as_str());
        let (_, answered) = decide(&app, gated["id"].as_str().unwrap(), "approve").await;
        assert_eq!(answered["taskId"], task_id.as_str());
    }

    #[tokio::test]
    async fn stream_pushes_confirm_cards_and_their_answer() {
        let path = temp_db();
        let volumes = temp_volumes();
        let app = app_on(&path, &volumes);
        let (group_id, _) = seed_task(
            &app,
            "记忆",
            &format!("{}\n写", memory_line("habit", "周报用中文")),
        )
        .await;
        let mut fake = super::sandbox::FakeSandbox::new();
        run_once(&path, &volumes, &mut fake);

        let wait = std::time::Duration::from_secs(3);
        let mut body = open_stream(&app, &group_id, None).await.into_body();
        let backlog = sse_take(&mut body, 3, wait).await;
        assert_events_once(&backlog, &["status", "delivery", "confirm"]);
        let (_, _, card) = backlog
            .iter()
            .find(|(name, _, _)| name == "confirm")
            .unwrap();
        assert_eq!(card["text"], "周报用中文");
        assert!(card["taskId"].is_string());

        let (status, _) = decide(&app, card["id"].as_str().unwrap(), "deny").await;
        assert_eq!(status, StatusCode::OK);
        let pushed = sse_take(&mut body, 1, wait).await;
        assert_events_once(&pushed, &["confirm"]);
        assert_eq!(pushed[0].2["decision"], "denied");
    }

    fn skill_line(slug: &str, title: &str, instruction: &str) -> String {
        format!(
            "robroz-skill:{}",
            json!({ "slug": slug, "title": title, "instruction": instruction })
        )
    }

    async fn skills_with(app: &Router, query: &str) -> Vec<Value> {
        let (status, body) = read_json(call(app, get(&format!("/api/skills{query}"))).await).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        body["skills"].as_array().unwrap().clone()
    }

    async fn post_skill(
        app: &Router,
        scope: &str,
        slug: &str,
        title: &str,
        instruction: &str,
    ) -> Value {
        let (status, body) = read_json(
            call(app, post("/api/skills", json!({ "scope": scope, "slug": slug, "title": title, "instruction": instruction }))).await,
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
        body
    }

    #[tokio::test]
    async fn skill_proposal_raises_a_card_and_approve_keeps_it() {
        let path = temp_db();
        let volumes = temp_volumes();
        let app = app_on(&path, &volumes);
        let prompt = format!(
            "{}\n写周报",
            skill_line("weekly-report", "写周报", "先列三点")
        );
        let (group_id, task_id) = seed_task(&app, "技能", &prompt).await;
        let mut fake = super::sandbox::FakeSandbox::new();
        let group_dir = run_once(&path, &volumes, &mut fake);
        assert_eq!(task_state(&path, &task_id), "done");
        assert_eq!(
            std::fs::read_to_string(group_dir.join(format!("tasks/{task_id}/result.txt"))).unwrap(),
            "写周报"
        );
        assert!(!group_dir
            .join(format!("tasks/{task_id}/proposals.jsonl"))
            .exists());

        let cards = confirms_in(&events_of(&app, &group_id).await);
        assert_eq!(cards.len(), 1, "{cards:?}");
        let card = &cards[0];
        assert_eq!(card["subject"], "skill");
        assert_eq!(card["slug"], "weekly-report");
        assert_eq!(card["title"], "写周报");
        assert_eq!(card["instruction"], "先列三点");
        assert_eq!(card["scope"], "bot:bot-ada");
        assert_eq!(card["taskId"], task_id.as_str());
        assert!(card.get("memoryId").is_none());
        let pending = skills_with(&app, "?status=pending").await;
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0]["confirmId"], card["id"]);

        let (status, answered) = decide(&app, card["id"].as_str().unwrap(), "approve").await;
        assert_eq!(status, StatusCode::OK, "{answered}");
        assert_eq!(answered["decision"], "approved");
        assert_eq!(
            skills_with(&app, "?status=kept").await[0]["slug"],
            "weekly-report"
        );
        let (status, _) = decide(&app, card["id"].as_str().unwrap(), "deny").await;
        assert_eq!(status, StatusCode::CONFLICT);

        // Same slug is not proposed again, even after keep.
        seed_task_in(
            &app,
            &group_id,
            &format!(
                "{}\n再写",
                skill_line("weekly-report", "写周报", "先列三点")
            ),
        )
        .await;
        run_once(&path, &volumes, &mut fake);
        assert_eq!(
            confirms_in(&events_of(&app, &group_id).await).len(),
            1,
            "duplicate slug dropped"
        );
    }

    #[tokio::test]
    async fn skill_deny_and_forgetting_pending_close_the_card() {
        let path = temp_db();
        let volumes = temp_volumes();
        let app = app_on(&path, &volumes);
        let prompt = format!(
            "{}\n{}\n写",
            skill_line("keep-me", "留下", "留下说明"),
            skill_line("drop-me", "丢掉", "丢掉说明")
        );
        let (group_id, _) = seed_task(&app, "技能", &prompt).await;
        let mut fake = super::sandbox::FakeSandbox::new();
        run_once(&path, &volumes, &mut fake);
        let cards = confirms_in(&events_of(&app, &group_id).await);
        assert_eq!(cards.len(), 2);
        let drop = cards.iter().find(|c| c["slug"] == "drop-me").unwrap();
        let (status, denied) = decide(&app, drop["id"].as_str().unwrap(), "deny").await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(denied["decision"], "denied");
        assert_eq!(
            skills_with(&app, "?status=rejected").await[0]["slug"],
            "drop-me"
        );

        let resp = call(&app, delete_req("/api/skills/keep-me")).await;
        assert_eq!(resp.status(), StatusCode::NO_CONTENT);
        let closed = confirms_in(&events_of(&app, &group_id).await)
            .into_iter()
            .find(|c| c["slug"] == "keep-me")
            .unwrap();
        assert_eq!(closed["decision"], "denied");
        assert!(closed["answeredBy"].is_null());
        assert!(skills_with(&app, "")
            .await
            .iter()
            .all(|s| s["slug"] != "keep-me"));
    }

    #[tokio::test]
    async fn skill_and_memory_proposals_share_the_per_task_cap() {
        let path = temp_db();
        let volumes = temp_volumes();
        let app = app_on(&path, &volumes);
        let mut lines: Vec<String> = (0..12)
            .map(|i| memory_line("habit", &format!("记 {i}")))
            .collect();
        lines.extend((0..12).map(|i| skill_line(&format!("s-{i}"), &format!("技 {i}"), "说明")));
        lines.push("正文".into());
        let (group_id, _) = seed_task(&app, "技能", &lines.join("\n")).await;
        let mut fake = super::sandbox::FakeSandbox::new();
        run_once(&path, &volumes, &mut fake);
        let cards = confirms_in(&events_of(&app, &group_id).await);
        assert_eq!(cards.len(), robroz_contract::PROPOSALS_PER_TASK_MAX);
        assert!(
            cards.iter().any(|c| c["subject"] == "memory")
                && cards.iter().any(|c| c["subject"] == "skill")
        );
        assert!(
            !cards.iter().any(|c| c["slug"] == "s-8"),
            "memories first, then skills, cap 20"
        );
    }

    #[tokio::test]
    async fn kept_enabled_skills_are_injected_into_the_system_prompt() {
        let path = temp_db();
        let volumes = temp_volumes();
        let app = test_app(&path);
        let (group_id, _) = seed_task(&app, "技能注入", "先跑一次").await;
        let (status, _) = add_member(&app, &group_id, "bot-bob", "Bob").await;
        assert_eq!(status, StatusCode::CREATED);
        post_skill(&app, "user", "weekly-report", "写周报", "先列三点").await;
        post_skill(&app, "bot:bot-ada", "ada-notes", "Ada 笔记", "只给 Ada").await;
        post_skill(&app, "bot:bot-bob", "bob-notes", "Bob 笔记", "Ada 不该看到").await;
        post_skill(&app, "user", "unused", "未启用", "不该出现").await;

        let resp = call(
            &app,
            put(&format!("/api/groups/{group_id}/skills/weekly-report")),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::NO_CONTENT);
        let resp = call(
            &app,
            put(&format!("/api/groups/{group_id}/skills/ada-notes")),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::NO_CONTENT);
        let resp = call(
            &app,
            put(&format!("/api/groups/{group_id}/skills/bob-notes")),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::NO_CONTENT);
        // unused stays disabled

        let mut fake = super::sandbox::FakeSandbox::new();
        let (_, next) = seed_task_in(&app, &group_id, "再写周报").await;
        let model = FakeModel::new(Ok("周报写好了".into()));
        pump_with_model(&path, &volumes, &mut fake, &model);
        // Two queued tasks: "先跑一次" (older) and "再写周报". Pump starts both if
        // both are queued. Check the call for 再写周报.
        let seen = model.seen.lock().unwrap().clone();
        let section = seen
            .iter()
            .find(|(prompt, _)| prompt == "再写周报")
            .map(|(_, s)| s.clone())
            .or_else(|| seen.last().map(|(_, s)| s.clone()))
            .flatten()
            .expect("kept enabled skills go into the system prompt");
        assert!(section.contains("Your skills:"), "{section}");
        assert!(
            section.contains("### 写周报 (weekly-report)\n先列三点"),
            "{section}"
        );
        assert!(
            section.contains("### Ada 笔记 (ada-notes)\n只给 Ada"),
            "{section}"
        );
        assert!(
            !section.contains("Bob") && !section.contains("未启用") && !section.contains("unused"),
            "{section}"
        );
        let started = fake
            .containers
            .iter()
            .find(|c| c.task_id == next)
            .expect("second task started");
        assert_eq!(started.prompt, "再写周报");
    }

    #[test]
    fn confirm_columns_are_added_once() {
        let path = temp_db();
        let _app = test_app(&path);
        let _again = test_app(&path);
        let conn = Connection::open(&path).unwrap();
        conn.prepare("SELECT subject_kind, subject_id FROM approvals")
            .unwrap();
        conn.prepare("SELECT slug, title, instruction FROM skills")
            .unwrap();
    }

    // ---- group turns ----

    /// Answers from a script, in call order, and records every prompt.
    /// Turns of a bro-opened round (their prompt names the speaking bro) use
    /// their own script, `bro_answers`, and stay silent once it runs out.
    struct TurnModel {
        answers: std::sync::Mutex<Vec<Result<String, String>>>,
        prompts: std::sync::Mutex<Vec<String>>,
        bro_answers: std::sync::Mutex<Vec<String>>,
        bro_prompts: std::sync::Mutex<Vec<String>>,
    }

    impl TurnModel {
        fn new(answers: &[Result<&str, &str>]) -> Self {
            Self {
                answers: std::sync::Mutex::new(
                    answers
                        .iter()
                        .map(|a| a.map(str::to_string).map_err(str::to_string))
                        .collect(),
                ),
                prompts: std::sync::Mutex::new(Vec::new()),
                bro_answers: std::sync::Mutex::new(Vec::new()),
                bro_prompts: std::sync::Mutex::new(Vec::new()),
            }
        }

        fn with_bro_answers(self, answers: &[&str]) -> Self {
            *self.bro_answers.lock().unwrap() = answers.iter().map(|a| a.to_string()).collect();
            self
        }

        fn prompts(&self) -> Vec<String> {
            self.prompts.lock().unwrap().clone()
        }

        fn bro_prompts(&self) -> Vec<String> {
            self.bro_prompts.lock().unwrap().clone()
        }
    }

    impl robroz_model::Model for TurnModel {
        fn reply(&self, prompt: &str, _: Option<&str>) -> Result<String, robroz_model::ModelError> {
            if prompt.contains("just posted the reply") {
                self.bro_prompts.lock().unwrap().push(prompt.to_string());
                let mut answers = self.bro_answers.lock().unwrap();
                return Ok(if answers.is_empty() {
                    crate::turns::SILENT_REPLY.to_string()
                } else {
                    answers.remove(0)
                });
            }
            self.prompts.lock().unwrap().push(prompt.to_string());
            let mut answers = self.answers.lock().unwrap();
            assert!(!answers.is_empty(), "unexpected model call: {prompt}");
            answers.remove(0).map_err(robroz_model::ModelError::new)
        }
    }

    /// Pump, let every running container finish, repeat.
    fn run_rounds(
        db: &Path,
        volumes: &Path,
        fake: &mut super::sandbox::FakeSandbox,
        model: &TurnModel,
        passes: usize,
    ) {
        for _ in 0..passes {
            pump_with_model(db, volumes, fake, model);
            fake.finish(0);
        }
    }

    fn count(db: &Path, sql: &str) -> i64 {
        Connection::open(db)
            .unwrap()
            .query_row(sql, [], |r| r.get(0))
            .unwrap()
    }

    fn messages(events: &Value) -> usize {
        events["events"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|e| e["type"] == "message")
            .count()
    }

    async fn two_bro_group(app: &Router) -> String {
        let group = create_group(app, "研发").await["id"]
            .as_str()
            .unwrap()
            .to_string();
        add_member(app, &group, "b-ada", "Ada").await;
        add_member(app, &group, "b-bob", "Bob").await;
        group
    }

    #[tokio::test]
    async fn an_unaddressed_group_message_gives_every_bro_one_turn_and_silence_is_clean() {
        let path = temp_db();
        let volumes = temp_volumes();
        let app = app_on(&path, &volumes);
        let group = two_bro_group(&app).await;
        let (status, said) = say_in(&app, &group, "大家好，周会改到三点").await;
        assert_eq!(status, StatusCode::CREATED);
        assert!(
            said["task"].is_null(),
            "no one was named: Said.task stays null"
        );
        assert!(
            statuses(&events_of(&app, &group).await).is_empty(),
            "a turn is invisible until it speaks"
        );

        let model = TurnModel::new(&[Ok("收到，我三点到。"), Ok(" robroz-silent \n")]);
        let mut fake = super::sandbox::FakeSandbox::new();
        run_rounds(&path, &volumes, &mut fake, &model, 4);

        let prompts = model.prompts();
        assert_eq!(prompts.len(), 2, "both bros got exactly one turn");
        assert!(
            prompts[0].contains("大家好，周会改到三点")
                && prompts[0].contains(crate::turns::SILENT_REPLY)
        );
        assert!(
            prompts[1].contains("[Ada]\n收到，我三点到。"),
            "Bob sees Ada's reply: {}",
            prompts[1]
        );

        let events = events_of(&app, &group).await;
        assert_eq!(messages(&events), 1, "no message from the silent bro");
        let cards = statuses(&events);
        assert_eq!(cards.len(), 1, "only Ada's card: {cards:?}");
        assert_eq!(cards[0]["botId"], "b-ada");
        assert_eq!(cards[0]["state"], "done");
        assert_eq!(deliveries(&events).len(), 1, "Bob delivered nothing");
        let (_, unread) =
            read_json(call(&app, get(&format!("/api/groups/{group}/unread"))).await).await;
        assert_eq!(
            unread["unread"], 1,
            "only Ada's delivery is unread: {unread}"
        );
        assert_eq!(
            count(&path, "SELECT COUNT(*) FROM tasks WHERE assignee_bot_id = 'b-bob' AND state = 'done' AND turn_silent = 1 AND turn_hidden = 1"),
            1
        );

        // Bob already saw Ada's reply on his own turn, so it woke nobody;
        // his silence opens nothing either.
        run_rounds(&path, &volumes, &mut fake, &model, 3);
        assert!(model.bro_prompts().is_empty());
        assert_eq!(count(&path, "SELECT COUNT(*) FROM tasks"), 2);
        assert_eq!(count(&path, "SELECT COUNT(*) FROM turns"), 2);
    }

    #[tokio::test]
    async fn the_mentioned_bro_goes_first_then_the_rest_in_join_order() {
        let path = temp_db();
        let volumes = temp_volumes();
        let app = app_on(&path, &volumes);
        let group = two_bro_group(&app).await;
        add_member(&app, &group, "b-cara", "Cara").await;
        let (_, said) = say_in(&app, &group, "@Bob 看看这个报错").await;
        assert_eq!(said["task"]["assigneeBotId"], "b-bob");
        assert_eq!(
            said["task"]["prompt"], "看看这个报错",
            "the named bro's task is unchanged"
        );
        let events = events_of(&app, &group).await;
        let cards = statuses(&events);
        assert_eq!(cards.len(), 1);
        assert_eq!(
            cards[0]["state"], "queued",
            "the named bro's card shows at once, as before"
        );

        let model = TurnModel::new(&[Ok("是空指针。"), Ok("robroz-silent"), Ok("补充：第 3 行。")]);
        let mut fake = super::sandbox::FakeSandbox::new();
        run_rounds(&path, &volumes, &mut fake, &model, 6);

        let prompts = model.prompts();
        assert_eq!(prompts.len(), 3);
        assert_eq!(prompts[0], "看看这个报错", "Bob first, plain prompt");
        assert!(
            prompts[1].contains("[Bob]\n是空指针。"),
            "Ada next: {}",
            prompts[1]
        );
        assert!(
            prompts[2].contains("[Bob]\n是空指针。") && !prompts[2].contains("[Ada]"),
            "Cara last; Ada said nothing: {}",
            prompts[2]
        );

        let events = events_of(&app, &group).await;
        let bots: Vec<_> = statuses(&events)
            .iter()
            .map(|c| c["botId"].as_str().unwrap().to_string())
            .collect();
        assert_eq!(bots, vec!["b-bob", "b-cara"]);
        assert_eq!(deliveries(&events).len(), 2);
    }

    #[tokio::test]
    async fn a_failed_model_step_on_a_turn_stays_silent() {
        let path = temp_db();
        let volumes = temp_volumes();
        let app = app_on(&path, &volumes);
        let group = two_bro_group(&app).await;
        say_in(&app, &group, "有人在吗").await;
        let model = TurnModel::new(&[Err("超时"), Ok("在。")]);
        let mut fake = super::sandbox::FakeSandbox::new();
        run_rounds(&path, &volumes, &mut fake, &model, 4);
        let events = events_of(&app, &group).await;
        let cards = statuses(&events);
        assert_eq!(
            cards.len(),
            1,
            "no 「模型没回」 card from a turn: {cards:?}"
        );
        assert_eq!(cards[0]["botId"], "b-bob");
        assert_eq!(deliveries(&events).len(), 1);
    }

    #[tokio::test]
    async fn dms_and_direct_tasks_open_no_round() {
        let path = temp_db();
        let volumes = temp_volumes();
        let app = app_on(&path, &volumes);
        let (_, bro) = new_bro(&app, Some(json!({ "name": "小明" }))).await;
        let dm = bro["dmGroupId"].as_str().unwrap();
        let (_, said) = say_in(&app, dm, "整理周报").await;
        assert_eq!(said["task"]["prompt"], "整理周报");
        let group = two_bro_group(&app).await;
        let (status, _) = read_json(
            call(
                &app,
                post(
                    &format!("/api/groups/{group}/tasks"),
                    json!({ "assigneeBotId": "b-ada", "prompt": "写" }),
                ),
            )
            .await,
        )
        .await;
        assert_eq!(status, StatusCode::CREATED);
        assert_eq!(count(&path, "SELECT COUNT(*) FROM turns"), 0);
        assert_eq!(count(&path, "SELECT COUNT(*) FROM tasks"), 2);
    }

    // ---- follow-ups ----

    /// `/say` with `appendToTaskId`: the person pressed "append" on that card.
    async fn append_in(
        app: &Router,
        group_id: &str,
        body: &str,
        task_id: &str,
    ) -> (StatusCode, Value) {
        read_json(
            call(
                app,
                post(
                    &format!("/api/groups/{group_id}/say"),
                    json!({ "body": body, "appendToTaskId": task_id }),
                ),
            )
            .await,
        )
        .await
    }

    fn task_ids_of(db: &Path, bot: &str) -> Vec<String> {
        let conn = Connection::open(db).unwrap();
        let mut stmt = conn
            .prepare("SELECT id FROM tasks WHERE assignee_bot_id = ?1 AND turn_hidden = 0 ORDER BY created_at")
            .unwrap();
        let ids = stmt
            .query_map([bot], |r| r.get(0))
            .unwrap()
            .collect::<rusqlite::Result<Vec<String>>>()
            .unwrap();
        ids
    }

    #[tokio::test]
    async fn a_follow_up_joins_the_queued_task_and_its_first_step_sees_it() {
        let path = temp_db();
        let volumes = temp_volumes();
        let app = app_on(&path, &volumes);
        let group = two_bro_group(&app).await;
        let (_, first) = say_in(&app, &group, "@Ada 写周报").await;
        let id = first["task"]["id"].as_str().unwrap().to_string();
        assert!(
            first.get("appendedToTaskId").is_none(),
            "a new task: {first}"
        );

        let (status, said) = append_in(&app, &group, "@Ada 加上上周的数据", &id).await;
        assert_eq!(status, StatusCode::CREATED);
        assert_eq!(said["appendedToTaskId"], id.as_str());
        assert_eq!(
            said["task"]["id"],
            id.as_str(),
            "Said.task is the task it joined"
        );
        assert_eq!(said["task"]["state"], "queued");
        assert_eq!(said["task"]["prompt"], "写周报");
        assert_eq!(task_ids_of(&path, "b-ada"), vec![id.clone()], "no new task");
        assert_eq!(
            statuses(&events_of(&app, &group).await).len(),
            1,
            "still one card"
        );
        assert_eq!(
            messages(&events_of(&app, &group).await),
            2,
            "both messages are stored"
        );

        let model = TurnModel::new(&[
            Ok("周报写好了，含上周数据。"),
            Ok("robroz-silent"),
            Ok("robroz-silent"),
        ]);
        let mut fake = super::sandbox::FakeSandbox::new();
        run_rounds(&path, &volumes, &mut fake, &model, 6);
        let prompts = model.prompts();
        assert_eq!(
            prompts.len(),
            3,
            "Ada ran once, Bob had one turn per message: {prompts:?}"
        );
        assert_eq!(prompts[0], "写周报\n\nFollow-up:\n加上上周的数据");
        let events = events_of(&app, &group).await;
        let cards = statuses(&events);
        assert_eq!(cards.len(), 1, "{cards:?}");
        assert_eq!(cards[0]["state"], "done");
        assert_eq!(deliveries(&events).len(), 1);
    }

    #[tokio::test]
    async fn a_follow_up_to_a_running_task_gets_the_next_step_of_the_same_task() {
        let path = temp_db();
        let volumes = temp_volumes();
        let app = app_on(&path, &volumes);
        let group = two_bro_group(&app).await;
        let (_, first) = say_in(&app, &group, "@Ada 写周报").await;
        let id = first["task"]["id"].as_str().unwrap().to_string();
        let model = TurnModel::new(&[
            Ok("周报初稿。"),
            Ok("加好了：上周 12 单。"),
            Ok("robroz-silent"),
            Ok("robroz-silent"),
        ]);
        let mut fake = super::sandbox::FakeSandbox::new();
        pump_with_model(&path, &volumes, &mut fake, &model);
        assert_eq!(
            statuses(&events_of(&app, &group).await)[0]["state"],
            "running"
        );

        let (_, said) = append_in(&app, &group, "@Ada 加上上周的数据", &id).await;
        assert_eq!(said["appendedToTaskId"], id.as_str());
        assert_eq!(said["task"]["state"], "running");

        fake.finish(0);
        run_rounds(&path, &volumes, &mut fake, &model, 6);
        let prompts = model.prompts();
        assert_eq!(prompts.len(), 4, "{prompts:?}");
        assert_eq!(prompts[0], "写周报", "the running step kept its prompt");
        assert!(
            prompts[1].starts_with("写周报")
                && prompts[1].contains("Your reply to the last step")
                && prompts[1].contains("周报初稿。")
                && prompts[1].ends_with("Follow-up:\n加上上周的数据"),
            "the next step sees its reply and the follow-up: {}",
            prompts[1]
        );
        assert_eq!(
            task_ids_of(&path, "b-ada"),
            vec![id.clone()],
            "same task, no sibling"
        );
        let events = events_of(&app, &group).await;
        let cards = statuses(&events);
        assert_eq!(cards.len(), 1, "one card: {cards:?}");
        assert_eq!(cards[0]["state"], "done");
        assert_eq!(deliveries(&events).len(), 2, "one reply per step");
        assert_eq!(
            count(&path, "SELECT COUNT(*) FROM follow_ups WHERE folded = 0"),
            0
        );
    }

    /// PR-C3: a follow-up round gets its own `startedAt` (the requeue clears
    /// it, the next claim sets it again); the card's `createdAt` stays.
    #[tokio::test]
    async fn started_at_restarts_for_a_follow_up_round() {
        let path = temp_db();
        let volumes = temp_volumes();
        let app = app_on(&path, &volumes);
        let group = two_bro_group(&app).await;
        let (_, first) = say_in(&app, &group, "@Ada 写周报").await;
        let id = first["task"]["id"].as_str().unwrap().to_string();
        let model = TurnModel::new(&[
            Ok("周报初稿。"),
            Ok("加好了：上周 12 单。"),
            Ok("robroz-silent"),
            Ok("robroz-silent"),
        ]);
        let mut fake = super::sandbox::FakeSandbox::new();
        pump_with_model(&path, &volumes, &mut fake, &model);
        let card = |events: &Value| -> Value {
            statuses(events)
                .into_iter()
                .find(|c| c["id"] == id.as_str())
                .unwrap()
                .clone()
        };
        let running = card(&events_of(&app, &group).await);
        assert_eq!(running["state"], "running");
        let first_start = running["startedAt"].as_str().unwrap().to_string();
        let created_at = running["createdAt"].clone();

        let (_, said) = append_in(&app, &group, "@Ada 加上上周的数据", &id).await;
        assert_eq!(said["appendedToTaskId"], id.as_str());
        fake.finish(0);
        run_rounds(&path, &volumes, &mut fake, &model, 6);
        let done = card(&events_of(&app, &group).await);
        assert_eq!(done["state"], "done");
        assert_eq!(done["createdAt"], created_at, "same card, same createdAt");
        let second_start = done["startedAt"].as_str().unwrap();
        assert!(
            second_start > first_start.as_str(),
            "the second round has its own start: {first_start} then {second_start}"
        );
    }

    #[tokio::test]
    async fn a_follow_up_to_a_blocked_task_waits_and_a_done_task_takes_none() {
        let path = temp_db();
        let volumes = temp_volumes();
        let app = app_on(&path, &volumes);
        let group = two_bro_group(&app).await;
        let (_, first) = say_in(&app, &group, "@Ada 发邮件").await;
        let id = first["task"]["id"].as_str().unwrap().to_string();
        Connection::open(&path)
            .unwrap()
            .execute("UPDATE tasks SET state = 'blocked' WHERE id = ?1", [&id])
            .unwrap();
        let (_, said) = append_in(&app, &group, "@Ada 抄送老王", &id).await;
        assert_eq!(said["appendedToTaskId"], id.as_str());
        assert_eq!(said["task"]["state"], "blocked", "not a resume");
        assert_eq!(task_ids_of(&path, "b-ada"), vec![id.clone()]);

        Connection::open(&path)
            .unwrap()
            .execute("UPDATE tasks SET state = 'done' WHERE id = ?1", [&id])
            .unwrap();
        let (status, said) = append_in(&app, &group, "@Ada 再发一封", &id).await;
        assert_eq!(
            status,
            StatusCode::CONFLICT,
            "a done task is not open: {said}"
        );
        assert_eq!(said["code"], "append_target_closed");
        assert_eq!(
            messages(&events_of(&app, &group).await),
            2,
            "nothing stored"
        );
        let (_, said) = say_in(&app, &group, "@Ada 再发一封").await;
        assert!(said.get("appendedToTaskId").is_none(), "{said}");
        assert_ne!(said["task"]["id"], id.as_str());
        assert_eq!(task_ids_of(&path, "b-ada").len(), 2);
    }

    #[tokio::test]
    async fn a_dm_follow_up_joins_the_open_task_and_other_bros_never_do() {
        let path = temp_db();
        let volumes = temp_volumes();
        let app = app_on(&path, &volumes);
        let (_, bro) = new_bro(&app, Some(json!({ "name": "小明" }))).await;
        let bot = bro["id"].as_str().unwrap().to_string();
        let dm = bro["dmGroupId"].as_str().unwrap();
        let (_, first) = say_in(&app, dm, "整理周报").await;
        let id = first["task"]["id"].as_str().unwrap().to_string();
        let (_, said) = append_in(&app, dm, "再加一段", &id).await;
        assert_eq!(
            said["appendedToTaskId"],
            id.as_str(),
            "a DM follow-up joins too: {said}"
        );
        assert_eq!(said["task"]["id"], id.as_str());
        assert_eq!(task_ids_of(&path, &bot), vec![id.clone()]);
        Connection::open(&path)
            .unwrap()
            .execute("UPDATE tasks SET state = 'done' WHERE id = ?1", [&id])
            .unwrap();
        let (status, said) = append_in(&app, dm, "下周的也整理", &id).await;
        assert_eq!(status, StatusCode::CONFLICT, "done is not open: {said}");
        assert_eq!(said["code"], "append_target_closed");
        let (_, said) = say_in(&app, dm, "下周的也整理").await;
        assert!(said.get("appendedToTaskId").is_none(), "{said}");
        assert_eq!(task_ids_of(&path, &bot).len(), 2);

        let group = two_bro_group(&app).await;
        let (_, ada) = say_in(&app, &group, "@Ada 写周报").await;
        let ada_task = ada["task"]["id"].as_str().unwrap();
        // "Append" on Ada's card with `@Bob`: the target task's bro (Ada)
        // still wins; the name is ignored for routing.
        let ada_tasks = task_ids_of(&path, "b-ada");
        let bob_tasks = task_ids_of(&path, "b-bob");
        let (status, said) = append_in(&app, &group, "@Bob 你看看", ada_task).await;
        assert_eq!(status, StatusCode::CREATED, "{said}");
        assert_eq!(said["appendedToTaskId"], ada_task, "{said}");
        assert_eq!(said["task"]["id"], ada_task);
        assert_eq!(said["task"]["assigneeBotId"], "b-ada");
        assert_eq!(task_ids_of(&path, "b-ada"), ada_tasks);
        assert_eq!(task_ids_of(&path, "b-bob"), bob_tasks);
        // Another group's task is not this group's.
        let (status, _) = append_in(&app, dm, "再加一段", ada_task).await;
        assert_eq!(status, StatusCode::CONFLICT);
        let (_, said) = say_in(&app, &group, "@Bob 你看看").await;
        assert!(
            said.get("appendedToTaskId").is_none(),
            "only that bro's own task: {said}"
        );
        assert_eq!(said["task"]["assigneeBotId"], "b-bob");
        let (_, said) = say_in(&app, &group, "大家看看").await;
        assert!(
            said["task"].is_null(),
            "an unaddressed message is not a follow-up"
        );
        assert_eq!(
            count(&path, "SELECT COUNT(*) FROM follow_ups"),
            2,
            "the DM one and the append on Ada's task"
        );
    }

    // ---- busy-time queue (#227) ----

    fn queue_cards(events: &Value) -> Vec<Value> {
        events["events"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|e| e["type"] == "queue")
            .cloned()
            .collect()
    }

    fn queue_card(events: &Value, id: &str) -> Value {
        queue_cards(events)
            .into_iter()
            .find(|c| c["id"] == id)
            .unwrap_or_else(|| panic!("no card {id}: {events}"))
    }

    fn drain_queue(db: &Path) -> Vec<String> {
        let conn = Connection::open(db).unwrap();
        crate::queue::drain(&conn, &super::now_rfc3339()).unwrap()
    }

    fn finish_task(db: &Path, id: &str) {
        Connection::open(db)
            .unwrap()
            .execute("UPDATE tasks SET state = 'done' WHERE id = ?1", [id])
            .unwrap();
    }

    async fn remove_queued(app: &Router, id: &str) -> (StatusCode, Value) {
        read_json(call(app, post(&format!("/api/queue/{id}/remove"), json!({}))).await).await
    }

    #[tokio::test]
    async fn a_line_for_a_busy_bro_waits_in_its_queue_and_leaves_it_in_order() {
        let path = temp_db();
        let volumes = temp_volumes();
        let app = app_on(&path, &volumes);
        let group = two_bro_group(&app).await;
        let (_, first) = say_in(&app, &group, "@Ada 写周报").await;
        let first_task = first["task"]["id"].as_str().unwrap().to_string();

        let (status, second) = say_in(&app, &group, "@Ada 第二件").await;
        assert_eq!(status, StatusCode::CREATED, "{second}");
        assert!(second["task"].is_null(), "no task while queued: {second}");
        assert!(
            second.get("appendedToTaskId").is_none(),
            "not a follow-up: {second}"
        );
        let second_id = second["message"]["id"].as_str().unwrap().to_string();
        let second_card = format!("queue:{second_id}");
        assert_eq!(second["queueId"], second_card.as_str());
        let (_, third) = say_in(&app, &group, "@Ada 第三件").await;
        let third_card = third["queueId"].as_str().unwrap().to_string();

        // Another bro is not held up by Ada's queue.
        let (_, bob) = say_in(&app, &group, "@Bob 看看").await;
        assert!(bob["task"].is_object(), "{bob}");
        assert!(bob.get("queueId").is_none(), "{bob}");

        let events = events_of(&app, &group).await;
        let card = queue_card(&events, &second_card);
        assert_eq!(card["state"], "queued");
        assert_eq!(card["position"], 1);
        assert_eq!(card["botId"], "b-ada");
        assert_eq!(card["botName"], "Ada");
        assert_eq!(card["messageId"], second_id.as_str());
        assert!(
            card.get("taskId").is_none() && card.get("resolvedAt").is_none(),
            "{card}"
        );
        assert_eq!(queue_card(&events, &third_card)["position"], 2);
        assert_eq!(messages(&events), 4, "every line is still a message");
        assert_eq!(task_ids_of(&path, "b-ada"), vec![first_task.clone()]);
        assert_eq!(
            count(
                &path,
                &format!("SELECT COUNT(*) FROM turns WHERE message_id = '{second_id}'")
            ),
            0,
            "the round opens when the line leaves the queue"
        );
        assert!(
            count(
                &path,
                "SELECT COUNT(*) FROM group_changes WHERE card_id LIKE 'queue:%'"
            ) >= 2,
            "queue cards are on the live stream"
        );

        // Still busy: nothing leaves.
        assert!(drain_queue(&path).is_empty());

        // Free, but lines still wait: a new one goes behind them.
        finish_task(&path, &first_task);
        let (_, fourth) = say_in(&app, &group, "@Ada 第四件").await;
        let fourth_card = fourth["queueId"].as_str().unwrap().to_string();
        assert_eq!(
            queue_card(&events_of(&app, &group).await, &fourth_card)["position"],
            3
        );

        // The oldest line goes first; the rest move up.
        let started = drain_queue(&path);
        assert_eq!(started.len(), 1, "one line per free bro");
        let events = events_of(&app, &group).await;
        let card = queue_card(&events, &second_card);
        assert_eq!(card["state"], "dequeued");
        assert_eq!(card["taskId"], started[0].as_str());
        assert!(
            card["resolvedAt"].is_string() && card.get("position").is_none(),
            "{card}"
        );
        assert_eq!(queue_card(&events, &third_card)["position"], 1);
        assert_eq!(queue_card(&events, &fourth_card)["position"], 2);
        let task = statuses(&events)
            .into_iter()
            .find(|c| c["id"] == started[0].as_str())
            .cloned()
            .unwrap();
        assert_eq!(task["state"], "queued");
        assert_eq!(task["botId"], "b-ada");
        assert_eq!(
            count(
                &path,
                &format!(
                    "SELECT COUNT(*) FROM turns WHERE message_id = '{second_id}' AND task_id = '{}'",
                    started[0]
                )
            ),
            1,
            "its round opens with Ada's task first"
        );
        let prompt: String = Connection::open(&path)
            .unwrap()
            .query_row(
                "SELECT prompt FROM tasks WHERE id = ?1",
                [&started[0]],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(prompt, "第二件", "the mention is stripped as usual");

        // Ada is busy with it again; the next waits for it.
        assert!(drain_queue(&path).is_empty());
        finish_task(&path, &started[0]);
        let next = drain_queue(&path);
        let events = events_of(&app, &group).await;
        assert_eq!(queue_card(&events, &third_card)["taskId"], next[0].as_str());
        assert_eq!(queue_card(&events, &fourth_card)["position"], 1);
    }

    #[tokio::test]
    async fn a_queued_dm_line_runs_after_the_task_before_it() {
        let path = temp_db();
        let volumes = temp_volumes();
        let app = app_on(&path, &volumes);
        let (_, bro) = new_bro(&app, Some(json!({ "name": "小明" }))).await;
        let dm = bro["dmGroupId"].as_str().unwrap();
        let (_, first) = say_in(&app, dm, "整理周报").await;
        let (_, second) = say_in(&app, dm, "再写个月报").await;
        let queue_id = second["queueId"].as_str().unwrap().to_string();

        let model = TurnModel::new(&[Ok("周报好了。"), Ok("月报好了。")]);
        let mut fake = super::sandbox::FakeSandbox::new();
        run_rounds(&path, &volumes, &mut fake, &model, 6);
        assert_eq!(
            model.prompts(),
            vec!["整理周报", "再写个月报"],
            "in order, one at a time"
        );
        let events = events_of(&app, dm).await;
        let cards = statuses(&events);
        assert_eq!(cards.len(), 2);
        assert!(cards.iter().all(|c| c["state"] == "done"), "{cards:?}");
        let card = queue_card(&events, &queue_id);
        assert_eq!(card["state"], "dequeued");
        assert_ne!(card["taskId"], first["task"]["id"]);
        assert_eq!(deliveries(&events).len(), 2);
    }

    #[tokio::test]
    async fn removing_a_queued_line_answers_with_its_card_and_refuses_twice() {
        let path = temp_db();
        let volumes = temp_volumes();
        let app = app_on(&path, &volumes);
        let group = two_bro_group(&app).await;
        let (_, first) = say_in(&app, &group, "@Ada 写周报").await;
        let first_task = first["task"]["id"].as_str().unwrap().to_string();
        let a = say_in(&app, &group, "@Ada 甲").await.1["queueId"]
            .as_str()
            .unwrap()
            .to_string();
        let b = say_in(&app, &group, "@Ada 乙").await.1["queueId"]
            .as_str()
            .unwrap()
            .to_string();

        let (status, card) = remove_queued(&app, &a).await;
        assert_eq!(status, StatusCode::OK, "{card}");
        assert_eq!(card["type"], "queue");
        assert_eq!(card["id"], a.as_str());
        assert_eq!(card["state"], "removed");
        assert!(card["resolvedAt"].is_string(), "{card}");
        assert!(
            card.get("position").is_none() && card.get("taskId").is_none(),
            "{card}"
        );
        assert_eq!(
            queue_card(&events_of(&app, &group).await, &b)["position"],
            1
        );

        let (status, body) = remove_queued(&app, &a).await;
        assert_eq!(status, StatusCode::CONFLICT, "{body}");
        assert_eq!(body["code"], "queue_item_not_queued");
        for unknown in ["queue:nope", "nope"] {
            let (status, body) = remove_queued(&app, unknown).await;
            assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
            assert_eq!(body["code"], "queue_item_not_found");
        }

        // The removed line never runs; the one behind it does.
        finish_task(&path, &first_task);
        let started = drain_queue(&path);
        assert_eq!(started.len(), 1);
        let events = events_of(&app, &group).await;
        assert_eq!(queue_card(&events, &a)["state"], "removed");
        assert_eq!(queue_card(&events, &b)["taskId"], started[0].as_str());
        // Already sent: no longer removable.
        let (status, body) = remove_queued(&app, &b).await;
        assert_eq!(status, StatusCode::CONFLICT, "{body}");
        assert_eq!(body["code"], "queue_item_not_queued");

        // Deleting the group drops its queue.
        let status = call(
            &app,
            Request::builder()
                .method("DELETE")
                .uri(format!("/api/groups/{group}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .status();
        assert!(status.is_success());
        assert_eq!(count(&path, "SELECT COUNT(*) FROM queued_messages"), 0);
        let (status, _) = remove_queued(&app, &b).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn append_joins_a_busy_bro_task_instead_of_queueing() {
        let path = temp_db();
        let volumes = temp_volumes();
        let app = app_on(&path, &volumes);
        let group = two_bro_group(&app).await;
        let (_, first) = say_in(&app, &group, "@Ada 写周报").await;
        let id = first["task"]["id"].as_str().unwrap().to_string();
        // Without a name: "append" alone picks the bro.
        let (status, said) = append_in(&app, &group, "加上上周的数据", &id).await;
        assert_eq!(status, StatusCode::CREATED, "{said}");
        assert_eq!(said["appendedToTaskId"], id.as_str());
        assert_eq!(said["task"]["assigneeBotId"], "b-ada");
        assert!(said.get("queueId").is_none(), "{said}");
        assert!(queue_cards(&events_of(&app, &group).await).is_empty());
        let body: String = Connection::open(&path)
            .unwrap()
            .query_row(
                "SELECT body FROM follow_ups WHERE task_id = ?1",
                [&id],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(body, "加上上周的数据");
        let (status, said) = append_in(&app, &group, "加上上周的数据", "no-such-task").await;
        assert_eq!(status, StatusCode::CONFLICT, "{said}");
        assert_eq!(said["code"], "append_target_closed");
    }

    #[tokio::test]
    async fn a_turn_waits_while_its_bro_still_runs_a_task_in_the_group() {
        let path = temp_db();
        let volumes = temp_volumes();
        let app = app_on(&path, &volumes);
        let group = two_bro_group(&app).await;
        say_in(&app, &group, "@Ada 写周报").await;
        let model = TurnModel::new(&[
            Ok("周报初稿。"),
            Ok("robroz-silent"),
            Ok("robroz-silent"),
            Ok("robroz-silent"),
        ]);
        let mut fake = super::sandbox::FakeSandbox::new();
        pump_with_model(&path, &volumes, &mut fake, &model);
        let (_, said) = say_in(&app, &group, "大家看看").await;
        assert!(said["task"].is_null());
        for _ in 0..3 {
            pump_with_model(&path, &volumes, &mut fake, &model);
        }
        assert_eq!(
            count(
                &path,
                "SELECT COUNT(*) FROM tasks WHERE assignee_bot_id = 'b-ada'"
            ),
            1,
            "no hidden turn for Ada while her task runs"
        );
        assert_eq!(
            count(&path, "SELECT COUNT(*) FROM tasks"),
            1,
            "Bob waits behind Ada's turn"
        );
        assert_eq!(model.prompts().len(), 1);

        fake.finish(0);
        run_rounds(&path, &volumes, &mut fake, &model, 6);
        assert_eq!(model.prompts().len(), 4, "{:?}", model.prompts());
        assert_eq!(
            count(
                &path,
                "SELECT COUNT(*) FROM tasks WHERE assignee_bot_id = 'b-ada' AND turn_hidden = 1"
            ),
            1,
            "Ada's turn ran after her task left running"
        );
        let conn = Connection::open(&path).unwrap();
        let (task_done, turn_created): (String, String) = conn
            .query_row(
                "SELECT (SELECT updated_at FROM tasks WHERE assignee_bot_id = 'b-ada' AND turn_hidden = 0),
                        (SELECT created_at FROM tasks WHERE assignee_bot_id = 'b-ada' AND turn_hidden = 1)",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert!(turn_created >= task_done, "{turn_created} < {task_done}");
    }

    // ---- bros wake bros ----

    fn depths(db: &Path) -> Vec<(i64, String)> {
        let conn = Connection::open(db).unwrap();
        let mut stmt = conn
            .prepare("SELECT depth, bot_id FROM turns ORDER BY depth, created_at, position")
            .unwrap();
        let rows = stmt
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap()
            .collect::<rusqlite::Result<Vec<(i64, String)>>>()
            .unwrap();
        rows
    }

    #[tokio::test]
    async fn a_bro_reply_wakes_the_other_bros_one_level_deeper_until_the_cap() {
        let path = temp_db();
        let volumes = temp_volumes();
        let app = app_on(&path, &volumes);
        let group = two_bro_group(&app).await;
        say_in(&app, &group, "讨论一下用哪个数据库").await;
        let model = TurnModel::new(&[Ok("我投 SQLite。"), Ok("我投 Postgres。")])
            .with_bro_answers(&["@Bob 单机够用，SQLite 更省事。", "那就 SQLite，我同意。"]);
        let mut fake = super::sandbox::FakeSandbox::new();
        run_rounds(&path, &volumes, &mut fake, &model, 12);

        assert_eq!(
            depths(&path),
            vec![
                (0, "b-ada".to_string()),
                (0, "b-bob".to_string()),
                (1, "b-ada".to_string()),
                (2, "b-bob".to_string()),
            ],
            "each reply wakes only the other bro, one level deeper, and depth {} is the last",
            crate::turns::MAX_BRO_DEPTH
        );
        let bro = model.bro_prompts();
        assert_eq!(bro.len(), 2, "{bro:?}");
        assert!(
            bro[0].contains("bro \"Bob\"") && bro[0].contains("我投 Postgres。"),
            "{}",
            bro[0]
        );
        assert!(
            bro[1].contains("bro \"Ada\"") && bro[1].contains("单机够用"),
            "{}",
            bro[1]
        );
        assert_eq!(model.prompts().len(), 2, "round 0 ran once per bro");
        let events = events_of(&app, &group).await;
        assert_eq!(
            deliveries(&events).len(),
            4,
            "the depth-2 reply is delivered and wakes nobody"
        );
        assert_eq!(messages(&events), 1);

        // Nothing else opens later.
        run_rounds(&path, &volumes, &mut fake, &model, 3);
        assert_eq!(depths(&path).len(), 4);
    }

    /// #228: a bro's reply that names another bro hands the work off. The
    /// chip appears once the named bro speaks, follows its task, and its
    /// transcript holds the ask and the answer.
    #[tokio::test]
    async fn a_bro_naming_another_bro_hands_off_with_a_chip_and_a_transcript() {
        let path = temp_db();
        let volumes = temp_volumes();
        let app = app_on(&path, &volumes);
        let group = two_bro_group(&app).await;
        say_in(&app, &group, "讨论一下用哪个数据库").await;
        let model = TurnModel::new(&[Ok("我投 SQLite。"), Ok("我投 Postgres。")])
            .with_bro_answers(&["@Bob 单机够用，SQLite 更省事。", "那就 SQLite，我同意。"]);
        let mut fake = super::sandbox::FakeSandbox::new();
        run_rounds(&path, &volumes, &mut fake, &model, 12);

        let events = events_of(&app, &group).await;
        let chips: Vec<&Value> = events["events"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|e| e["type"] == "handoff")
            .collect();
        assert_eq!(chips.len(), 1, "only Ada's reply names someone: {events}");
        let chip = chips[0];
        assert_eq!(chip["via"], "bro");
        assert_eq!(chip["fromBotId"], "b-ada");
        assert_eq!(chip["fromBotName"], "Ada");
        assert_eq!(chip["toBotId"], "b-bob");
        assert_eq!(chip["toBotName"], "Bob");
        assert_eq!(chip["brief"], "单机够用，SQLite 更省事。");
        assert_eq!(chip["state"], "done");
        assert_eq!(chip["entryCount"], 2);
        let task = chip["taskId"].as_str().unwrap();
        assert_eq!(chip["id"], format!("handoff:{task}").as_str());
        let conn = Connection::open(&path).unwrap();
        let (bob, parent_bot): (String, String) = conn
            .query_row(
                "SELECT t.assignee_bot_id, p.assignee_bot_id FROM tasks t, tasks p
                 WHERE t.id = ?1 AND p.id = ?2",
                [task, chip["parentTaskId"].as_str().unwrap()],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!((bob.as_str(), parent_bot.as_str()), ("b-bob", "b-ada"));
        assert!(
            statuses(&events).iter().any(|s| s["taskId"] == task),
            "Bob's turn spoke, so its status card shows too"
        );

        let (status, transcript) = read_json(
            call(
                &app,
                get(&format!(
                    "/api/groups/{group}/handoffs/handoff:{task}/transcript"
                )),
            )
            .await,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{transcript}");
        let entries = transcript["entries"].as_array().unwrap();
        assert_eq!(entries.len(), 2, "{transcript}");
        assert_eq!(entries[0]["role"], "instruction");
        assert_eq!(entries[0]["botName"], "Ada");
        assert_eq!(entries[0]["body"], "@Bob 单机够用，SQLite 更省事。");
        assert_eq!(entries[1]["role"], "reply");
        assert_eq!(entries[1]["botName"], "Bob");
        assert_eq!(entries[1]["body"], "那就 SQLite，我同意。");
        assert_eq!(
            unread_count(&app, &group).await,
            unread_count_without_handoffs(&app, &path, &group).await,
            "hand-offs add no unread"
        );
    }

    async fn unread_count(app: &Router, group: &str) -> Value {
        read_json(call(app, get(&format!("/api/groups/{group}/unread"))).await)
            .await
            .1
    }

    async fn unread_count_without_handoffs(app: &Router, db: &Path, group: &str) -> Value {
        Connection::open(db)
            .unwrap()
            .execute("DELETE FROM handoffs", [])
            .unwrap();
        unread_count(app, group).await
    }

    /// The default app: the single responder is on.
    fn single_app_on(db: &Path, volumes: &Path) -> Router {
        super::Host::open(db, volumes, "robroz-runner:local")
            .unwrap()
            .with_control_root(control_of(volumes))
            .router()
    }

    #[tokio::test]
    async fn one_bro_answers_a_message_that_names_nobody_and_wakes_only_a_bro_it_names() {
        let path = temp_db();
        let volumes = temp_volumes();
        let app = single_app_on(&path, &volumes);
        let group = two_bro_group(&app).await;
        add_member(&app, &group, "b-cara", "Cara").await;
        let (_, said) = say_in(&app, &group, "讨论一下用哪个数据库").await;
        // No model: the first bro by join order answers, and it is visible at once.
        assert_eq!(said["task"]["assigneeBotId"], "b-ada", "{said}");

        let model = TurnModel::new(&[Ok("@Cara 我投 SQLite，你怎么看？")])
            .with_bro_answers(&["我也投 SQLite。"]);
        let mut fake = super::sandbox::FakeSandbox::new();
        run_rounds(&path, &volumes, &mut fake, &model, 12);

        assert_eq!(
            depths(&path),
            vec![(0, "b-ada".to_string()), (1, "b-cara".to_string())],
            "Bob never gets a turn; Ada's reply wakes only Cara, whom it names"
        );
        assert_eq!(model.prompts().len(), 1);
        assert_eq!(model.bro_prompts().len(), 1);
    }

    #[tokio::test]
    async fn a_single_responder_reply_that_names_nobody_wakes_nobody() {
        let path = temp_db();
        let volumes = temp_volumes();
        let app = single_app_on(&path, &volumes);
        let group = two_bro_group(&app).await;
        say_in(&app, &group, "讨论一下用哪个数据库").await;
        let model = TurnModel::new(&[Ok("我投 SQLite。")]);
        let mut fake = super::sandbox::FakeSandbox::new();
        run_rounds(&path, &volumes, &mut fake, &model, 8);
        assert_eq!(depths(&path), vec![(0, "b-ada".to_string())]);
        assert_eq!(model.prompts().len(), 1, "exactly one model turn");
        assert!(model.bro_prompts().is_empty());
        let events = events_of(&app, &group).await;
        assert_eq!(statuses(&events).len(), 1);
        assert_eq!(deliveries(&events).len(), 1);

        // With the flag off the same reply wakes the other bro as before.
        let path = temp_db();
        let volumes = temp_volumes();
        let app = app_on(&path, &volumes);
        let group = two_bro_group(&app).await;
        say_in(&app, &group, "讨论一下用哪个数据库").await;
        let model = TurnModel::new(&[Ok("我投 SQLite。"), Ok("robroz-silent")]);
        let mut fake = super::sandbox::FakeSandbox::new();
        run_rounds(&path, &volumes, &mut fake, &model, 8);
        assert_eq!(model.prompts().len(), 2, "both bros took a turn");
    }

    #[tokio::test]
    async fn a_bro_mention_goes_first_and_is_not_a_follow_up() {
        let path = temp_db();
        let volumes = temp_volumes();
        let app = app_on(&path, &volumes);
        let group = two_bro_group(&app).await;
        add_member(&app, &group, "b-cara", "Cara").await;
        say_in(&app, &group, "@Ada 写个方案").await;
        // Ada is named and speaks first; Bob and Cara still have their turn
        // in round 0, so her reply wakes nobody. Bob speaks; only Ada (done)
        // is woken: Cara's round-0 turn is still ahead. Cara speaks last and
        // names Bob, so Bob goes before Ada in her round.
        let model = TurnModel::new(&[Ok("方案在此。"), Ok("我补一句。"), Ok("@Bob 你那句不对。")]);
        let mut fake = super::sandbox::FakeSandbox::new();
        run_rounds(&path, &volumes, &mut fake, &model, 12);
        let d = depths(&path);
        let level1: Vec<_> = d
            .iter()
            .filter(|(depth, _)| *depth == 1)
            .map(|(_, b)| b.as_str())
            .collect();
        assert_eq!(level1, vec!["b-ada", "b-bob", "b-ada"], "{d:?}");
        let conn = Connection::open(&path).unwrap();
        let cara_round: Vec<String> = conn
            .prepare(
                "SELECT bot_id FROM turns WHERE depth = 1 AND speaker = 'Cara' ORDER BY position",
            )
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        assert_eq!(
            cara_round,
            vec!["b-bob", "b-ada"],
            "the named bro goes first"
        );
        assert_eq!(
            count(&path, "SELECT COUNT(*) FROM follow_ups"),
            0,
            "a bro's @ is no follow-up"
        );
        assert_eq!(
            count(
                &path,
                "SELECT COUNT(*) FROM tasks WHERE turn_hidden = 0 AND assignee_bot_id = 'b-bob'"
            ),
            1,
            "no visible fast-path task from a bro's @"
        );
    }

    #[tokio::test]
    async fn failed_or_silent_replies_and_dms_wake_nobody() {
        let path = temp_db();
        let volumes = temp_volumes();
        let app = app_on(&path, &volumes);
        let group = two_bro_group(&app).await;
        say_in(&app, &group, "有人在吗").await;
        // Ada speaks, Bob stays silent: Bob already saw Ada; silence opens nothing.
        let model = TurnModel::new(&[Ok("在。"), Ok("robroz-silent")]);
        let mut fake = super::sandbox::FakeSandbox::new();
        run_rounds(&path, &volumes, &mut fake, &model, 6);
        assert_eq!(depths(&path).len(), 2);

        // A failed delivery from a turn task opens nothing; a clean one would.
        let conn = Connection::open(&path).unwrap();
        let (task, at): (String, String) = conn
            .query_row(
                "SELECT t.id, d.created_at FROM tasks t JOIN deliveries d ON d.task_id = t.id
                 WHERE t.assignee_bot_id = 'b-ada'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        conn.execute("UPDATE turns SET task_id = 'x' WHERE bot_id = 'b-bob'", [])
            .unwrap();
        conn.execute(
            "UPDATE deliveries SET failure = '模型没回' WHERE task_id = ?1",
            [&task],
        )
        .unwrap();
        assert_eq!(
            crate::turns::open_bro_round(&conn, &task, "在。", &at).unwrap(),
            None
        );
        conn.execute(
            "UPDATE deliveries SET failure = NULL WHERE task_id = ?1",
            [&task],
        )
        .unwrap();
        assert_eq!(
            crate::turns::open_bro_round(&conn, &task, "robroz-silent", &at).unwrap(),
            None
        );
        assert_eq!(
            crate::turns::open_bro_round(&conn, &task, "在。", &at).unwrap(),
            Some(1)
        );

        // DMs never chain.
        let (_, bro) = new_bro(&app, Some(json!({ "name": "小明" }))).await;
        let dm = bro["dmGroupId"].as_str().unwrap();
        say_in(&app, dm, "整理周报").await;
        let before = count(&path, "SELECT COUNT(*) FROM turns");
        let model = TurnModel::new(&[Ok("整理好了。")]);
        run_rounds(&path, &volumes, &mut fake, &model, 4);
        assert_eq!(model.prompts().len(), 1);
        assert_eq!(count(&path, "SELECT COUNT(*) FROM turns"), before);
    }

    /// #179: rejections axum makes before a handler runs are JSON with a code,
    /// on the real router (through the auth and error-code layers).
    #[tokio::test]
    async fn extractor_rejections_on_real_routes_are_coded_json() {
        let path = temp_db();
        let app = test_app(&path);
        let group = create_group(&app, "家").await;
        let group_id = group["id"].as_str().unwrap();
        let raw = |uri: &str, ct: Option<&str>, body: &str| {
            let mut b = Request::builder().method("POST").uri(uri);
            if let Some(ct) = ct {
                b = b.header("content-type", ct);
            }
            b.body(Body::from(body.to_string())).unwrap()
        };
        let approvals = format!("/api/groups/{group_id}/approvals");
        let cases = [
            (
                raw("/api/groups", Some("application/json"), "{nope"),
                StatusCode::BAD_REQUEST,
                "invalid_json",
            ),
            (
                post("/api/groups", json!({})),
                StatusCode::UNPROCESSABLE_ENTITY,
                "missing_field",
            ),
            // Unknown enum names are covered in `extract::tests`: the request
            // enums on real routes either take `#[serde(other)]` or are checked
            // by the handler itself.
            (
                post(&approvals, json!({"botId": "bot-ada", "summary": "x"})),
                StatusCode::UNPROCESSABLE_ENTITY,
                "missing_field",
            ),
            (
                post("/api/groups", json!({ "name": 7 })),
                StatusCode::UNPROCESSABLE_ENTITY,
                "invalid_field",
            ),
            (
                raw("/api/groups", Some("text/plain"), r#"{"name":"x"}"#),
                StatusCode::UNSUPPORTED_MEDIA_TYPE,
                "unsupported_media_type",
            ),
            (
                get("/api/groups/%FF/events"),
                StatusCode::BAD_REQUEST,
                "invalid_path",
            ),
        ];
        for (request, status, code) in cases {
            let uri = request.uri().to_string();
            let (got, body) = read_json(call(&app, request).await).await;
            assert_eq!(got, status, "{uri}: {body}");
            assert_eq!(body["code"], code, "{uri}: {body}");
            assert!(body["error"].is_string(), "{uri}: {body}");
        }
    }
}
