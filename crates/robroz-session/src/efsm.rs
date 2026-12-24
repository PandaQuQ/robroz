use std::collections::HashMap;

use serde::{Deserialize, Serialize};

use crate::types::{Label, LocalType, PayloadSort, Role, SessionError};

pub type StateId = u32;

/// Endpoint Finite State Machine (EFSM) compiled from a role's `LocalType`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Efsm {
    pub role: Role,
    pub initial: StateId,
    pub states: Vec<EfsmState>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EfsmState {
    pub id: StateId,
    pub kind: EfsmStateKind,
    pub transitions: Vec<EfsmTransition>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum EfsmStateKind {
    Send { to: Role },
    Recv { from: Role },
    Terminal,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EfsmTransition {
    pub label: Label,
    pub payload: PayloadSort,
    pub target: StateId,
}

impl Efsm {
    /// Compile a projected `LocalType` into a deterministic `Efsm`.
    pub fn from_local(role: Role, local: &LocalType) -> Result<Self, SessionError> {
        let mut builder = EfsmBuilder {
            states: Vec::new(),
            terminal_id: None,
            rec_targets: HashMap::new(),
        };
        let initial = builder.compile(local, None)?;
        Ok(Self {
            role,
            initial,
            states: builder.states,
        })
    }

    pub fn state(&self, id: StateId) -> Option<&EfsmState> {
        self.states.get(id as usize)
    }

    pub fn is_terminal(&self, id: StateId) -> bool {
        matches!(
            self.state(id).map(|s| &s.kind),
            Some(EfsmStateKind::Terminal)
        )
    }
}

struct EfsmBuilder {
    states: Vec<EfsmState>,
    terminal_id: Option<StateId>,
    rec_targets: HashMap<String, StateId>,
}

impl EfsmBuilder {
    fn alloc_placeholder(&mut self) -> StateId {
        let id = self.states.len() as StateId;
        self.states.push(EfsmState {
            id,
            kind: EfsmStateKind::Terminal,
            transitions: Vec::new(),
        });
        id
    }

    fn terminal(&mut self, reserved: Option<StateId>) -> StateId {
        if let Some(slot) = reserved {
            self.states[slot as usize] = EfsmState {
                id: slot,
                kind: EfsmStateKind::Terminal,
                transitions: Vec::new(),
            };
            return slot;
        }
        if let Some(id) = self.terminal_id {
            return id;
        }
        let id = self.alloc_placeholder();
        self.terminal_id = Some(id);
        id
    }

    fn compile(
        &mut self,
        local: &LocalType,
        reserved: Option<StateId>,
    ) -> Result<StateId, SessionError> {
        match local {
            LocalType::End => Ok(self.terminal(reserved)),
            LocalType::Var(var) => {
                let target = self
                    .rec_targets
                    .get(var)
                    .copied()
                    .ok_or_else(|| SessionError::UnboundRecVar { var: var.clone() })?;
                if reserved == Some(target) {
                    return Err(SessionError::UnguardedRecursion { var: var.clone() });
                }
                Ok(target)
            }
            LocalType::Rec { var, body } => {
                let entry_id = reserved.unwrap_or_else(|| self.alloc_placeholder());
                let prev = self.rec_targets.insert(var.clone(), entry_id);
                let result = self.compile(body, Some(entry_id));
                match prev {
                    Some(old) => {
                        self.rec_targets.insert(var.clone(), old);
                    }
                    None => {
                        self.rec_targets.remove(var);
                    }
                }
                result
            }
            LocalType::Select { to, branches } => {
                let id = reserved.unwrap_or_else(|| self.alloc_placeholder());
                let mut transitions = Vec::with_capacity(branches.len());
                for b in branches {
                    let target = self.compile(&b.next, None)?;
                    transitions.push(EfsmTransition {
                        label: b.label.clone(),
                        payload: b.payload,
                        target,
                    });
                }
                self.states[id as usize] = EfsmState {
                    id,
                    kind: EfsmStateKind::Send { to: to.clone() },
                    transitions,
                };
                Ok(id)
            }
            LocalType::Branch { from, branches } => {
                let id = reserved.unwrap_or_else(|| self.alloc_placeholder());
                let mut transitions = Vec::with_capacity(branches.len());
                for b in branches {
                    let target = self.compile(&b.next, None)?;
                    transitions.push(EfsmTransition {
                        label: b.label.clone(),
                        payload: b.payload,
                        target,
                    });
                }
                self.states[id as usize] = EfsmState {
                    id,
                    kind: EfsmStateKind::Recv { from: from.clone() },
                    transitions,
                };
                Ok(id)
            }
        }
    }
}
