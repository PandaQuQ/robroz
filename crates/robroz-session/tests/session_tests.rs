use robroz_session::protocols::{
    self, DELEGATED_HANDOFF, PROTOCOL_VERSION_V1, REVIEW_LOOP, TASK_WITH_APPROVAL,
};
use robroz_session::typestate::{ApprovalChannel, HandoffChannel};
use robroz_session::{
    merge_local, project, validate, GlobalBranch, GlobalType, Label, LocalBranch, LocalType,
    MonitorSnapshot, PayloadSort, Role, SessionError, SessionMonitor,
};

fn r(s: &str) -> Role {
    Role::from(s)
}

fn l(s: &str) -> Label {
    Label::from(s)
}

#[test]
fn validate_rejects_self_communication() {
    let g = GlobalType::Send {
        from: r("host"),
        to: r("host"),
        label: l("ping"),
        payload: PayloadSort::Unit,
        next: Box::new(GlobalType::End),
    };
    assert_eq!(
        validate(&g),
        Err(SessionError::SelfCommunication { role: r("host") })
    );
}

#[test]
fn validate_rejects_empty_choice() {
    let g = GlobalType::Choice {
        from: r("bro"),
        to: r("host"),
        branches: vec![],
    };
    assert_eq!(
        validate(&g),
        Err(SessionError::EmptyChoice {
            from: r("bro"),
            to: r("host"),
        })
    );
}

#[test]
fn validate_rejects_duplicate_label() {
    let g = GlobalType::Choice {
        from: r("bro"),
        to: r("host"),
        branches: vec![
            GlobalBranch {
                label: l("done"),
                payload: PayloadSort::Text,
                next: GlobalType::End,
            },
            GlobalBranch {
                label: l("done"),
                payload: PayloadSort::Unit,
                next: GlobalType::End,
            },
        ],
    };
    assert_eq!(
        validate(&g),
        Err(SessionError::DuplicateLabel {
            from: r("bro"),
            to: r("host"),
            label: l("done"),
        })
    );
}

#[test]
fn validate_rejects_unbound_rec_var() {
    let g = GlobalType::Send {
        from: r("user"),
        to: r("host"),
        label: l("go"),
        payload: PayloadSort::Unit,
        next: Box::new(GlobalType::Var("missing".into())),
    };
    assert_eq!(
        validate(&g),
        Err(SessionError::UnboundRecVar {
            var: "missing".into(),
        })
    );
}

#[test]
fn validate_rejects_unguarded_recursion() {
    let direct = GlobalType::Rec {
        var: "t".into(),
        body: Box::new(GlobalType::Var("t".into())),
    };
    assert_eq!(
        validate(&direct),
        Err(SessionError::UnguardedRecursion { var: "t".into() })
    );

    let nested = GlobalType::Rec {
        var: "t".into(),
        body: Box::new(GlobalType::Rec {
            var: "u".into(),
            body: Box::new(GlobalType::Var("t".into())),
        }),
    };
    assert_eq!(
        validate(&nested),
        Err(SessionError::UnguardedRecursion { var: "t".into() })
    );
}

#[test]
fn projection_rejects_unprojectable_third_role_divergence() {
    // Classic MPST counterexample: p -> q chooses l1/l2, and uninvolved r tries
    // to *send* different labels (l3 vs l4) without being notified first.
    let g = GlobalType::Choice {
        from: r("p"),
        to: r("q"),
        branches: vec![
            GlobalBranch {
                label: l("l1"),
                payload: PayloadSort::Unit,
                next: GlobalType::Send {
                    from: r("r"),
                    to: r("q"),
                    label: l("l3"),
                    payload: PayloadSort::Unit,
                    next: Box::new(GlobalType::End),
                },
            },
            GlobalBranch {
                label: l("l2"),
                payload: PayloadSort::Unit,
                next: GlobalType::Send {
                    from: r("r"),
                    to: r("q"),
                    label: l("l4"),
                    payload: PayloadSort::Unit,
                    next: Box::new(GlobalType::End),
                },
            },
        ],
    };
    assert!(matches!(
        validate(&g),
        Err(SessionError::MergeConflict { role, .. }) if role == r("r")
    ));
}

#[test]
fn merge_local_merges_external_choices_and_rejects_conflicts() {
    let t1 = LocalType::Branch {
        from: r("host"),
        branches: vec![LocalBranch {
            label: l("b_msg"),
            payload: PayloadSort::Text,
            next: LocalType::End,
        }],
    };
    let t2 = LocalType::Branch {
        from: r("host"),
        branches: vec![LocalBranch {
            label: l("a_msg"),
            payload: PayloadSort::Unit,
            next: LocalType::End,
        }],
    };
    let merged = merge_local(&r("user"), t1, t2).expect("disjoint branches from same sender merge");
    match merged {
        LocalType::Branch { from, branches } => {
            assert_eq!(from, r("host"));
            let labels: Vec<&str> = branches.iter().map(|b| b.label.as_str()).collect();
            assert_eq!(labels, vec!["a_msg", "b_msg"]);
        }
        other => panic!("expected merged Branch, got {other:?}"),
    }

    // Payload mismatch on shared label must conflict.
    let c1 = LocalType::Branch {
        from: r("host"),
        branches: vec![LocalBranch {
            label: l("x"),
            payload: PayloadSort::Text,
            next: LocalType::End,
        }],
    };
    let c2 = LocalType::Branch {
        from: r("host"),
        branches: vec![LocalBranch {
            label: l("x"),
            payload: PayloadSort::Unit,
            next: LocalType::End,
        }],
    };
    assert!(matches!(
        merge_local(&r("user"), c1, c2),
        Err(SessionError::MergeConflict { .. })
    ));
}

#[test]
fn all_builtin_protocols_validate_and_project_cleanly() {
    for name in [TASK_WITH_APPROVAL, DELEGATED_HANDOFF, REVIEW_LOOP] {
        let (ver, global) = protocols::by_name(name).expect("built-in protocol exists");
        assert_eq!(ver, PROTOCOL_VERSION_V1);
        let roles = validate(&global).unwrap_or_else(|e| panic!("{name} failed validate: {e}"));
        assert!(roles.len() >= 3);
        for role in &roles {
            let local = project(&global, role)
                .unwrap_or_else(|e| panic!("{name} failed project({role}): {e}"));
            assert_ne!(local, LocalType::End, "{name} role {role} should be active");
        }
    }
}

#[test]
fn monitor_task_with_approval_interrupt_snapshot_restore_and_complete() {
    let global = protocols::task_with_approval();
    let mut mon = SessionMonitor::new(TASK_WITH_APPROVAL, PROTOCOL_VERSION_V1, &global, 32)
        .expect("init monitor");

    // Before submit_task, the human `user` is expected to initiate.
    let init_wait = mon.awaiting_human().expect("user starts session");
    assert_eq!(init_wait.role, r("user"));
    assert_eq!(init_wait.expected_labels, vec![l("submit_task")]);

    let out = mon
        .step(
            &r("user"),
            &r("host"),
            &l("submit_task"),
            PayloadSort::TaskRef,
        )
        .unwrap();
    assert!(out.awaiting_human.is_none());
    assert!(!out.completed);

    mon.step(&r("host"), &r("bro"), &l("dispatch"), PayloadSort::TaskRef)
        .unwrap();
    mon.step(
        &r("bro"),
        &r("host"),
        &l("request_approval"),
        PayloadSort::ApprovalRequest,
    )
    .unwrap();
    let interrupted = mon
        .step(
            &r("host"),
            &r("user"),
            &l("approval_card"),
            PayloadSort::ApprovalRequest,
        )
        .unwrap();

    let hi = interrupted
        .awaiting_human
        .expect("must interrupt for user approval");
    assert_eq!(hi.role, r("user"));
    assert_eq!(
        hi.expected_labels,
        vec![l("approve"), l("deny"), l("expire")]
    );

    // Crash-safe snapshot -> JSON -> restore round-trip.
    let json = serde_json::to_string(&mon.snapshot()).unwrap();
    let snap: MonitorSnapshot = serde_json::from_str(&json).unwrap();
    let mut restored = SessionMonitor::restore(&global, snap).expect("restore monitor");
    assert_eq!(restored.step_count(), 4);
    assert!(restored.awaiting_human().is_some());

    // Resume after approval, then complete.
    restored
        .step(
            &r("user"),
            &r("host"),
            &l("approve"),
            PayloadSort::ApprovalDecision,
        )
        .unwrap();
    restored
        .step(
            &r("host"),
            &r("bro"),
            &l("approved"),
            PayloadSort::ApprovalDecision,
        )
        .unwrap();
    restored
        .step(&r("bro"), &r("host"), &l("complete"), PayloadSort::Text)
        .unwrap();
    let done = restored
        .step(&r("host"), &r("user"), &l("deliver"), PayloadSort::Text)
        .unwrap();
    assert!(done.completed);
    assert!(done.awaiting_human.is_none());

    // Post-terminal transitions must fail with SessionAlreadyEnded.
    assert_eq!(
        restored.step(
            &r("user"),
            &r("host"),
            &l("submit_task"),
            PayloadSort::TaskRef
        ),
        Err(SessionError::SessionAlreadyEnded)
    );
}

#[test]
fn monitor_rejects_invalid_transitions_payload_mismatch_and_budget() {
    let global = protocols::delegated_handoff();
    let mut mon = SessionMonitor::new(DELEGATED_HANDOFF, PROTOCOL_VERSION_V1, &global, 3)
        .expect("init monitor");

    // Wrong payload sort.
    assert_eq!(
        mon.step(&r("user"), &r("host"), &l("submit_task"), PayloadSort::Text),
        Err(SessionError::PayloadMismatch {
            label: l("submit_task"),
            expected: PayloadSort::TaskRef,
            actual: PayloadSort::Text,
        })
    );

    // Out-of-order transition (bro_a cannot complete before dispatch).
    assert!(matches!(
        mon.step(&r("bro_a"), &r("host"), &l("complete"), PayloadSort::Text),
        Err(SessionError::InvalidTransition { .. })
    ));

    // Unknown role.
    assert_eq!(
        mon.step(
            &r("ghost"),
            &r("host"),
            &l("submit_task"),
            PayloadSort::TaskRef
        ),
        Err(SessionError::RoleNotInProtocol { role: r("ghost") })
    );

    // Advance 3 steps to hit max_steps = 3, then 4th step must fail.
    mon.step(
        &r("user"),
        &r("host"),
        &l("submit_task"),
        PayloadSort::TaskRef,
    )
    .unwrap();
    mon.step(
        &r("host"),
        &r("bro_a"),
        &l("dispatch"),
        PayloadSort::TaskRef,
    )
    .unwrap();
    mon.step(
        &r("bro_a"),
        &r("host"),
        &l("handoff"),
        PayloadSort::HandoffBrief,
    )
    .unwrap();
    assert_eq!(
        mon.step(
            &r("host"),
            &r("bro_b"),
            &l("dispatch_handoff"),
            PayloadSort::HandoffBrief
        ),
        Err(SessionError::StepBudgetExceeded { max_steps: 3 })
    );
}

#[test]
fn monitor_review_loop_revises_then_approves() {
    let global = protocols::review_loop();
    let mut mon = SessionMonitor::new(REVIEW_LOOP, PROTOCOL_VERSION_V1, &global, 32).unwrap();

    mon.step(
        &r("user"),
        &r("host"),
        &l("submit_task"),
        PayloadSort::TaskRef,
    )
    .unwrap();
    mon.step(&r("host"), &r("bro"), &l("dispatch"), PayloadSort::TaskRef)
        .unwrap();
    // Round 1: request_changes -> loop back.
    mon.step(&r("bro"), &r("host"), &l("submit_draft"), PayloadSort::Text)
        .unwrap();
    mon.step(
        &r("host"),
        &r("reviewer"),
        &l("review_request"),
        PayloadSort::Text,
    )
    .unwrap();
    mon.step(
        &r("reviewer"),
        &r("host"),
        &l("request_changes"),
        PayloadSort::ReviewVerdict,
    )
    .unwrap();
    mon.step(
        &r("host"),
        &r("user"),
        &l("revision_pending"),
        PayloadSort::ReviewVerdict,
    )
    .unwrap();
    mon.step(
        &r("host"),
        &r("bro"),
        &l("revise"),
        PayloadSort::ReviewVerdict,
    )
    .unwrap();
    // Round 2: approve -> deliver -> end.
    mon.step(&r("bro"), &r("host"), &l("submit_draft"), PayloadSort::Text)
        .unwrap();
    mon.step(
        &r("host"),
        &r("reviewer"),
        &l("review_request"),
        PayloadSort::Text,
    )
    .unwrap();
    mon.step(
        &r("reviewer"),
        &r("host"),
        &l("approve"),
        PayloadSort::ReviewVerdict,
    )
    .unwrap();
    mon.step(
        &r("host"),
        &r("bro"),
        &l("accepted"),
        PayloadSort::ReviewVerdict,
    )
    .unwrap();
    let done = mon
        .step(&r("host"), &r("user"), &l("deliver"), PayloadSort::Text)
        .unwrap();
    assert!(done.completed);
}

#[test]
fn typestate_channels_happy_paths() {
    let apr = ApprovalChannel::new("apr_01");
    assert_eq!(apr.id(), "apr_01");
    let resolved = apr.approve();
    assert_eq!(resolved.id(), "apr_01");

    let h = HandoffChannel::new("task_01", "bot_a");
    let (transferred, next) = h.hand_off("bot_b");
    assert_eq!(transferred.holder_bot_id(), "bot_a");
    assert_eq!(next.holder_bot_id(), "bot_b");
    let completed = next.deliver();
    assert_eq!(completed.task_id(), "task_01");
}
