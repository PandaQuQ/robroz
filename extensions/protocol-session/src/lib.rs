//! Reference `robroz` host adapter for the standalone private `protoworkol`
//! (`v0.1.0`) MPST protocol engine.
//!
//! Kept outside the root workspace (`[workspace] exclude`) so public `robroz`
//! builds, Docker images, and `cargo-deny` run with zero private credentials,
//! while authenticated builds (`PROTOWORKOL_SSH_KEY`) compile and test the
//! full `protoworkol` `HostAdapter` + SQLite persistence bridge.

#[cfg(feature = "protocol-session")]
mod bridge {
    use std::collections::{BTreeMap, BTreeSet};

    use chrono::{DateTime, Duration, SecondsFormat, Utc};
    use protoworkol::{
        ArtifactSlotMeta, EscalationTarget, GlobalType, HookDriver, HookPolicy, HostAdapter,
        HostError, Label, MonitorEffect, MonitorSnapshot, PayloadSort, Role, SessionError,
        SessionMonitor, SlotError, SlotRef, StepOutcome,
    };
    use robroz_host::protocol_session::{
        ArtifactSlotRow, NewProtocolCheckpoint, NewProtocolSession, ProtocolStore,
        SessionStateUpdate,
    };
    use rusqlite::Connection;

    /// Recorded role wake-up dispatched by [`SqliteHostAdapter`].
    #[derive(Debug, Clone, PartialEq, Eq)]
    pub struct DispatchedTurn {
        pub session_id: String,
        pub role: Role,
        pub allowed_labels: Vec<String>,
        pub slot_refs: Vec<SlotRef>,
    }

    /// Recorded external wait or human escalation card raised by [`SqliteHostAdapter`].
    #[derive(Debug, Clone, PartialEq, Eq)]
    pub struct ExternalWaitRecord {
        pub session_id: String,
        pub target: Option<EscalationTarget>,
        pub event_or_reason: String,
    }

    /// SQLite-backed implementation of [`protoworkol::HostAdapter`] over
    /// `robroz-host`'s `protocol_sessions`, `protocol_checkpoints`, and
    /// `protocol_artifact_slots` tables.
    pub struct SqliteHostAdapter<'a> {
        conn: &'a Connection,
        slot_blobs: BTreeMap<String, Vec<u8>>,
        pub dispatches: Vec<DispatchedTurn>,
        pub external_waits: Vec<ExternalWaitRecord>,
        pub executed_effect_keys: BTreeSet<String>,
    }

    impl<'a> SqliteHostAdapter<'a> {
        pub fn new(conn: &'a Connection) -> Self {
            Self {
                conn,
                slot_blobs: BTreeMap::new(),
                dispatches: Vec::new(),
                external_waits: Vec::new(),
                executed_effect_keys: BTreeSet::new(),
            }
        }

        pub fn conn(&self) -> &'a Connection {
            self.conn
        }

        /// Execute a batch of [`MonitorEffect`] values through the 4
        /// [`HostAdapter`] primitives, deduplicating by canonical
        /// `EffectIdempotencyKey` + variant tag.
        pub fn execute_effects(
            &mut self,
            session_id: &str,
            effects: &[MonitorEffect],
            snapshot: &MonitorSnapshot,
            nudge_count: u8,
            now_rfc3339: &str,
        ) -> Result<usize, HostError> {
            let mut executed = 0usize;
            for effect in effects {
                match effect {
                    MonitorEffect::DispatchAgent {
                        idempotency_key,
                        role,
                        allowed_labels,
                        slot_refs,
                    } => {
                        let dedup = format!("dispatch:{}", idempotency_key.canonical());
                        if !self.executed_effect_keys.insert(dedup) {
                            continue;
                        }
                        self.dispatch_role(session_id, role, allowed_labels, slot_refs)?;
                        executed += 1;
                    }
                    MonitorEffect::RunHostTransform {
                        idempotency_key,
                        transform_name,
                        output_slot,
                        ..
                    } => {
                        let dedup = format!("transform:{}", idempotency_key.canonical());
                        if !self.executed_effect_keys.insert(dedup) {
                            continue;
                        }
                        let payload = format!("transformed:{transform_name}").into_bytes();
                        self.write_slot(output_slot, payload)?;
                        executed += 1;
                    }
                    MonitorEffect::AwaitEvent {
                        idempotency_key,
                        event_key,
                    } => {
                        let dedup = format!("await_event:{}", idempotency_key.canonical());
                        if !self.executed_effect_keys.insert(dedup) {
                            continue;
                        }
                        self.save_checkpoint(session_id, snapshot, Some(event_key), None)?;
                        self.on_external_wait(session_id, None, event_key)?;
                        executed += 1;
                    }
                    MonitorEffect::ScheduleDeadline {
                        idempotency_key,
                        deadline_secs,
                        ..
                    } => {
                        let dedup = format!("deadline:{}", idempotency_key.canonical());
                        if !self.executed_effect_keys.insert(dedup) {
                            continue;
                        }
                        let deadline = compute_deadline(now_rfc3339, *deadline_secs);
                        self.save_checkpoint(session_id, snapshot, None, Some(&deadline))?;
                        executed += 1;
                    }
                    MonitorEffect::AwaitHuman {
                        idempotency_key,
                        target,
                        reason,
                    } => {
                        let dedup = format!("await_human:{}", idempotency_key.canonical());
                        if !self.executed_effect_keys.insert(dedup) {
                            continue;
                        }
                        let states_json = serde_json::to_string(&snapshot.current)
                            .map_err(|e| HostError::StorageFailed(e.to_string()))?;
                        let kind = match target {
                            EscalationTarget::User => "approval",
                            EscalationTarget::Admin => "confirm",
                        };
                        ProtocolStore::update_session_state(
                            self.conn,
                            session_id,
                            &SessionStateUpdate {
                                current_states_json: &states_json,
                                step_count: snapshot.step_count,
                                status: "interrupted",
                                interrupt_kind: Some(kind),
                                interrupt_ref_id: Some(&idempotency_key.canonical()),
                                awaiting_event_key: None,
                                next_deadline_at: None,
                                last_error: None,
                                updated_at: now_rfc3339,
                            },
                        )
                        .map_err(|e| HostError::StorageFailed(e.to_string()))?;
                        if nudge_count > 0 {
                            ProtocolStore::update_watchdog(
                                self.conn,
                                session_id,
                                u32::from(nudge_count),
                                "interrupted",
                                Some(kind),
                                Some(&idempotency_key.canonical()),
                                None,
                                now_rfc3339,
                            )
                            .map_err(|e| HostError::StorageFailed(e.to_string()))?;
                        }
                        self.on_external_wait(session_id, Some(*target), reason)?;
                        executed += 1;
                    }
                }
            }
            Ok(executed)
        }
    }

    impl HostAdapter for SqliteHostAdapter<'_> {
        fn dispatch_role(
            &mut self,
            session_id: &str,
            role: &Role,
            allowed_labels: &[String],
            slot_refs: &[SlotRef],
        ) -> Result<(), HostError> {
            self.dispatches.push(DispatchedTurn {
                session_id: session_id.to_string(),
                role: role.clone(),
                allowed_labels: allowed_labels.to_vec(),
                slot_refs: slot_refs.to_vec(),
            });
            Ok(())
        }

        fn read_slot(&self, slot_id: &str) -> Result<Vec<u8>, HostError> {
            self.slot_blobs
                .get(slot_id)
                .cloned()
                .ok_or_else(|| HostError::SlotNotFound(slot_id.to_string()))
        }

        fn write_slot(&mut self, slot_id: &str, bytes: Vec<u8>) -> Result<(), HostError> {
            self.slot_blobs.insert(slot_id.to_string(), bytes);
            Ok(())
        }

        fn save_checkpoint(
            &mut self,
            session_id: &str,
            snapshot: &MonitorSnapshot,
            awaiting_event_key: Option<&str>,
            next_deadline_at: Option<&str>,
        ) -> Result<(), HostError> {
            let states_json = serde_json::to_string(&snapshot.current)
                .map_err(|e| HostError::StorageFailed(e.to_string()))?;
            let now = Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true);
            ProtocolStore::update_session_state(
                self.conn,
                session_id,
                &SessionStateUpdate {
                    current_states_json: &states_json,
                    step_count: snapshot.step_count,
                    status: "active",
                    interrupt_kind: None,
                    interrupt_ref_id: None,
                    awaiting_event_key,
                    next_deadline_at,
                    last_error: None,
                    updated_at: &now,
                },
            )
            .map_err(|e| HostError::StorageFailed(e.to_string()))?;
            Ok(())
        }

        fn on_external_wait(
            &mut self,
            session_id: &str,
            target: Option<EscalationTarget>,
            event_or_reason: &str,
        ) -> Result<(), HostError> {
            self.external_waits.push(ExternalWaitRecord {
                session_id: session_id.to_string(),
                target,
                event_or_reason: event_or_reason.to_string(),
            });
            Ok(())
        }
    }

    fn compute_deadline(now_rfc3339: &str, deadline_secs: u64) -> String {
        let base = DateTime::parse_from_rfc3339(now_rfc3339)
            .map(|dt| dt.with_timezone(&Utc))
            .unwrap_or_else(|_| Utc::now());
        (base + Duration::seconds(deadline_secs as i64)).to_rfc3339_opts(SecondsFormat::Secs, true)
    }

    /// Errors returned by [`ProtocolRuntime`].
    #[derive(Debug)]
    pub enum RuntimeError {
        Session(SessionError),
        Slot(SlotError),
        Host(HostError),
        Db(rusqlite::Error),
        Json(serde_json::Error),
        NotFound(String),
    }

    impl From<SessionError> for RuntimeError {
        fn from(value: SessionError) -> Self {
            Self::Session(value)
        }
    }

    impl From<SlotError> for RuntimeError {
        fn from(value: SlotError) -> Self {
            Self::Slot(value)
        }
    }

    impl From<HostError> for RuntimeError {
        fn from(value: HostError) -> Self {
            Self::Host(value)
        }
    }

    impl From<rusqlite::Error> for RuntimeError {
        fn from(value: rusqlite::Error) -> Self {
            Self::Db(value)
        }
    }

    impl From<serde_json::Error> for RuntimeError {
        fn from(value: serde_json::Error) -> Self {
            Self::Json(value)
        }
    }

    /// High-level reference host runtime combining [`HookDriver`] with
    /// [`SqliteHostAdapter`] and [`ProtocolStore`].
    pub struct ProtocolRuntime<'a> {
        pub driver: HookDriver,
        pub adapter: SqliteHostAdapter<'a>,
        session_id: String,
    }

    impl<'a> ProtocolRuntime<'a> {
        #[allow(clippy::too_many_arguments)]
        pub fn start_session(
            conn: &'a Connection,
            session_id: &str,
            user_id: &str,
            group_id: &str,
            protocol_name: &str,
            protocol_version: u32,
            global: &GlobalType,
            role_bindings: &BTreeMap<String, String>,
            max_steps: u32,
            policy: HookPolicy,
            next_deadline_at: Option<&str>,
            now: &str,
        ) -> Result<Self, RuntimeError> {
            let monitor = SessionMonitor::new(protocol_name, protocol_version, global, max_steps)?;
            let snapshot = monitor.snapshot();
            let role_bindings_json = serde_json::to_string(role_bindings)?;
            let current_states_json = serde_json::to_string(&snapshot.current)?;

            ProtocolStore::create_session(
                conn,
                &NewProtocolSession {
                    id: session_id,
                    user_id,
                    group_id,
                    protocol_name,
                    protocol_version,
                    role_bindings_json: &role_bindings_json,
                    current_states_json: &current_states_json,
                    max_steps,
                    awaiting_event_key: None,
                    next_deadline_at,
                    now,
                },
            )?;

            Ok(Self {
                driver: HookDriver::new(session_id, monitor, policy),
                adapter: SqliteHostAdapter::new(conn),
                session_id: session_id.to_string(),
            })
        }

        /// Register a typed artifact slot in both the in-memory affine
        /// `SlotRegistry` and SQLite `protocol_artifact_slots`.
        pub fn register_slot(
            &mut self,
            meta: ArtifactSlotMeta,
            payload_sort: &str,
            content_ref: &str,
            now: &str,
        ) -> Result<(), RuntimeError> {
            ProtocolStore::upsert_artifact_slot(
                self.adapter.conn(),
                &ArtifactSlotRow {
                    session_id: self.session_id.clone(),
                    slot_id: meta.slot_id.clone(),
                    payload_sort: payload_sort.to_string(),
                    owner_role: meta.owner_role.0.clone(),
                    version: meta.version,
                    schema_hash: meta.digest.clone(),
                    content_ref: content_ref.to_string(),
                    slice_spec: meta.slice_hint.clone(),
                    updated_at: now.to_string(),
                },
            )?;
            self.driver.slots_mut().register(meta);
            Ok(())
        }

        /// Advance the protocol, linearly transfer any handed-off slot owner
        /// in both `SlotRegistry` and SQLite, persist the checkpoint, and
        /// execute all emitted [`MonitorEffect`]s.
        #[allow(clippy::too_many_arguments)]
        pub fn on_event(
            &mut self,
            from: &Role,
            to: &Role,
            label: &Label,
            payload_sort: PayloadSort,
            transferred_slot_id: Option<&str>,
            event_id: Option<&str>,
            now: &str,
        ) -> Result<(StepOutcome, Vec<MonitorEffect>), RuntimeError> {
            if let Some(slot_id) = transferred_slot_id {
                self.driver
                    .slots_mut()
                    .transfer_owner(slot_id, from, to.clone())?;
                ProtocolStore::transfer_artifact_slot_owner(
                    self.adapter.conn(),
                    &self.session_id,
                    slot_id,
                    &from.0,
                    &to.0,
                    now,
                )?;
            }

            let (outcome, effects) = self.driver.on_event(from, to, label, payload_sort)?;
            let snapshot = self.driver.monitor().snapshot();
            let states_json = serde_json::to_string(&snapshot.current)?;

            let status = if outcome.completed {
                "completed"
            } else if outcome.awaiting_human.is_some() {
                "interrupted"
            } else {
                "active"
            };

            ProtocolStore::record_checkpoint(
                self.adapter.conn(),
                &self.session_id,
                &NewProtocolCheckpoint {
                    seq: snapshot.step_count,
                    from_role: &from.0,
                    to_role: &to.0,
                    label: &label.0,
                    states_json: &states_json,
                    event_id,
                    created_at: now,
                },
                &SessionStateUpdate {
                    current_states_json: &states_json,
                    step_count: snapshot.step_count,
                    status,
                    interrupt_kind: None,
                    interrupt_ref_id: None,
                    awaiting_event_key: None,
                    next_deadline_at: None,
                    last_error: None,
                    updated_at: now,
                },
            )?;

            self.adapter.execute_effects(
                &self.session_id,
                &effects,
                &snapshot,
                self.driver.nudge_count(),
                now,
            )?;

            Ok((outcome, effects))
        }

        /// Zero-LLM watchdog timeout handler: first timeout nudges, subsequent
        /// timeout escalates to human owner.
        pub fn on_timeout(
            &mut self,
            stalled_role: &Role,
            now: &str,
        ) -> Result<Vec<MonitorEffect>, RuntimeError> {
            let effects = self.driver.on_timeout(stalled_role);
            let snapshot = self.driver.monitor().snapshot();
            self.adapter.execute_effects(
                &self.session_id,
                &effects,
                &snapshot,
                self.driver.nudge_count(),
                now,
            )?;
            Ok(effects)
        }

        /// Crash-safe restoration from SQLite `protocol_sessions` +
        /// `protocol_artifact_slots`.
        pub fn restore(
            conn: &'a Connection,
            session_id: &str,
            global: &GlobalType,
            policy: HookPolicy,
        ) -> Result<Self, RuntimeError> {
            let row = ProtocolStore::get_session(conn, session_id)?
                .ok_or_else(|| RuntimeError::NotFound(session_id.to_string()))?;
            let current: BTreeMap<Role, u32> = serde_json::from_str(&row.current_states_json)?;
            let snapshot = MonitorSnapshot {
                protocol_name: row.protocol_name,
                protocol_version: row.protocol_version,
                current,
                step_count: row.step_count,
                max_steps: row.max_steps,
            };
            let monitor = SessionMonitor::restore(global, snapshot)?;
            let mut driver = HookDriver::new(session_id, monitor, policy);

            for slot in ProtocolStore::list_artifact_slots(conn, session_id)? {
                driver.slots_mut().register(ArtifactSlotMeta {
                    slot_id: slot.slot_id,
                    schema_uri: format!("urn:robroz:sort:{}", slot.payload_sort),
                    owner_role: Role::new(slot.owner_role),
                    version: slot.version,
                    digest: slot.schema_hash,
                    slice_hint: slot.slice_spec,
                });
            }

            Ok(Self {
                driver,
                adapter: SqliteHostAdapter::new(conn),
                session_id: session_id.to_string(),
            })
        }
    }
}

#[cfg(feature = "protocol-session")]
pub use bridge::{
    DispatchedTurn, ExternalWaitRecord, ProtocolRuntime, RuntimeError, SqliteHostAdapter,
};

#[cfg(feature = "protocol-session")]
pub mod group_adapter;
#[cfg(feature = "protocol-session")]
pub use group_adapter::{GroupAdapterError, GroupRoutingRuntime, SqliteGroupHostAdapter};
