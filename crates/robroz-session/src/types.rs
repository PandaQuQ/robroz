use std::fmt;

use serde::{Deserialize, Serialize};

/// A protocol participant role. Human roles (`user`, `admin`) are first-class
/// participants alongside `host` and individual bros.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct Role(pub String);

impl Role {
    pub const USER: &'static str = "user";
    pub const ADMIN: &'static str = "admin";
    pub const HOST: &'static str = "host";
    pub const BRO: &'static str = "bro";
    pub const BRO_A: &'static str = "bro_a";
    pub const BRO_B: &'static str = "bro_b";
    pub const REVIEWER: &'static str = "reviewer";

    pub fn new(name: impl Into<String>) -> Self {
        Self(name.into())
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    pub fn is_human(&self) -> bool {
        matches!(self.0.as_str(), Self::USER | Self::ADMIN)
    }
}

impl From<&str> for Role {
    fn from(value: &str) -> Self {
        Self(value.to_string())
    }
}

impl fmt::Display for Role {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// A message label distinguishing branches in a protocol interaction.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct Label(pub String);

impl Label {
    pub fn new(name: impl Into<String>) -> Self {
        Self(name.into())
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl From<&str> for Label {
    fn from(value: &str) -> Self {
        Self(value.to_string())
    }
}

impl fmt::Display for Label {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// Coarse payload sort carried by a protocol message.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PayloadSort {
    Unit,
    Text,
    TaskRef,
    ApprovalRequest,
    ApprovalDecision,
    ChoiceRequest,
    ChoiceAnswer,
    HandoffBrief,
    ReviewVerdict,
    Json,
}

/// Multiparty global protocol specification (`G`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum GlobalType {
    /// Directed single message: `from -> to : label(payload). next`.
    Send {
        from: Role,
        to: Role,
        label: Label,
        payload: PayloadSort,
        next: Box<GlobalType>,
    },
    /// Directed choice initiated by `from` to `to`:
    /// `from -> to : { l_i(S_i). G_i }`.
    Choice {
        from: Role,
        to: Role,
        branches: Vec<GlobalBranch>,
    },
    /// Recursive protocol binder: `mu var. body`.
    Rec { var: String, body: Box<GlobalType> },
    /// Recursive variable reference: `var`.
    Var(String),
    /// Terminated protocol: `end`.
    End,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GlobalBranch {
    pub label: Label,
    pub payload: PayloadSort,
    pub next: GlobalType,
}

/// Projected local session type (`T`) for a single participant.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum LocalType {
    /// Internal choice (send): `to ! { l_i(S_i). T_i }`.
    Select {
        to: Role,
        branches: Vec<LocalBranch>,
    },
    /// External choice (receive): `from ? { l_i(S_i). T_i }`.
    Branch {
        from: Role,
        branches: Vec<LocalBranch>,
    },
    Rec {
        var: String,
        body: Box<LocalType>,
    },
    Var(String),
    End,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LocalBranch {
    pub label: Label,
    pub payload: PayloadSort,
    pub next: LocalType,
}

/// Validation, projection, compilation, and runtime monitor errors.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SessionError {
    SelfCommunication {
        role: Role,
    },
    EmptyChoice {
        from: Role,
        to: Role,
    },
    DuplicateLabel {
        from: Role,
        to: Role,
        label: Label,
    },
    UnboundRecVar {
        var: String,
    },
    UnguardedRecursion {
        var: String,
    },
    MergeConflict {
        role: Role,
        detail: String,
    },
    RoleNotInProtocol {
        role: Role,
    },
    InvalidTransition {
        from: Role,
        to: Role,
        label: Label,
        expected: Vec<Label>,
    },
    PayloadMismatch {
        label: Label,
        expected: PayloadSort,
        actual: PayloadSort,
    },
    SessionAlreadyEnded,
    StepBudgetExceeded {
        max_steps: u32,
    },
}

impl fmt::Display for SessionError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::SelfCommunication { role } => {
                write!(f, "self-communication is forbidden for role `{role}`")
            }
            Self::EmptyChoice { from, to } => {
                write!(
                    f,
                    "choice from `{from}` to `{to}` must have at least one branch"
                )
            }
            Self::DuplicateLabel { from, to, label } => {
                write!(f, "duplicate label `{label}` in choice `{from} -> {to}`")
            }
            Self::UnboundRecVar { var } => write!(f, "unbound recursion variable `{var}`"),
            Self::UnguardedRecursion { var } => {
                write!(f, "unguarded recursion on variable `{var}`")
            }
            Self::MergeConflict { role, detail } => {
                write!(f, "projection merge conflict for role `{role}`: {detail}")
            }
            Self::RoleNotInProtocol { role } => {
                write!(f, "role `{role}` is not a participant in this protocol")
            }
            Self::InvalidTransition {
                from,
                to,
                label,
                expected,
            } => {
                let exp: Vec<&str> = expected.iter().map(Label::as_str).collect();
                write!(
                    f,
                    "invalid transition `{from} -> {to} : {label}` (expected: [{}])",
                    exp.join(", ")
                )
            }
            Self::PayloadMismatch {
                label,
                expected,
                actual,
            } => write!(
                f,
                "payload sort mismatch on `{label}`: expected `{expected:?}`, got `{actual:?}`"
            ),
            Self::SessionAlreadyEnded => write!(f, "session has already reached terminal state"),
            Self::StepBudgetExceeded { max_steps } => {
                write!(f, "session exceeded maximum step budget ({max_steps})")
            }
        }
    }
}

impl std::error::Error for SessionError {}
