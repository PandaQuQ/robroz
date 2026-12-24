//! Built-in validated global protocols (version 1) for `robroz` orchestration.

use crate::types::{GlobalBranch, GlobalType, Label, PayloadSort, Role};

pub const PROTOCOL_VERSION_V1: u32 = 1;

pub const TASK_WITH_APPROVAL: &str = "task_with_approval";
pub const DELEGATED_HANDOFF: &str = "delegated_handoff";
pub const REVIEW_LOOP: &str = "review_loop";

fn send(from: &str, to: &str, label: &str, payload: PayloadSort, next: GlobalType) -> GlobalType {
    GlobalType::Send {
        from: Role::from(from),
        to: Role::from(to),
        label: Label::from(label),
        payload,
        next: Box::new(next),
    }
}

fn branch(label: &str, payload: PayloadSort, next: GlobalType) -> GlobalBranch {
    GlobalBranch {
        label: Label::from(label),
        payload,
        next,
    }
}

/// Built-in `task_with_approval` protocol (`user`, `host`, `bro`).
pub fn task_with_approval() -> GlobalType {
    let loop_body = GlobalType::Choice {
        from: Role::from(Role::BRO),
        to: Role::from(Role::HOST),
        branches: vec![
            branch(
                "complete",
                PayloadSort::Text,
                send(
                    Role::HOST,
                    Role::USER,
                    "deliver",
                    PayloadSort::Text,
                    GlobalType::End,
                ),
            ),
            branch(
                "request_approval",
                PayloadSort::ApprovalRequest,
                send(
                    Role::HOST,
                    Role::USER,
                    "approval_card",
                    PayloadSort::ApprovalRequest,
                    GlobalType::Choice {
                        from: Role::from(Role::USER),
                        to: Role::from(Role::HOST),
                        branches: vec![
                            branch(
                                "approve",
                                PayloadSort::ApprovalDecision,
                                send(
                                    Role::HOST,
                                    Role::BRO,
                                    "approved",
                                    PayloadSort::ApprovalDecision,
                                    GlobalType::Var("loop".into()),
                                ),
                            ),
                            branch(
                                "deny",
                                PayloadSort::ApprovalDecision,
                                send(
                                    Role::HOST,
                                    Role::BRO,
                                    "denied",
                                    PayloadSort::ApprovalDecision,
                                    GlobalType::Var("loop".into()),
                                ),
                            ),
                            branch(
                                "expire",
                                PayloadSort::ApprovalDecision,
                                send(
                                    Role::HOST,
                                    Role::BRO,
                                    "expired",
                                    PayloadSort::ApprovalDecision,
                                    GlobalType::Var("loop".into()),
                                ),
                            ),
                        ],
                    },
                ),
            ),
            branch(
                "request_choice",
                PayloadSort::ChoiceRequest,
                send(
                    Role::HOST,
                    Role::USER,
                    "choice_card",
                    PayloadSort::ChoiceRequest,
                    send(
                        Role::USER,
                        Role::HOST,
                        "answer_choice",
                        PayloadSort::ChoiceAnswer,
                        send(
                            Role::HOST,
                            Role::BRO,
                            "choice_answered",
                            PayloadSort::ChoiceAnswer,
                            GlobalType::Var("loop".into()),
                        ),
                    ),
                ),
            ),
        ],
    };

    send(
        Role::USER,
        Role::HOST,
        "submit_task",
        PayloadSort::TaskRef,
        send(
            Role::HOST,
            Role::BRO,
            "dispatch",
            PayloadSort::TaskRef,
            GlobalType::Rec {
                var: "loop".into(),
                body: Box::new(loop_body),
            },
        ),
    )
}

/// Built-in `delegated_handoff` protocol (`user`, `host`, `bro_a`, `bro_b`).
///
/// The `complete` branch notifies `bro_b` with `skip_handoff(Unit)` so `bro_b`'s
/// local projection merges cleanly via `[mrg-bra]` from `host`.
pub fn delegated_handoff() -> GlobalType {
    send(
        Role::USER,
        Role::HOST,
        "submit_task",
        PayloadSort::TaskRef,
        send(
            Role::HOST,
            Role::BRO_A,
            "dispatch",
            PayloadSort::TaskRef,
            GlobalType::Choice {
                from: Role::from(Role::BRO_A),
                to: Role::from(Role::HOST),
                branches: vec![
                    branch(
                        "complete",
                        PayloadSort::Text,
                        send(
                            Role::HOST,
                            Role::BRO_B,
                            "skip_handoff",
                            PayloadSort::Unit,
                            send(
                                Role::HOST,
                                Role::USER,
                                "deliver",
                                PayloadSort::Text,
                                GlobalType::End,
                            ),
                        ),
                    ),
                    branch(
                        "handoff",
                        PayloadSort::HandoffBrief,
                        send(
                            Role::HOST,
                            Role::BRO_B,
                            "dispatch_handoff",
                            PayloadSort::HandoffBrief,
                            send(
                                Role::BRO_B,
                                Role::HOST,
                                "complete",
                                PayloadSort::Text,
                                send(
                                    Role::HOST,
                                    Role::USER,
                                    "deliver",
                                    PayloadSort::Text,
                                    GlobalType::End,
                                ),
                            ),
                        ),
                    ),
                ],
            },
        ),
    )
}

/// Built-in `review_loop` protocol (`user`, `host`, `bro`, `reviewer`).
///
/// Both `approve` and `request_changes` notify `bro` and `user` from `host`
/// with disjoint labels (`accepted`/`revise` and `deliver`/`revision_pending`)
/// so all four role projections merge cleanly via `[mrg-bra]`.
pub fn review_loop() -> GlobalType {
    let rev_body = send(
        Role::BRO,
        Role::HOST,
        "submit_draft",
        PayloadSort::Text,
        send(
            Role::HOST,
            Role::REVIEWER,
            "review_request",
            PayloadSort::Text,
            GlobalType::Choice {
                from: Role::from(Role::REVIEWER),
                to: Role::from(Role::HOST),
                branches: vec![
                    branch(
                        "approve",
                        PayloadSort::ReviewVerdict,
                        send(
                            Role::HOST,
                            Role::BRO,
                            "accepted",
                            PayloadSort::ReviewVerdict,
                            send(
                                Role::HOST,
                                Role::USER,
                                "deliver",
                                PayloadSort::Text,
                                GlobalType::End,
                            ),
                        ),
                    ),
                    branch(
                        "request_changes",
                        PayloadSort::ReviewVerdict,
                        send(
                            Role::HOST,
                            Role::USER,
                            "revision_pending",
                            PayloadSort::ReviewVerdict,
                            send(
                                Role::HOST,
                                Role::BRO,
                                "revise",
                                PayloadSort::ReviewVerdict,
                                GlobalType::Var("rev".into()),
                            ),
                        ),
                    ),
                ],
            },
        ),
    );

    send(
        Role::USER,
        Role::HOST,
        "submit_task",
        PayloadSort::TaskRef,
        send(
            Role::HOST,
            Role::BRO,
            "dispatch",
            PayloadSort::TaskRef,
            GlobalType::Rec {
                var: "rev".into(),
                body: Box::new(rev_body),
            },
        ),
    )
}

/// Look up a built-in protocol by name.
pub fn by_name(name: &str) -> Option<(u32, GlobalType)> {
    match name {
        TASK_WITH_APPROVAL => Some((PROTOCOL_VERSION_V1, task_with_approval())),
        DELEGATED_HANDOFF => Some((PROTOCOL_VERSION_V1, delegated_handoff())),
        REVIEW_LOOP => Some((PROTOCOL_VERSION_V1, review_loop())),
        _ => None,
    }
}
