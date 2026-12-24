use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::efsm::{Efsm, EfsmStateKind, StateId};
use crate::project::project;
use crate::types::{GlobalType, Label, PayloadSort, Role, SessionError};
use crate::validate::validate;

/// Outcome of advancing a `SessionMonitor` by one protocol interaction.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StepOutcome {
    pub step_count: u32,
    pub current: BTreeMap<Role, StateId>,
    pub awaiting_human: Option<HumanInterrupt>,
    pub completed: bool,
}

/// Indicator that non-human roles cannot make further progress until a human
/// role (`user` / `admin`) sends one of `expected_labels`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HumanInterrupt {
    pub role: Role,
    pub expected_labels: Vec<Label>,
}

/// Serializable checkpoint snapshot for crash-safe persistence and restore.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MonitorSnapshot {
    pub protocol_name: String,
    pub protocol_version: u32,
    pub current: BTreeMap<Role, StateId>,
    pub step_count: u32,
    pub max_steps: u32,
}

/// Runtime EFSM protocol monitor enforcing communication safety, linearity,
/// bounded progress (`max_steps`), and human-in-the-loop interrupt detection.
#[derive(Debug, Clone)]
pub struct SessionMonitor {
    protocol_name: String,
    protocol_version: u32,
    efsms: BTreeMap<Role, Efsm>,
    current: BTreeMap<Role, StateId>,
    step_count: u32,
    max_steps: u32,
}

impl SessionMonitor {
    /// Validate `global`, project every role, compile EFSMs, and initialize
    /// the monitor at each role's initial state.
    pub fn new(
        protocol_name: impl Into<String>,
        protocol_version: u32,
        global: &GlobalType,
        max_steps: u32,
    ) -> Result<Self, SessionError> {
        let roles = validate(global)?;
        let mut efsms = BTreeMap::new();
        let mut current = BTreeMap::new();
        for role in roles {
            let local = project(global, &role)?;
            let efsm = Efsm::from_local(role.clone(), &local)?;
            current.insert(role.clone(), efsm.initial);
            efsms.insert(role, efsm);
        }
        Ok(Self {
            protocol_name: protocol_name.into(),
            protocol_version,
            efsms,
            current,
            step_count: 0,
            max_steps,
        })
    }

    pub fn protocol_name(&self) -> &str {
        &self.protocol_name
    }

    pub fn protocol_version(&self) -> u32 {
        self.protocol_version
    }

    pub fn step_count(&self) -> u32 {
        self.step_count
    }

    pub fn max_steps(&self) -> u32 {
        self.max_steps
    }

    pub fn efsms(&self) -> &BTreeMap<Role, Efsm> {
        &self.efsms
    }

    pub fn current_states(&self) -> &BTreeMap<Role, StateId> {
        &self.current
    }

    /// Returns true once every participant's EFSM is in a `Terminal` state.
    pub fn is_completed(&self) -> bool {
        !self.efsms.is_empty()
            && self.efsms.iter().all(|(role, efsm)| {
                self.current
                    .get(role)
                    .is_some_and(|&sid| efsm.is_terminal(sid))
            })
    }

    /// Atomically validate and advance both `from` (Send) and `to` (Recv)
    /// endpoints for a single interaction.
    pub fn step(
        &mut self,
        from: &Role,
        to: &Role,
        label: &Label,
        payload: PayloadSort,
    ) -> Result<StepOutcome, SessionError> {
        if self.is_completed() {
            return Err(SessionError::SessionAlreadyEnded);
        }
        if self.step_count >= self.max_steps {
            return Err(SessionError::StepBudgetExceeded {
                max_steps: self.max_steps,
            });
        }

        let from_efsm = self
            .efsms
            .get(from)
            .ok_or_else(|| SessionError::RoleNotInProtocol { role: from.clone() })?;
        let to_efsm = self
            .efsms
            .get(to)
            .ok_or_else(|| SessionError::RoleNotInProtocol { role: to.clone() })?;

        let from_sid = self.current[from];
        let to_sid = self.current[to];

        let from_state = from_efsm
            .state(from_sid)
            .ok_or(SessionError::SessionAlreadyEnded)?;
        let to_state = to_efsm
            .state(to_sid)
            .ok_or(SessionError::SessionAlreadyEnded)?;

        let expected_from_labels: Vec<Label> = from_state
            .transitions
            .iter()
            .map(|t| t.label.clone())
            .collect();

        match &from_state.kind {
            EfsmStateKind::Send { to: expected_to } if expected_to == to => {}
            _ => {
                return Err(SessionError::InvalidTransition {
                    from: from.clone(),
                    to: to.clone(),
                    label: label.clone(),
                    expected: expected_from_labels,
                });
            }
        }

        let send_tr = from_state
            .transitions
            .iter()
            .find(|t| &t.label == label)
            .ok_or_else(|| SessionError::InvalidTransition {
                from: from.clone(),
                to: to.clone(),
                label: label.clone(),
                expected: expected_from_labels,
            })?;
        if send_tr.payload != payload {
            return Err(SessionError::PayloadMismatch {
                label: label.clone(),
                expected: send_tr.payload,
                actual: payload,
            });
        }

        let expected_to_labels: Vec<Label> = to_state
            .transitions
            .iter()
            .map(|t| t.label.clone())
            .collect();

        match &to_state.kind {
            EfsmStateKind::Recv {
                from: expected_from,
            } if expected_from == from => {}
            _ => {
                return Err(SessionError::InvalidTransition {
                    from: from.clone(),
                    to: to.clone(),
                    label: label.clone(),
                    expected: expected_to_labels,
                });
            }
        }

        let recv_tr = to_state
            .transitions
            .iter()
            .find(|t| &t.label == label)
            .ok_or_else(|| SessionError::InvalidTransition {
                from: from.clone(),
                to: to.clone(),
                label: label.clone(),
                expected: expected_to_labels,
            })?;
        if recv_tr.payload != payload {
            return Err(SessionError::PayloadMismatch {
                label: label.clone(),
                expected: recv_tr.payload,
                actual: payload,
            });
        }

        let next_from = send_tr.target;
        let next_to = recv_tr.target;

        self.current.insert(from.clone(), next_from);
        self.current.insert(to.clone(), next_to);
        self.step_count += 1;

        Ok(StepOutcome {
            step_count: self.step_count,
            current: self.current.clone(),
            awaiting_human: self.awaiting_human(),
            completed: self.is_completed(),
        })
    }

    /// Returns `Some(HumanInterrupt)` when no non-human role has an enabled
    /// `Send` transition whose peer is ready to `Recv`, and at least one human
    /// role (`user` / `admin`) has an enabled `Send` transition.
    pub fn awaiting_human(&self) -> Option<HumanInterrupt> {
        let mut human_candidate: Option<HumanInterrupt> = None;

        for (role, efsm) in &self.efsms {
            let sid = match self.current.get(role) {
                Some(&s) => s,
                None => continue,
            };
            let state = match efsm.state(sid) {
                Some(s) => s,
                None => continue,
            };
            let EfsmStateKind::Send { to: peer } = &state.kind else {
                continue;
            };
            let Some(peer_efsm) = self.efsms.get(peer) else {
                continue;
            };
            let Some(&peer_sid) = self.current.get(peer) else {
                continue;
            };
            let Some(peer_state) = peer_efsm.state(peer_sid) else {
                continue;
            };
            let EfsmStateKind::Recv { from: peer_from } = &peer_state.kind else {
                continue;
            };
            if peer_from != role {
                continue;
            }

            let enabled_labels: Vec<Label> = state
                .transitions
                .iter()
                .filter(|st| {
                    peer_state
                        .transitions
                        .iter()
                        .any(|rt| rt.label == st.label && rt.payload == st.payload)
                })
                .map(|st| st.label.clone())
                .collect();

            if enabled_labels.is_empty() {
                continue;
            }

            if !role.is_human() {
                return None;
            }

            if human_candidate.is_none() {
                human_candidate = Some(HumanInterrupt {
                    role: role.clone(),
                    expected_labels: enabled_labels,
                });
            }
        }

        human_candidate
    }

    /// Capture a serializable checkpoint snapshot of the monitor state.
    pub fn snapshot(&self) -> MonitorSnapshot {
        MonitorSnapshot {
            protocol_name: self.protocol_name.clone(),
            protocol_version: self.protocol_version,
            current: self.current.clone(),
            step_count: self.step_count,
            max_steps: self.max_steps,
        }
    }

    /// Restore a `SessionMonitor` from a persisted `MonitorSnapshot` and its
    /// protocol definition, validating that every role's state id is in range.
    pub fn restore(global: &GlobalType, snapshot: MonitorSnapshot) -> Result<Self, SessionError> {
        let mut monitor = Self::new(
            snapshot.protocol_name,
            snapshot.protocol_version,
            global,
            snapshot.max_steps,
        )?;
        for (role, efsm) in &monitor.efsms {
            let sid = snapshot
                .current
                .get(role)
                .copied()
                .ok_or_else(|| SessionError::RoleNotInProtocol { role: role.clone() })?;
            if efsm.state(sid).is_none() {
                return Err(SessionError::RoleNotInProtocol { role: role.clone() });
            }
        }
        monitor.current = snapshot.current;
        monitor.step_count = snapshot.step_count;
        Ok(monitor)
    }
}
