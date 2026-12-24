# Session Protocols (`robroz-session` Private Component)

Status: **Proposed** (v0.4). Baseline `main` at `9fe9ad4` (`contract-v0.4.3`). If a description of
current code disagrees with the tree or with [api.md](../api.md),
[persistence.md](../persistence.md), or [multi-agent.md](multi-agent.md), the
code wins.

This document specifies the formal protocol layer for multi-agent orchestration
in `robroz`. It combines **Multiparty Session Types (MPST)** (global types,
role projection with external-choice merging, Endpoint Finite State Machines,
and hybrid session verification) with **durable state-graph checkpointing and
human-in-the-loop interrupts** (as popularized by LangGraph).

## Goals and Invariants

1. **No fifth task state.** Protocol execution maps onto the existing four task
   states (`queued`, `running`, `blocked`, `done`). Human-in-the-loop protocol
   interrupts use the existing `blocked` state and existing `Approval` /
   `Choice` / `Confirm` cards.
2. **Additive contract only.** Existing v0.2/v0.3 wire types, routes, and
   events are unchanged. `GET /api/sessions/{id}/protocol` is read-only and
   additive.
3. **Standalone private pure-Rust component.** `robroz-session` lives in a
   dedicated private repository (`PandaQuQ/robroz-session`) with zero async
   runtime, database, or network dependencies (only `serde` for serialization
   and snapshots). Public `PandaQuQ/robroz` consumes it behind an optional
   Cargo feature (`protocol-session`, off by default) so public builds always
   succeed without private credentials, while authenticated CI and deployments
   enable the full protocol engine.
6. **Protocol-guided token & latency reduction.** EFSM state transitions drive
   tool schema masking, projection-scoped context slicing, zero-LLM
   `ControlOnly` synchronization, event-driven agent-to-agent `TransitionHook`
   dispatch, and zero-LLM watchdog timers (eliminating polling routines and
   manual stall nudging).
4. **Compile-time affine safety inside Rust, runtime EFSM monitoring at the
   boundary.** Rust's move semantics enforce single-use state transitions at
   compile time for host-internal endpoints (`approvals.rs`, `handoff.rs`),
   upgrading Java-style runtime `LinearityException` checks to zero-cost
   typestate. Because LLM outputs and external clients are outside the Rust
   type checker, `SessionMonitor` validates all runtime transitions against
   projected local EFSMs.
5. **Per-user isolation.** `protocol_sessions` and `protocol_checkpoints` are
   scoped to `user_id`; `GET /api/sessions/{id}/protocol` returns `404` for
   sessions belonging to another user.

---

## 1. `robroz-session` Core Data Model

### 1.1 Roles, Labels, and Payload Sorts

`User` and `Admin` are first-class protocol roles alongside `Host` and each
`Bro`. Treating humans as protocol participants is what unifies MPST
choreographies with durable human-in-the-loop interrupts.

```rust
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

    pub fn is_human(&self) -> bool {
        matches!(self.0.as_str(), Self::USER | Self::ADMIN)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct Label(pub String);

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
```

### 1.2 Global Types (`GlobalType`)

A `GlobalType` describes the entire multiparty conversation from a global
perspective:

```rust
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum GlobalType {
    /// Directed single message: `from -> to : label(payload). next`
    /// Equivalent to a 1-branch `Choice`, kept explicit for readability.
    Send {
        from: Role,
        to: Role,
        label: Label,
        payload: PayloadSort,
        next: Box<GlobalType>,
    },
    /// Directed choice initiated by `from` to `to`:
    /// `from -> to : { l_i(S_i). G_i }_{i in I}`
    Choice {
        from: Role,
        to: Role,
        branches: Vec<GlobalBranch>,
    },
    /// Recursive protocol binder: `mu var. body`
    Rec {
        var: String,
        body: Box<GlobalType>,
    },
    /// Recursive variable reference: `var`
    Var(String),
    /// Terminated protocol: `end`
    End,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GlobalBranch {
    pub label: Label,
    pub payload: PayloadSort,
    pub next: GlobalType,
}
```

### 1.3 Local Types (`LocalType`)

Projecting a `GlobalType` onto a single participant yields its `LocalType`—the
exact sequence of internal choices (`Select`, sending) and external choices
(`Branch`, receiving) that role must follow:

```rust
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum LocalType {
    /// Internal choice (send): `to ! { l_i(S_i). T_i }`
    Select {
        to: Role,
        branches: Vec<LocalBranch>,
    },
    /// External choice (receive): `from ? { l_i(S_i). T_i }`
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
```

### 1.4 Errors (`SessionError`)

```rust
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SessionError {
    SelfCommunication { role: Role },
    EmptyChoice { from: Role, to: Role },
    DuplicateLabel { from: Role, to: Role, label: Label },
    UnboundRecVar { var: String },
    UnguardedRecursion { var: String },
    MergeConflict { role: Role, detail: String },
    RoleNotInProtocol { role: Role },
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
    StepBudgetExceeded { max_steps: u32 },
}
```

---

## 2. Well-Formedness Checks

`validate(g: &GlobalType) -> Result<Vec<Role>, SessionError>` checks a global
protocol before projection or compilation and returns its sorted participant
set:

1. **No self-communication.** Every `Send` and `Choice` satisfies `from != to`;
   otherwise `SelfCommunication`.
2. **Non-empty, single-initiator choice.** Every `Choice` has `branches.len()
   >= 1`, with one sender `from` and one receiver `to`; otherwise `EmptyChoice`.
3. **Unique branch labels.** Within each `Choice`, all `branch.label` values
   are distinct; otherwise `DuplicateLabel`.
4. **Closed and guarded recursion (contractivity).**
   - Every `Var(v)` must be bound by an enclosing `Rec { var: v, .. }`;
     otherwise `UnboundRecVar`.
   - Every path from `Rec { var: v, .. }` to `Var(v)` must cross at least one
     `Send` or `Choice` before reaching `Var(v)` (rejecting `mu t. t` and
     unguarded mutual recursion); otherwise `UnguardedRecursion`.
5. **Global projectability.** For every `role` participating in `g`,
   `project(g, role)` must succeed. Protocols where an uninvolved role would
   need to act differently across branches without being notified fail here
   with `MergeConflict`.

---

## 3. Projection and External-Choice Merging

`project(g: &GlobalType, role: &Role) -> Result<LocalType, SessionError>`
implements standard MPST projection with merging:

| Global construct | Condition | Projected `LocalType` for `r` |
| --- | --- | --- |
| `End` | always | `LocalType::End` |
| `Var(v)` | always | `LocalType::Var(v)` |
| `Rec { var, body }` | `r` appears in `body` | `LocalType::Rec { var, body: project(body, r)? }` (simplified to `End` if projection is `Var(var)` or `End`) |
| `Rec { var, body }` | `r` not in `body` | `LocalType::End` |
| `Send { from, to, label, payload, next }` | `r == from` | `Select { to, branches: [(label, payload, project(next, r)?)] }` |
| `Send { from, to, label, payload, next }` | `r == to` | `Branch { from, branches: [(label, payload, project(next, r)?)] }` |
| `Send { from, to, .., next }` | `r != from && r != to` | `project(next, r)?` |
| `Choice { from, to, branches }` | `r == from` | `Select { to, branches: branches.map(b => (b.label, b.payload, project(b.next, r)?)) }` |
| `Choice { from, to, branches }` | `r == to` | `Branch { from, branches: branches.map(b => (b.label, b.payload, project(b.next, r)?)) }` |
| `Choice { from, to, branches }` | `r != from && r != to` | Fold `merge_local(acc, project(b.next, r)?)` across all branches |

### External-Choice Merge (`merge_local`)

1. **`[mrg-id]` (Identity).** If `t1 == t2` (structural equality), return `Ok(t1)`.
2. **`[mrg-bra]` (Branch merge).** If both are `LocalType::Branch` from the
   **same** `from` role:
   - Labels present only in `t1` or only in `t2` are kept in the merged branch
     list (sorted deterministically by `Label`).
   - Labels present in both `t1` and `t2` must carry the exact same
     `PayloadSort`; their continuations are merged recursively via
     `merge_local(next1, next2)`.
3. **`[mrg-rec]` (Recursive merge).** If both are `LocalType::Rec` with the
   same `var` name, merge their bodies recursively.
4. **All other pairs** (e.g., two `Select` with different labels or targets,
   two `Branch` from different senders, `Select` vs `Branch`, or `End` vs
   non-`End`) return `Err(SessionError::MergeConflict)`.

This guarantees that an uninvolved role `r` can only behave differently across
branches if the same upstream sender explicitly distinguishes those branches to
`r` via distinct incoming labels.

---

## 4. EFSM Compilation and `SessionMonitor`

### 4.1 Endpoint Finite State Machine (`Efsm`)

Each projected `LocalType` compiles deterministically into an `Efsm`:

```rust
pub type StateId = u32;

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

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TransitionMode {
    /// Wakes the sending/receiving agent's LLM turn.
    AgentTurn,
    /// Pure host-side synchronization (e.g., `[mrg-bra]` labels such as
    /// `skip_handoff`, `accepted`, `revision_pending`): advances the EFSM
    /// deterministically with 0 LLM tokens and never wakes the target agent.
    ControlOnly,
    /// Driven by a host-side non-LLM event source (CI check, webhook, timer).
    ExternalEvent,
    /// Mechanical middle step (build, test, lint, schema check, format)
    /// executed directly by `host` in Rust/subprocess, writing into the next
    /// typed artifact slot with 0 LLM tokens.
    HostTransform,
    /// Driven by a human participant (`User` / `Admin`) via structured card.
    HumanInput,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EfsmTransition {
    pub label: Label,
    pub payload: PayloadSort,
    pub mode: TransitionMode,
    pub target: StateId,
}

impl Efsm {
    /// Returns the exact set of labels legal from `state`, used by `host` for
    /// state-scoped tool masking and compact prompt suffixes.
    pub fn allowed_labels(&self, state: StateId) -> Vec<&Label> { /* ... */ }
}
```

Compilation rules:
- `LocalType::End` allocates (or reuses) a `Terminal` state with no outgoing
  transitions.
- `LocalType::Select { to, branches }` allocates a `Send { to }` state and
  compiles each branch's target state.
- `LocalType::Branch { from, branches }` allocates a `Recv { from }` state and
  compiles each branch's target state.
- `LocalType::Rec { var, body }` binds `var` to the entry `StateId` of `body`;
  `LocalType::Var(var)` resolves directly to that `StateId` as a back-edge.
  Guarded recursion ensures no epsilon cycles and a finite state graph.

### 4.2 Runtime `SessionMonitor`

`SessionMonitor` tracks the joint state vector of all roles in a running
session and enforces protocol conformance, linearity, and bounded progress at
runtime:

```rust
pub struct SessionMonitor {
    protocol_name: String,
    protocol_version: u32,
    efsms: BTreeMap<Role, Efsm>,
    current: BTreeMap<Role, StateId>,
    step_count: u32,
    max_steps: u32,
}

pub struct StepOutcome {
    pub step_count: u32,
    pub current: BTreeMap<Role, StateId>,
    pub awaiting_human: Option<HumanInterrupt>,
    pub effects: Vec<MonitorEffect>,
    pub completed: bool,
}

pub struct HumanInterrupt {
    pub role: Role,
    pub expected_labels: Vec<Label>,
}

/// Deterministic idempotency key `(session_id, step_seq, label)` so host
/// deduplicates webhook retries or restarts before waking any agent.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct EffectId {
    pub session_id: String,
    pub step_seq: u32,
    pub label: Label,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EventSource {
    Timer,
    Webhook,
    GitHubCheck,
    RoutineTrigger,
}

/// Pure effect descriptions emitted by `SessionMonitor` and executed by `host`
/// (keeping `robroz-session` 100% IO-free).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum MonitorEffect {
    /// Agent-to-agent `TransitionHook`: immediately wakes the next ready
    /// non-human role without a Supervisor LLM or manual nudging. Never
    /// emitted for `TransitionMode::ControlOnly` transitions.
    DispatchAgent {
        effect_id: EffectId,
        role: Role,
        expected_labels: Vec<Label>,
        payload_sort: PayloadSort,
        /// Pre-mounted typed artifact slots whose ownership transfers linearly
        /// to `role` on dispatch (zero-copy handoff).
        slot_refs: Vec<SlotRef>,
    },
    /// Mechanical middle step executed by `host` without waking any agent.
    RunHostTransform {
        effect_id: EffectId,
        transform_id: String,
        input_slots: Vec<SlotRef>,
        output_slot: SlotRef,
    },
    /// Routine / external-event hook: host listens in pure Rust (0 LLM tokens)
    /// and feeds the matched event back into `SessionMonitor::on_event()`.
    AwaitEvent {
        effect_id: EffectId,
        source: EventSource,
        match_key: String,
        expected_labels: Vec<Label>,
    },
    /// Zero-LLM watchdog SLA: host indexes `next_deadline_at` in SQLite and
    /// calls `SessionMonitor::on_timeout()` when idle exceeds
    /// `idle_timeout_secs`. Retries/nudges up to `max_nudges` (default `1`,
    /// bounded by `max_steps`), then escalates to `escalate_to`.
    ScheduleDeadline {
        effect_id: EffectId,
        role: Role,
        idle_timeout_secs: u64,
        max_nudges: u8,
        escalate_to: Role,
    },
    /// Pauses the session on a structured human card (`TaskState::Blocked`).
    AwaitHuman {
        effect_id: EffectId,
        role: Role,
        expected_labels: Vec<Label>,
    },
}
```

`SessionMonitor::step(&mut self, from: &Role, to: &Role, label: &Label, payload: PayloadSort) -> Result<StepOutcome, SessionError>`:
1. Reject if all roles are already in `Terminal` (`SessionAlreadyEnded`).
2. Reject if `step_count >= max_steps` (`StepBudgetExceeded`) — bounds
   recursive loops and prevents infinite multi-bro handoff or review cycles.
3. Look up `from`'s current `EfsmState`: must be `Send { to: expected_to }`
   with `expected_to == to` and a transition matching `label` and `payload`.
4. Look up `to`'s current `EfsmState`: must be `Recv { from: expected_from }`
   with `expected_from == from` and a transition matching `label` and `payload`.
5. Atomically advance `current[from]` and `current[to]` to their respective
   `target` states and increment `step_count`.
6. Compute `completed` (every role is in `Terminal`) and `awaiting_human()`
   (true when no non-human role has an enabled outgoing `Send` transition whose
   peer is ready to `Recv`, and at least one human role `User`/`Admin` has an
   enabled `Send` transition).

`SessionMonitor::on_event(&mut self, source: EventSource, match_key: &str, label: &Label, payload: PayloadSort) -> Result<StepOutcome, SessionError>`
advances an `ExternalEvent` transition when a host webhook, CI status check, or
routine trigger fires (replacing periodic LLM polling routines).

`SessionMonitor::on_timeout(&mut self, role: &Role) -> Result<StepOutcome, SessionError>`
handles an expired `ScheduleDeadline`: if `nudge_count < max_nudges` (default
`1`) and `step_count < max_steps`, it increments `nudge_count` and emits a
deterministic `DispatchAgent` nudge; otherwise it emits `AwaitHuman` targeting
`escalate_to` (`User` or `Admin`) so stalled sessions self-heal or surface
without manual monitoring and without unbounded retry loops.

`SessionMonitor::snapshot(&self) -> MonitorSnapshot` and
`SessionMonitor::restore(protocol, snapshot)` enable crash-safe persistence
across host restarts.

### 4.3 Protocol-Guided Token & Latency Reduction

1. **State-Scoped Tool Masking & Prompt Cache Preservation:** Before each LLM
   call, `host` queries `Efsm::allowed_labels(current_state)` and exposes only
   the tool schemas / structured output labels legal in that state. Static
   system instructions remain at the prompt prefix (preserving KV/prompt
   cache), with only a ~20–30 token allowed-actions suffix appended at the tail.
2. **Zero-Token Deterministic Routing & `ControlOnly` Sync:** Host-side routing
   edges (`dispatch`, `handoff -> dispatch_handoff`) and `[mrg-bra]`
   synchronization labels (`skip_handoff`, `accepted`, `revision_pending`,
   marked `TransitionMode::ControlOnly`) advance the EFSM directly in Rust with
   0 LLM tokens and never wake the target agent.
3. **Projection-Scoped Context Slicing (\(O(N^2) 	o O(N)\)):** Downstream
   roles (`bro_b`, `reviewer`) receive only the typed `PayloadSort` projected
   to them (`HandoffBrief` with bounded fields, `ReviewVerdict` with diff
   pointers) instead of inheriting the upstream role's full tool-call
   transcript.
4. **Structured UI Cards & Fail-Fast Guards:** Human choices map directly from
   `expected_labels` to structured Approval/Choice cards; illegal transitions
   and `max_steps` violations are rejected in Rust before invoking any LLM.

### 4.4 Zero-Copy Handoff: Typed Artifact Slots & `HostTransform`

In conventional multi-agent orchestration, handing off a completed step incurs
two redundant LLM stages: the upstream agent burns a turn writing a natural-
language summary, and the downstream agent burns turns reading that summary and
re-locating files. `robroz-session` collapses both stages to zero via **typed
shared artifact slots** with **affine write-ownership transfer**:

```rust
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct SlotRef {
    pub slot_id: String,
    pub sort: PayloadSort,
    /// Optional byte/line/diff selector so host mounts only the exact slice.
    pub slice_spec: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArtifactSlotMeta {
    pub slot_id: String,
    pub sort: PayloadSort,
    pub owner: Role,
    pub version: u32,
    pub schema_hash: String,
    pub content_ref: String,
}
```

1. **Eliminate upstream prose handoff:** A protocol step declares its output
   slot (e.g., `Slot<GitPatchRef>`, `Slot<SchemaJson>`, `Slot<TestReport>`).
   When the upstream agent's final tool call writes and schema-validates the
   slot, `SessionMonitor` automatically captures the write and advances the
   EFSM — no extra LLM turn is spent writing a handoff summary.
2. **Eliminate downstream re-discovery:** When `SessionMonitor` emits
   `MonitorEffect::DispatchAgent { role, slot_refs, expected_labels, .. }`,
   `host` pre-mounts the exact typed slice referenced by `slot_refs` (exact
   diff hunks, line ranges, AST/schema excerpt) together with `allowed_labels`
   into the downstream role's first turn, and linearly transfers slot write
   ownership (`owner: bro_a -> bro_b`) to prevent concurrent dirty writes. The
   downstream agent acts on turn 1 with zero exploration overhead.
3. **Eliminate mechanical middle agents (`HostTransform`):** Transitions marked
   `TransitionMode::HostTransform` emit `MonitorEffect::RunHostTransform`.
   `host` runs deterministic compilation, test suites, linters, or formatters
   directly in Rust/subprocess, writes the result into `output_slot`, and feeds
   the outcome straight back into `SessionMonitor::step()` with 0 LLM tokens.

---

## 5. Rust Affine Typestate Endpoint API

In Java Scribble toolchains, endpoint linearity must be checked at runtime via
`LinearityException`. In Rust, `robroz_session::typestate` encodes the
two highest-risk host state machines as zero-cost affine typestates consuming
`self` by value (marked `#[must_use]`):

### 5.1 Approval Typestate (`approvals.rs`)

```rust
pub struct Pending;
pub struct Resolved;

#[must_use = "an ApprovalChannel<Pending> must be resolved (approve, deny, or expire)"]
pub struct ApprovalChannel<S> {
    approval_id: String,
    _state: PhantomData<S>,
}

impl ApprovalChannel<Pending> {
    pub fn new(approval_id: impl Into<String>) -> Self { /* ... */ }
    pub fn approve(self) -> ApprovalChannel<Resolved> { /* ... */ }
    pub fn deny(self) -> ApprovalChannel<Resolved> { /* ... */ }
    pub fn expire(self) -> ApprovalChannel<Resolved> { /* ... */ }
}
// ApprovalChannel<Resolved> exposes id() only; no further transitions exist.
```

Once resolved, the `Pending` handle is moved and cannot be double-approved,
re-denied, or expired after resolution.

### 5.2 Handoff Typestate (`handoff.rs`)

```rust
pub struct Active;
pub struct Transferred;
pub struct Completed;

#[must_use = "a HandoffChannel<Active> must either deliver or hand off"]
pub struct HandoffChannel<S> {
    task_id: String,
    holder_bot_id: String,
    _state: PhantomData<S>,
}

impl HandoffChannel<Active> {
    pub fn new(task_id: impl Into<String>, holder_bot_id: impl Into<String>) -> Self { /* ... */ }
    pub fn deliver(self) -> HandoffChannel<Completed> { /* ... */ }
    pub fn hand_off(self, next_bot_id: impl Into<String>) -> (HandoffChannel<Transferred>, HandoffChannel<Active>) { /* ... */ }
}
// HandoffChannel<Transferred> and HandoffChannel<Completed> have no send/deliver methods.
```

Once `BroA` calls `hand_off(bro_b)`, `BroA`'s `Active` handle is consumed and
replaced by `Transferred`, preventing post-handoff writes at compile time while
minting the sole `Active` handle for `BroB`.

---

## 6. Built-in Protocols and Host Integration (LangGraph-Style Checkpointing)

### 6.1 Built-in Global Protocols

`robroz_session::protocols` ships three validated, pre-projected global
protocols (version `1`):

1. **`task_with_approval`** (roles: `user`, `host`, `bro`):
   - `user -> host : submit_task(TaskRef)`
   - `host -> bro : dispatch(TaskRef)`
   - `mu loop. bro -> host : {`
     - `complete(Text). host -> user : deliver(Text). end`
     - `request_approval(ApprovalRequest). host -> user : approval_card(ApprovalRequest). user -> host : {`
       - `approve(ApprovalDecision). host -> bro : approved(ApprovalDecision). loop`
       - `deny(ApprovalDecision). host -> bro : denied(ApprovalDecision). loop`
       - `expire(ApprovalDecision). host -> bro : expired(ApprovalDecision). loop`
       `}`
     - `request_choice(ChoiceRequest). host -> user : choice_card(ChoiceRequest). user -> host : answer_choice(ChoiceAnswer). host -> bro : choice_answered(ChoiceAnswer). loop`
     `}`
2. **`delegated_handoff`** (roles: `user`, `host`, `bro_a`, `bro_b`):
   - `user -> host : submit_task(TaskRef)`
   - `host -> bro_a : dispatch(TaskRef)`
   - `bro_a -> host : {`
     - `complete(Text). host -> bro_b : skip_handoff(Unit). host -> user : deliver(Text). end`
     - `handoff(HandoffBrief). host -> bro_b : dispatch_handoff(HandoffBrief). bro_b -> host : complete(Text). host -> user : deliver(Text). end`
     `}`
   - `host -> bro_b : skip_handoff(Unit)` ensures `bro_b` merges both branches
     from `host` via `[mrg-bra]` (`skip_handoff` vs `dispatch_handoff`) with no
     `End`-vs-`Branch` conflict. (For multi-hop handoffs, `host` enforces
     `max_steps` on the session monitor.)
3. **`review_loop`** (roles: `user`, `host`, `bro`, `reviewer`):
   - `user -> host : submit_task(TaskRef)`
   - `host -> bro : dispatch(TaskRef)`
   - `mu rev. bro -> host : submit_draft(Text). host -> reviewer : review_request(Text). reviewer -> host : {`
     - `approve(ReviewVerdict). host -> bro : accepted(ReviewVerdict). host -> user : deliver(Text). end`
     - `request_changes(ReviewVerdict). host -> bro : revise(ReviewVerdict). host -> user : revision_pending(ReviewVerdict). rev`
     `}`
   - Both `bro` (`accepted` vs `revise`) and `user` (`deliver` vs
     `revision_pending`) merge via `[mrg-bra]` on disjoint labels from `host`,
     keeping `review_loop` 100% projectable across all four roles.

### 6.2 SQLite Persistence (`protocol_sessions` and `protocol_checkpoints`)

Added via additive migration in `host` SQLite storage:

```sql
CREATE TABLE IF NOT EXISTS protocol_sessions (
    id                  TEXT PRIMARY KEY,
    user_id             TEXT NOT NULL,
    group_id            TEXT NOT NULL,
    protocol_name       TEXT NOT NULL,
    protocol_version    INTEGER NOT NULL DEFAULT 1,
    role_bindings_json  TEXT NOT NULL,
    current_states_json TEXT NOT NULL,
    step_count          INTEGER NOT NULL DEFAULT 0,
    max_steps           INTEGER NOT NULL DEFAULT 64,
    status              TEXT NOT NULL CHECK (status IN ('active', 'interrupted', 'completed', 'violated')),
    interrupt_kind      TEXT CHECK (interrupt_kind IN ('approval', 'choice', 'confirm') OR interrupt_kind IS NULL),
    interrupt_ref_id    TEXT,
    awaiting_event_key  TEXT,
    next_deadline_at    TEXT,
    nudge_count         INTEGER NOT NULL DEFAULT 0,
    last_error          TEXT,
    created_at          TEXT NOT NULL,
    updated_at          TEXT NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_protocol_sessions_user_group
    ON protocol_sessions (user_id, group_id, updated_at DESC);

CREATE INDEX IF NOT EXISTS idx_protocol_sessions_deadline
    ON protocol_sessions (status, next_deadline_at)
    WHERE status = 'active' AND next_deadline_at IS NOT NULL;

CREATE INDEX IF NOT EXISTS idx_protocol_sessions_event
    ON protocol_sessions (awaiting_event_key)
    WHERE awaiting_event_key IS NOT NULL;

CREATE TABLE IF NOT EXISTS protocol_checkpoints (
    id          INTEGER PRIMARY KEY AUTOINCREMENT,
    session_id  TEXT NOT NULL REFERENCES protocol_sessions(id) ON DELETE CASCADE,
    seq         INTEGER NOT NULL,
    from_role   TEXT NOT NULL,
    to_role     TEXT NOT NULL,
    label       TEXT NOT NULL,
    states_json TEXT NOT NULL,
    event_id    TEXT,
    created_at  TEXT NOT NULL,
    UNIQUE (session_id, seq)
);

CREATE TABLE IF NOT EXISTS protocol_artifact_slots (
    session_id   TEXT NOT NULL REFERENCES protocol_sessions(id) ON DELETE CASCADE,
    slot_id      TEXT NOT NULL,
    payload_sort TEXT NOT NULL,
    owner_role   TEXT NOT NULL,
    version      INTEGER NOT NULL DEFAULT 1,
    schema_hash  TEXT NOT NULL,
    content_ref  TEXT NOT NULL,
    slice_spec   TEXT,
    updated_at   TEXT NOT NULL,
    PRIMARY KEY (session_id, slot_id)
);
```

- `id` equals the `task_id` for task-scoped sessions so clients and operators
  can query `/api/sessions/{taskId}/protocol` without an extra lookup.
- Every successful `SessionMonitor::step()` writes a `protocol_checkpoints` row
  and updates `protocol_sessions` in the same SQLite transaction.

### 6.3 Human-in-the-Loop Interrupt and Resume

This mirrors LangGraph's `interrupt()` / `Command(resume=...)` model while
staying strictly inside `robroz`'s existing task and card lifecycle:

1. **Interrupt.** When a bro calls a risky action or asks a choice, `host`
   advances `SessionMonitor` with `request_approval` / `request_choice` and
   `approval_card` / `choice_card`. `StepOutcome.awaiting_human` becomes
   `Some(HumanInterrupt { role: "user", expected_labels: ["approve", "deny", "expire"] })`.
   `host` persists the checkpoint, sets `protocol_sessions.status = 'interrupted'`,
   stores `interrupt_kind` and `interrupt_ref_id` (the card id), and puts the
   task into `TaskState::Blocked`.
2. **Resume.** When the owner answers the card (or `ROBROZ_APPROVAL_TTL_SECS`
   expires it in `approvals.rs`), `host` loads `protocol_sessions`, reconstructs
   `SessionMonitor` from `current_states_json`, feeds the `User -> Host`
   transition (`approve` / `deny` / `expire` / `answer_choice`) followed by
   `Host -> Bro`, writes the new checkpoints, clears `interrupt_*`, sets
   `status = 'active'`, and wakes `pump.rs`.
3. **Crash recovery.** If `host` restarts while a session is `interrupted`,
   answering the still-open card seamlessly restores the monitor from SQLite
   with zero lost state.

### 6.4 Host Integration Hooks

- `host/src/approvals.rs`: wraps approval resolution in
  `ApprovalChannel<Pending>` and reports `request_approval` / `approval_card` /
  `approve` / `deny` / `expire` transitions to `SessionMonitor`.
- `host/src/handoff.rs`: wraps handoff transfer in `HandoffChannel<Active>` and
  reports `handoff` / `dispatch_handoff` / `complete` transitions.
- `host/src/pump.rs`: creates a `protocol_sessions` row when a task starts,
  advances `submit_task` / `dispatch` / `deliver`, and records any
  `SessionError` in `protocol_sessions.last_error` + `status = 'violated'`
  (non-fatal audit mode by default in v0.4 so existing flows cannot break).

---

## 7. Read-Only HTTP API

### `GET /api/sessions/{id}/protocol`

- **Auth:** Bearer token required. Enforces `protocol_sessions.user_id == caller.user_id`.
- **Errors:** `404 session_not_found` if no session exists for `{id}` or it
  belongs to another user.
- **Response (`200 OK`, `application/json`):**

```json
{
  "sessionId": "task_01...",
  "protocolName": "task_with_approval",
  "protocolVersion": 1,
  "status": "interrupted",
  "stepCount": 4,
  "maxSteps": 64,
  "roleBindings": {
    "user": "usr_01...",
    "host": "host",
    "bro": "bot_01..."
  },
  "currentStates": {
    "user": 1,
    "host": 4,
    "bro": 2
  },
  "awaitingHuman": {
    "role": "user",
    "expectedLabels": ["approve", "deny", "expire"],
    "interruptKind": "approval",
    "interruptRefId": "apr_01..."
  },
  "checkpoints": [
    {
      "seq": 1,
      "fromRole": "user",
      "toRole": "host",
      "label": "submit_task",
      "createdAt": "2026-12-24T15:00:00Z"
    }
  ],
  "efsms": {
    "user": { "role": "user", "initial": 0, "states": [] },
    "host": { "role": "host", "initial": 0, "states": [] },
    "bro": { "role": "bro", "initial": 0, "states": [] }
  }
}
```

Clients (`robroz-client`) can render the protocol progress bar and EFSM step
card directly from `currentStates`, `checkpoints`, `awaitingHuman`, and `efsms`
without duplicating protocol logic.

---

## 8. Private Component Packaging and Delivery Split

### 8.1 Standalone Private Repository (`PandaQuQ/robroz-session`)

`robroz-session` is hosted in its own **private** repository
(`PandaQuQ/robroz-session`) and consumed by public `PandaQuQ/robroz` as an
**optional Cargo dependency** gated behind feature `protocol-session` (disabled
by default):

```toml
# host/Cargo.toml (conceptual; pinned by git tag or commit rev)
[features]
default = []
protocol-session = ["dep:robroz-session"]

[dependencies]
robroz-session = { git = "https://github.com/PandaQuQ/robroz-session.git", tag = "v0.1.0", optional = true }
```

- **Public builds stay green:** `cargo build` / `cargo test` in public `robroz`
  without `--features protocol-session` compiles cleanly with zero private
  credentials (using a thin no-op adapter behind `#[cfg(not(feature = "protocol-session"))]`).
- **Authenticated self-fetch:** `robroz` CI and production builds pass a
  read-only Fine-grained PAT or Deploy Key via CI secret / Docker BuildKit
  `--mount=type=secret` (never copied into image layers or committed files) and
  build with `--features protocol-session`.

### 8.2 PR-A: `PandaQuQ/robroz-session` (Private Pure-Rust Crate)
- Implement `GlobalType`, `LocalType`, `validate`, `project` + `merge_local`
  (`[mrg-id]`, `[mrg-bra]`, `[mrg-rec]`), `Efsm::from_local` + `allowed_labels`,
  `TransitionMode` (`AgentTurn` / `ControlOnly` / `ExternalEvent` / `HumanInput`),
  `SessionMonitor` (`step`, `on_event`, `on_timeout`, `Vec<MonitorEffect>` with
  `EffectId`, `snapshot`/`restore`, `awaiting_human`),
  `typestate::{ApprovalChannel, HandoffChannel}`, and built-in
  `protocols::{task_with_approval, delegated_handoff, review_loop}`.
- **Required tests:**
  - Well-formedness rejects self-send, empty choice, duplicate label, unbound
    `Var`, and unguarded `Rec`.
  - Projection succeeds for all 3 built-in protocols and for `[mrg-bra]`
    external-choice merge; rejects unprojectable third-role divergence with
    `MergeConflict`.
  - `SessionMonitor` accepts valid traces, rejects out-of-order / wrong-role /
    wrong-payload / post-terminal transitions, enforces `max_steps`, emits zero
    `DispatchAgent` effects for `ControlOnly` labels, emits `DispatchAgent`
    (`TransitionHook` with `slot_refs` and linear slot-ownership transfer) for
    ready non-human roles, emits `RunHostTransform` for `HostTransform` edges,
    handles `on_event` and `on_timeout` (`max_nudges` escalation), and
    round-trips `snapshot`/`restore`.
  - Typestate compile-fail doc-tests (`compile_fail`) proving a resolved
    `ApprovalChannel` or transferred `HandoffChannel` cannot be reused.

### 8.3 PR-B: `robroz` Host Integration (`--features protocol-session`)
- Add `protocol_sessions` (including `awaiting_event_key`, `next_deadline_at`,
  `nudge_count`) and `protocol_checkpoints` SQLite tables (idempotent
  migration, zero impact on existing rows).
- Wire `approvals.rs`, `handoff.rs`, and `pump.rs` behind
  `#[cfg(feature = "protocol-session")]` to execute `Vec<MonitorEffect>` with
  `EffectId` deduplication, state-scoped tool masking, and a pure-Rust SQL
  watchdog loop scanning `next_deadline_at` (0 LLM tokens).
- Expose `GET /api/sessions/{id}/protocol` with per-user isolation.
- **Required tests:**
  - Public default build (`cargo test` without `protocol-session`) passes with
    no private git access.
  - End-to-end `task_with_approval` interrupt -> simulated restart (reload from
    SQLite) -> resume -> `completed`.
  - End-to-end `delegated_handoff` `TransitionHook` auto-dispatch, `skip_handoff`
    `ControlOnly` zero-wakeup verification, and `max_steps` loop guard.
  - Watchdog timeout test: `on_timeout` emits 1 nudge then escalates to
    `AwaitHuman`; duplicate `EffectId` is ignored.
  - Per-user isolation test: another user receives `404 session_not_found`.

---

## References

- N. Yoshida and L. Gheri, *A Very Gentle Introduction to Multiparty Session
  Types*, Imperial College London.
- R. Hu, *Distributed Programming Using Java APIs Generated from Session Types*
  (Scribble Endpoint API generation, EFSM, and hybrid session verification),
  Chapter 13, River Publishers.
- B. C. Pierce, *Types and Programming Languages*, MIT Press (progress,
  preservation, and subtyping foundations).
- LangGraph state-graph checkpointing and human-in-the-loop `interrupt` /
  `resume` execution model.
