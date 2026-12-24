//! Pure-Rust Multiparty Session Types (MPST) protocol layer for `robroz`.
//!
//! Provides:
//! - Global & local session types (`GlobalType`, `LocalType`)
//! - Well-formedness validation (`validate`) and role projection with
//!   external-choice merging (`project`, `merge_local`)
//! - Deterministic Endpoint Finite State Machine compilation (`Efsm`)
//! - Runtime protocol monitoring with bounded progress, human-in-the-loop
//!   interrupt detection, and crash-safe snapshots (`SessionMonitor`)
//! - Zero-cost Rust affine typestate channels (`typestate`)
//! - Built-in validated orchestration protocols (`protocols`)

pub mod efsm;
pub mod monitor;
pub mod project;
pub mod protocols;
pub mod types;
pub mod typestate;
pub mod validate;

pub use efsm::{Efsm, EfsmState, EfsmStateKind, EfsmTransition, StateId};
pub use monitor::{HumanInterrupt, MonitorSnapshot, SessionMonitor, StepOutcome};
pub use project::{merge_local, project};
pub use types::{
    GlobalBranch, GlobalType, Label, LocalBranch, LocalType, PayloadSort, Role, SessionError,
};
pub use validate::validate;
