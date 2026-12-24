//! Zero-cost Rust affine typestate channels for host-internal state machines.
//!
//! Each transition consumes `self` by value, preventing double-resolution or
//! post-handoff writes at compile time.

use std::marker::PhantomData;

/// Approval has not yet been resolved.
pub struct Pending;
/// Approval has reached a terminal decision (`approve`, `deny`, or `expire`).
pub struct Resolved;

/// Affine typestate channel for a single approval card lifecycle.
///
/// A resolved `ApprovalChannel` cannot be reused:
///
/// ```compile_fail
/// use robroz_session::typestate::ApprovalChannel;
///
/// let ch = ApprovalChannel::new("apr_01");
/// let resolved = ch.approve();
/// // `ch` was moved and cannot be denied afterwards:
/// let _ = ch.deny();
/// let _ = resolved;
/// ```
///
/// ```compile_fail
/// use robroz_session::typestate::ApprovalChannel;
///
/// let ch = ApprovalChannel::new("apr_01");
/// let resolved = ch.deny();
/// // `Resolved` exposes no further transitions:
/// let _ = resolved.expire();
/// ```
#[must_use = "an ApprovalChannel<Pending> must be resolved (approve, deny, or expire)"]
#[derive(Debug)]
pub struct ApprovalChannel<S> {
    approval_id: String,
    _state: PhantomData<S>,
}

impl ApprovalChannel<Pending> {
    pub fn new(approval_id: impl Into<String>) -> Self {
        Self {
            approval_id: approval_id.into(),
            _state: PhantomData,
        }
    }

    pub fn approve(self) -> ApprovalChannel<Resolved> {
        ApprovalChannel {
            approval_id: self.approval_id,
            _state: PhantomData,
        }
    }

    pub fn deny(self) -> ApprovalChannel<Resolved> {
        ApprovalChannel {
            approval_id: self.approval_id,
            _state: PhantomData,
        }
    }

    pub fn expire(self) -> ApprovalChannel<Resolved> {
        ApprovalChannel {
            approval_id: self.approval_id,
            _state: PhantomData,
        }
    }
}

impl<S> ApprovalChannel<S> {
    pub fn id(&self) -> &str {
        &self.approval_id
    }
}

/// Bot currently owns execution of the task.
pub struct Active;
/// Ownership has been transferred to another bot.
pub struct Transferred;
/// Task has been delivered to completion.
pub struct Completed;

/// Affine typestate channel for single-owner multi-bro task handoff.
///
/// Once a bot hands off a task, its `Active` handle is consumed and cannot
/// deliver or hand off again:
///
/// ```compile_fail
/// use robroz_session::typestate::HandoffChannel;
///
/// let ch = HandoffChannel::new("task_01", "bot_a");
/// let (_transferred, _next) = ch.hand_off("bot_b");
/// // `ch` was moved on handoff:
/// let _ = ch.deliver();
/// ```
///
/// ```compile_fail
/// use robroz_session::typestate::HandoffChannel;
///
/// let ch = HandoffChannel::new("task_01", "bot_a");
/// let (transferred, _next) = ch.hand_off("bot_b");
/// // `Transferred` has no further transitions:
/// let _ = transferred.deliver();
/// ```
#[must_use = "a HandoffChannel<Active> must either deliver or hand off"]
#[derive(Debug)]
pub struct HandoffChannel<S> {
    task_id: String,
    holder_bot_id: String,
    _state: PhantomData<S>,
}

impl HandoffChannel<Active> {
    pub fn new(task_id: impl Into<String>, holder_bot_id: impl Into<String>) -> Self {
        Self {
            task_id: task_id.into(),
            holder_bot_id: holder_bot_id.into(),
            _state: PhantomData,
        }
    }

    pub fn deliver(self) -> HandoffChannel<Completed> {
        HandoffChannel {
            task_id: self.task_id,
            holder_bot_id: self.holder_bot_id,
            _state: PhantomData,
        }
    }

    pub fn hand_off(
        self,
        next_bot_id: impl Into<String>,
    ) -> (HandoffChannel<Transferred>, HandoffChannel<Active>) {
        let task_id = self.task_id;
        let transferred = HandoffChannel {
            task_id: task_id.clone(),
            holder_bot_id: self.holder_bot_id,
            _state: PhantomData,
        };
        let next = HandoffChannel {
            task_id,
            holder_bot_id: next_bot_id.into(),
            _state: PhantomData,
        };
        (transferred, next)
    }
}

impl<S> HandoffChannel<S> {
    pub fn task_id(&self) -> &str {
        &self.task_id
    }

    pub fn holder_bot_id(&self) -> &str {
        &self.holder_bot_id
    }
}
