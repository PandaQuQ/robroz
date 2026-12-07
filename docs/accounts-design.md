# Multi-user accounts design

Status: **Design, pending Panda's review.** Docs only. This page does not change code or the contract.

This is a reconstruction of `robroz-accounts-design.md`, the v0.3 multi-user
accounts design that was lost when the Dell host was wiped. It is rebuilt from
the known decisions listed below and from the code on `main` at `24f4205`.
Where a description of current code disagrees with [`api.md`](api.md),
[`permissions.md`](permissions.md), or `crates/robroz-contract`, those win.
简体中文版：[zh-CN/accounts-design.md](zh-CN/accounts-design.md).

## Known decisions

> **Decision, 2026-11-27 (Panda): users are fully isolated.**
>
> - Groups, bros, tasks, messages, approval cards, memories and DMs belong to
>   their owner. A user cannot join, see or post in another user's group, and
>   cannot see another user's bros.
> - Any request for another user's resource (group, bro, task, card, file, MCP
>   config) returns **404**, never 403, so existence is not revealed. List
>   endpoints (`GET /api/groups`, `GET /api/bros`, unread, events, streams)
>   return only the caller's own resources.
> - Admins manage users, tokens and host-wide settings only. They do not see
>   other users' groups or bros through the API; any exception needs Panda's
>   approval.

Later decisions folded in for v0.3:

- **Roles:** `admin` and `member`. `/api/mcp/servers`, `/api/mcp/servers/{id}/test`
  and `/api/mcp/servers/{id}/tools` become role-restricted. Today every caller
  reaches them.
- **Cards with no owning bro:** the fallback arm of `may_answer` lets anyone
  answer such a card today. In v0.3 only an admin may.
- **Allow-rule changes:** `POST /api/settings/review-rules` and
  `DELETE /api/settings/review-rules/{id}` are a proposal only: they raise a
  `rule_add` / `rule_delete` confirmation card, and an admin approves it.
  Whether members may propose at all is still open (known issue
  [#210](https://github.com/PandaQuQ/robroz/pull/210)).
- **Compatibility:** v0.2 single-token mode stays unchanged. Accounts are
  opt-in. Per-user tokens are stored hashed and never logged. The contract is
  additive only.
- **Usage stats** ([#230](https://github.com/PandaQuQ/robroz/issues/230)):
  per user. Everyone, admins included, sees only their own (PM
  decision, applied to #238).
- **Token-failure rate limiting** is tracked in
  [#234](https://github.com/PandaQuQ/robroz/issues/234), not designed here.

## 1. Current state on `main` (`24f4205`)

The v0.2 accounts, first part, already shipped
([#174](https://github.com/PandaQuQ/robroz/pull/174), see `CHANGELOG.md`):

- A `users` table: `id`, `name`, `role` (`admin` / `member`), `created_at`.
  The migration creates one bootstrap admin, `local-admin`
  (`host/src/users.rs:25-40`, `robroz_contract::BOOTSTRAP_ADMIN_ID`).
- Every request is that admin. The env token (`ROBROZ_TOKEN` /
  `ROBROZ_TOKEN_FILE`) and loopback without a token both resolve to it. The
  `CurrentUser` on a request is only set in-process (tests), never from the
  wire (`host/src/users.rs:1-12, 52-61`).
- `GET /api/me` returns the caller (`host/src/users.rs:127-145`).
- Bros have an owner: `bots.owner_user_id`; rows without one belong to the
  bootstrap admin (`host/src/users.rs:83-95`). `GET /api/bros` lists only the
  caller's bros (`host/src/bros.rs:263-277`). Renaming a bro, opening its DM
  and adding it to a group are owner-only and answer 403 `not_bro_owner` with
  `ownerUserId` / `ownerName` (`host/src/bros.rs:112-124, 285-360`).
- A DM is between one user and one bro (`groups.dm_user_id`, `dm_bot_id`;
  `host/src/bros.rs:15, 37`). Person messages record `author_user_id`
  (`host/src/lib.rs:919-929`).

**Authentication.** One shared bearer token from `ROBROZ_TOKEN` or
`ROBROZ_TOKEN_FILE` (not both), at least 16 characters, compared in constant
time; `ApiToken`'s `Debug` is redacted (`host/src/auth.rs`). When a token is
set, every `/api` request needs `Authorization: Bearer …`; missing or wrong is
401 with `WWW-Authenticate: Bearer` (`host/src/auth.rs:104-119`). A
non-loopback listener without a token refuses to start and exits 2
(`host/src/auth.rs:86-94`, `host/src/main.rs:86-88, 101`).

**Where the caller is not checked yet** (every caller is `local-admin`, so this
has no effect today, but it is what accounts must add):

| Endpoint | Today | Code |
| --- | --- | --- |
| `GET /api/groups` | Lists every group, DMs included | `host/src/lib.rs:736-758` |
| `GET /api/groups/{id}/events`, `/stream`, `/unread`, `/read`, `/tasks`, `/say`, `/messages`, `/schedules` | No caller check; only "group exists" | `host/src/lib.rs:1198-1235`, `host/src/stream.rs:266`, `host/src/unread.rs:80-125` |
| `GET /api/groups/{id}/members`, `/search`; `PATCH` / `DELETE /api/groups/{id}` | Caller checked, but a group the caller has no part in is **403** `not_group_member` / `not_group_creator`; an **admin can see every group** | `host/src/groups.rs:122-160, 166-252, 540-575` |
| `PATCH /api/bros/{id}`, `POST /api/bros/{id}/dm` | Another user's bro is **403** `not_bro_owner` | `host/src/bros.rs:285-360` |
| `GET /api/approvals/{id}` | No caller check | `host/src/approvals.rs:146` |
| `POST /api/approvals/{id}/approve` and `/deny` | Owner-only; settings cards admin-only; fallback arm allows anyone | `host/src/approvals.rs:766-801` |
| `/api/mcp/servers`, `…/{id}`, `…/{id}/test`, `…/{id}/tools`, `…/{id}/approve-command` | No caller check; global catalog | `host/src/mcp.rs:639-850` |
| `GET/PUT /api/groups/{id}/mcp…` | No caller check | `host/src/mcp.rs:852-931` |
| `/api/memories`, `/api/skills` | No caller check; `scope=user` means every bro on the host | `host/src/memories.rs:3-10, 36-47` |
| `POST /api/queue/{id}/remove` | Follow-up (#241, the busy-time queue): no caller check yet, same as `/say`. With accounts on it must check that the caller can see the group, and answer 404 otherwise | `host/src/queue.rs` (#241, not merged yet) |
| `GET /api/groups/{id}/handoffs/{handoffId}/transcript` | Follow-up (#245, hand-offs): no caller check yet, only "group exists", same as `/events`. With accounts on it must check that the caller can see the group, and answer 404 otherwise | `host/src/handoff.rs:transcript_route` |
| `POST` / `DELETE /api/settings/review-rules…` | No role check; raises a card | `host/src/review/rules.rs:116-157` |

`may_answer` in detail (`host/src/approvals.rs:766-801`): unknown card →
`Ok` (404 later); card of an existing bro → only that bro's owner; settings card
(`botId` = `settings`) → admin only; **last arm** (a card whose bro no longer
exists) → `Ok`, anyone. `docs/permissions.md:48` already says v0.3 will make
that last arm admin-only and that deleting a bro will mark its pending cards
expired.

Files: there is no file download route in the host router
(`host/src/lib.rs:436-530`). The isolation rule for files refers to group
volumes (`{ROBROZ_VOLUMES}/{groupId}`) and control files, which only the host
and runners touch.

## 2. Goals and non-goals

**Goals.** Let a small team share one self-hosted host. Each person has their
own tokens and sees only their own groups, bros, tasks, cards and memories.
Existing v0.2 setups (one `ROBROZ_TOKEN`, or loopback without a token) keep
working unchanged.

**Non-goals.** No SaaS and no second tenant (`tenant_id` stays `local`,
`host/src/lib.rs:66`). No SSO, OAuth or email verification. No passwords. No
per-user model keys. No shared groups between users (ruled out by the
2026-11-27 decision).

## 3. Data model (proposal, additive)

- `users`: already exists. Add `disabled_at` (nullable).
- New `tokens`: `id`, `user_id`, `name` (device label), `prefix`, `hash`,
  `created_at`, `last_used_at`, `revoked_at`.
- `bots.owner_user_id`, `groups.created_by`, `groups.dm_user_id`,
  `messages.author_user_id`: already exist.
- `group_reads` is keyed by `group_id` only (`host/src/unread.rs:20-24`). With
  isolated groups each group has one owner, so one read position is enough.
- Memories and skills: `scope=user` today means every bro on the host
  (`host/src/memories.rs:3-10`). It needs an owner column so each user's
  `user` scope is their own (see open question 5).
- `approvals`: record who proposed a settings card, so an admin can see who
  asked (see section 6).

No `group_people` table: groups are not shared between users.

## 4. Tokens

- Each user may have several personal tokens, one per device. The host
  generates a high-entropy secret, shows it once, and stores only a hash
  (for example SHA-256; `sha2` is already a dependency of `robroz-mcp` and
  `robroz-policy`). A short `prefix` lets the token be named in a list.
  Hashes are compared in constant time, as `ApiToken::matches` does
  (`host/src/auth.rs:48-55`).
- Tokens are never logged, never put in an error, and never returned after
  creation.
- A revoked token, or a token of a disabled user, is 401, the same as a wrong
  token.
- **Accounts are opt-in.** With no personal tokens in the database, the host
  behaves exactly as v0.2: the env token, or no token on loopback, is
  `local-admin`.
- **v0.2 single-token mode:** `ROBROZ_TOKEN` / `ROBROZ_TOKEN_FILE` keeps
  working and resolves to `local-admin`, which is an admin. How it is stored
  when accounts are enabled: hashed only, upserted on each start (section 9,
  decision 3).
- Failed token attempts: bounded by
  [#234](https://github.com/PandaQuQ/robroz/issues/234) (per IPv4 address or
  IPv6 /64, 429 with `Retry-After`).

## 5. Roles and permissions

Two host roles: `admin` and `member` (`robroz_contract::UserRole`). Admin
manages the host (users, tokens, host-wide settings), not other people's bros.

| Action | Admin | Member |
| --- | --- | --- |
| Manage users (create, rename, role, disable); issue another person's first token | yes | no |
| Manage own tokens | yes | yes |
| Model and search settings (change) | yes | read as today (`hasKey` / `keyLast4` only), if Panda agrees (open question 7) |
| MCP server catalog: list, add, edit, delete, `/test`, `/tools`, stdio `approve-command` | yes | no (open question 6) |
| Allow rules: propose add/delete | yes | open question 4 |
| Allow-rule confirmation cards (`rule_add` / `rule_delete`) | answer | no |
| Create a bro or a group | yes (as themselves) | yes (as themselves) |
| See, rename, delete own groups; own bros | yes | yes |
| See another user's groups, bros, tasks, cards, files, MCP config | **no, 404** | **no, 404** |
| Approve or deny a card | only for bros they own; admin for settings cards and cards with no owning bro | only for bros they own |
| Usage stats | own usage only | own usage only |

The last remaining admin cannot be disabled or demoted.

### Approval cards

- A card of an existing bro: only that bro's owner. Already true
  (`host/src/approvals.rs:790-791`).
- Settings card (`botId` = `settings`): admin only. Already true
  (`host/src/approvals.rs:792-798`).
- Card with no owning bro (fallback arm): admin only in v0.3
  (`host/src/approvals.rs:799`).
- A card in another user's group or DM is 404 for anyone else, rather than the
  403 `approval_forbidden` / `not_owner` that exists today. The owner-only 403
  would only matter for a caller who can see the card but is not the owner;
  under full isolation that case cannot happen (section 9, decision 2).

## 6. Isolation rules

- **404, not 403.** A request for a resource owned by another user gets the
  same 404 body as a resource that does not exist, including the same `code`
  (for example `group_not_found`, `bro_not_found`, `approval_not_found`;
  `crates/robroz-contract/src/error_codes.rs`). The response must not differ in
  body or status, so existence is not revealed.
- **Lists are filtered:** `GET /api/groups`, `GET /api/bros`, `GET /api/unread`,
  events and streams only return the caller's own resources.
- **Admins included.** An admin does not see other users' groups or bros
  through the API (2026-11-27 decision). Today `can_see` lets an admin see
  every non-DM group (`host/src/groups.rs:131`).
- **DMs** stay between one user and their bro.
- **Memories and skills:** listed and injected only for the owner of the bro.
- **Usage** ([#230](https://github.com/PandaQuQ/robroz/issues/230)): per user.
  Everyone, admins included, sees only their own usage. This follows the PM
  decision being applied to the contract PR
  [#238](https://github.com/PandaQuQ/robroz/pull/238): the usage table carries
  `user_id`, and `userId` and group-by-user are removed.
- **MCP:** MCP server configs are host-wide, not owned by a user. "Another
  user's MCP config" in the isolation rule is read as group-level MCP
  enablement (`/api/groups/{id}/mcp`), which follows the group.

## 7. API surface (names only, all additive)

Existing endpoints keep their request and response shapes; only who may call
them and what lists contain changes. Whether narrowing a list for a member
applies only behind the accounts switch (section 9, decision 1).

New endpoints (proposal):

- `GET /api/users`, `POST /api/users`, `PATCH /api/users/{id}`: admin.
  `POST` may return the first token once.
- `GET /api/tokens`, `POST /api/tokens`, `DELETE /api/tokens/{id}`: the
  caller's tokens. `POST` returns the secret once; list items carry `prefix`,
  `name`, `lastUsedAt`, never the secret.

Status codes: **401** is a missing, wrong, revoked or disabled token. **404**
is an unknown resource or another user's resource. **403** stays for "valid
caller, not allowed to do this" where existence is not a secret, such as a
member calling an admin-only settings endpoint.

## 8. Migration

- Additive: new tables and nullable columns, no drops.
- Back up `ROBROZ_DB` before upgrading. Rollback is restore the backup and the
  previous binary; no down-migration.
- Existing groups, bros, DMs, messages, memories and read positions belong to
  the bootstrap admin, as v0.2 already set up.
- A v0.2 client with the same env token keeps working and sees everything the
  bootstrap admin owns, which is all existing data.

## 9. Decisions and open questions

### Decided by the PM

1. **Narrowing lists and 403 to 404 (decided by PM).** Both only apply behind
   the accounts switch. Single-token mode stays byte-identical to v0.2, so the
   contract's additive-only rule is not violated. With accounts on, lists are
   narrowed and the 403s become 404.
2. **Owner-only 403 codes (decided by PM).** With accounts on,
   `approval_forbidden`, `not_owner` and `not_bro_owner` all become 404, so
   another user's resource is not revealed. Single-token mode is unchanged.
   Clarification (PM): under full isolation a user can never see another
   user's bro, so 403 `not_bro_owner` cannot occur in accounts mode.
   Single-token mode keeps 403 `not_bro_owner`, so the mobile client's
   owner-only message (for example "only this bro's owner can change the
   avatar", `mobile/src/api.rs` in
   [robroz-client](https://github.com/PandaQuQ/robroz-client)) still works.
3. **Env token (decided by PM).** `ROBROZ_TOKEN` is stored hashed only, and
   upserted on every start as the admin's `environment` token, so rotating the
   secret takes effect.
8. **`usage_forbidden` (decided by PM).** It is removed from the contract in
   [#238](https://github.com/PandaQuQ/robroz/pull/238).
9. **Loopback without a token (decided by PM).** Once any personal token
   exists, loopback must also send a token.
11. **Accounts switch (decided by PM).** It is explicit configuration. It is
    never turned on automatically by creating a second user.

### Open for Panda

4. **May members propose Allow-rule changes** (#210)? Options: (a) members may
   propose, an admin approves the `rule_add` / `rule_delete` card; (b)
   members get 403 on `POST` / `DELETE /api/settings/review-rules`.
   *PM recommends (a): a member may propose rule changes, and an admin
   approves the card.*
5. **Memories and skills `scope=user`.** Make it per owner with an additive
   column, existing rows going to the bootstrap admin?
   *PM recommends: add an owner column for `scope=user`; legacy data goes to
   the bootstrap admin.*
6. **MCP endpoints for members.** Admin-only for the whole catalog
   (`/api/mcp/servers`, `…/{id}`, `/test`, `/tools`, `approve-command`), or
   may members read the list? And does a member keep enabling MCP on their
   own groups (`/api/groups/{id}/mcp`)?
   *PM recommends: only an admin manages the MCP catalog; members can see the
   list but not the secrets, and can still toggle MCP in their own groups.*
   *Decided by PM, as part of this recommendation: with accounts on, a member
   listing MCP servers gets only `name`, `id` and the enabled state; `url` has
   its query string stripped, and `args` is omitted. Admins and single-token
   mode see them unchanged. This is safe without waiting for
   [#235](https://github.com/PandaQuQ/robroz/issues/235), which still awaits
   Panda.*
7. **Model and search settings.** May members read them (`hasKey` /
   `keyLast4`), or are they admin-only?
   *PM recommends: only an admin can read the model and search settings.*
10. **When a user's account is deleted, what happens to their bros and
    groups?** (a) Export, then delete with the account; (b) transfer to an
    admin. (b) conflicts with "admins do not see other users' bros".
    *PM recommends (a): export first, then delete the account together with
    its bros and groups.*

**Risks, not questions.** Model and MCP secrets stay plaintext in SQLite, as
today. Stdio MCP servers run as child processes of the host. Without a shared
host for builds, checks run in GitHub CI, which is currently failing to start
on every run because of the GitHub Actions incident (cause confirmed).
