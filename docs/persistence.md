# Persistence

Where robroz keeps its data, what survives a restart, a removed container or a deleted group, and how to back it up. This page describes current `main`. If it disagrees with the code, the code wins. The variables and their defaults are listed in [configuration.md](configuration.md#storage-and-containers).

中文：[zh-CN/persistence.md](zh-CN/persistence.md)

## Where data lives

The host keeps data in three places on disk, plus one key file next to the database:

| Location | Variable | Default | What it holds |
| --- | --- | --- | --- |
| Database | `ROBROZ_DB` | `./robroz.db` | One SQLite file: groups, bros, messages, tasks, cards, memories, skills, settings, MCP server configs. |
| Group folders | `ROBROZ_VOLUMES` | `./data/groups` | One folder per group, `ROBROZ_VOLUMES/{groupId}`, mounted writable in the task container at `/workspace`. |
| Control folders | `ROBROZ_CONTROL` | `./data/control` | One folder per task, `ROBROZ_CONTROL/{taskId}`, mounted read-only in the container at `/control`. |
| Web Push key | none | `vapid-private.key` in the database's directory | The host's VAPID private key for Web Push. The host creates it on first start with mode `0600`. It never appears in logs or API responses. |

A relative path is resolved from the host's working directory at startup, so starting the host from another directory looks like another set of data. `ROBROZ_CONTROL` must sit outside `ROBROZ_VOLUMES`, or the host refuses to start.

With the one-command Docker install ([install.md](install.md#one-command-install-docker)), all of them are under `<install dir>/data`: `<install dir>/data/robroz.db`, `<install dir>/data/vapid-private.key`, `<install dir>/data/groups` and `<install dir>/data/control`. The install directory is `~/robroz` by default.

### The database

Main tables, by what they hold:

| Data | Tables |
| --- | --- |
| Groups, bros, memberships | `groups`, `bots`, `memberships`, `users` |
| Messages and search | `messages`, plus the full-text index `messages_fts` |
| Tasks and results | `tasks`, `deliveries`, `turns`, `follow_ups`, `router_plans`, `step_clocks` |
| Cards | `approvals` (approval and confirm cards), `choices`, `review_rules` (allow rules) |
| Routines | `schedules` |
| Memories and skills | `memories`, `skills`, `group_skills` (which skills are enabled in which group), `memory_migrations` (one-time memory migrations already run) |
| Settings | `settings` (model and search settings, including their keys) |
| MCP | `mcp_servers` (including secrets), `group_mcp` (which servers are enabled in which group) |
| Web Push | `push_subscriptions`, plus the sending state `push_pending`, `push_seen_events`, `push_coalesce_state`, `push_rate_log`, and `push_meta` (the fingerprint of the current VAPID public key) |
| Read position and live stream | `group_reads`, `group_changes`, `event_log_meta` |
| Housekeeping | `container_reaps` (containers of deleted tasks still to be stopped), `group_tombstones` (names of deleted groups) |

Notes:

- `group_changes` is only the change log behind the live stream. Once an hour the host keeps the newest row per card and drops rows older than `ROBROZ_EVENT_RETENTION_HOURS` (default 168 hours, 7 days). The cards themselves stay in their own tables.
- On startup the host creates missing tables and adds missing columns. Existing rows are kept ([accounts-design.md](accounts-design.md#8-migration)).
- On startup the host also runs the one-time memory migration; see [Memory](#memory).

### The group folders

Under `ROBROZ_VOLUMES/{groupId}/tasks/{taskId}/`:

| File | Content |
| --- | --- |
| `result.txt` | The task result. A delivery card's `path` points here. |
| `outbound.txt` | Outbound GET requests counted for the task. |
| `intent` | Marks that the run stopped on a blocking line. The host deletes it when the container exits, and clears a leftover before the task's next run. |
| `progress` | The latest progress text for the status card. The host clears it before the next run of the task. |
| `proposals.jsonl` | Memory and skill proposals from this run, one per line. The host reads it when the task is done, and clears it before the task's next run. |

The bros in a group share this folder, and files a bro writes there stay until the group is deleted. The runner can also write other files in `/workspace`; they stay the same way.

### The control folders

Under `ROBROZ_CONTROL/{taskId}/`: `prompt.txt` (the task prompt), `reply.txt` (the model's reply), `takeover` (the takeover marker) and `mcp-pending.json` (a paused MCP tool loop waiting for approval).

## What survives

| Event | Database | Group folders | Control folders |
| --- | --- | --- | --- |
| Host restart | Kept | Kept | Kept |
| Task container removed | Kept | Kept | Kept |
| Group deleted | The group's own rows are deleted; see below | The group's folder `ROBROZ_VOLUMES/{groupId}` is deleted | The control folders of the group's tasks are deleted |

**Host restart.** Everything on disk stays. A task that was running when its container vanished (host or Docker restart, manual `docker rm`) ends as `done` with 「没写出结果」 and is not run again (`host/src/pump.rs`).

**Task container removed.** The host starts each task container with `docker run -d` (no `--rm`) and removes it with `docker rm -f` when the run ends (`host/src/sandbox.rs`). The group folder is a bind mount, so the container's removal does not touch it.

**Group deleted** (`DELETE /api/groups/{id}`, `host/src/groups.rs`). The full list is in [api.md](api.md#delete-apigroupsid).

- Deleted: the group, its messages (and their search index rows), tasks with their turns, follow-ups, router plans and step clocks, deliveries, choice cards, routines, the memberships of this group, the skills and MCP servers enabled in it (only the enablement), its read cursor, and most of its approval cards.
- Kept: bros and their DMs, memories, skills, MCP server configs and secrets, and other groups. Open bro approval cards are kept as expired reminders in the owner's DM, and the group's name is kept in `group_tombstones` for them.
- Files: after the database transaction commits, the host removes the group's volume folder and the deleted tasks' control folders.

## Memory

Memories and skills are rows in the database (`memories`, `skills`), so they survive restarts. Forgetting a memory is a soft delete: the row stays, with `forgotten_at` set, and no list returns it. The rules for memories and skills (who can write one, how bro proposals are confirmed, and how they are selected for the prompt) are in [memory-and-skills.md](memory-and-skills.md).

A memory's `scope` is `user` (the personal profile library, "about me"), `shared` (one memory every bro remembers) or `bot:<botId>` (that bro's own). Other strings can exist in the database; they are listed and can be edited, but are never put into a prompt. The rules are in [memory-and-skills.md](memory-and-skills.md).

**One-time migration.** On the first start of a version that has it, the host moves older `scope` `user` memories whose `kind` is not `profile`, in place: id and timestamps stay, nothing is copied. A `source` `bot` row whose confirm card names a bro that still exists becomes `bot:<that bro>`, with `sourceTaskId` from the card's task. Every other such row becomes one `shared` memory. The run is recorded in `memory_migrations` as `split_profile_library`, so it never repeats (`host/src/memories.rs`). The migration only updates `scope` (and `sourceTaskId`); it deletes no rows.

When a model is configured, the host adds memory paragraphs and a skills section to the system prompt of each task (`host/src/pump.rs`, `memories::prompt_sections`):

- `About the user:` the personal profile library (`scope` `user`, `kept`, not forgotten), newest `updatedAt` first, within 1000 characters of stored `text` (`PROFILE_MEMORY_MAX`).
- `You remember:` the bro's own memories (`bot:<assignee>`), then the `shared` ones, each `kept` and not forgotten, newest `updatedAt` first within each part. Both parts share one budget of 4000 characters, including the header (`MEMORY_PROMPT_MAX`).
- Skills: capped at 8000 characters, including the header (`SKILL_PROMPT_MAX` in `host/src/skills.rs`).

Characters are counted in Unicode scalar values. In each paragraph, the loop stops at the first entry that does not fit, so that entry and every later one are left out. An entry is never cut in half. Entries left out are still in the database and still appear in the memory and skill lists.

## What does not carry over

**Conversation history between tasks.** A new task's model call starts with the system prompt (plus the memory and skills sections) and that task's prompt (`host/src/tools.rs:complete`). Earlier conversations are not added. Two cases on current `main` carry text from earlier in the same exchange:

- A follow-up: a person's message to a bro that still has an open task there joins that task. If the message arrives while a step is running, the next step's prompt quotes that step's reply (`host/src/follow_ups.rs`).
- Group turns: in a round, a later bro's turn prompt quotes the replies of the earlier bros in that round, up to 2000 characters each (`host/src/turns.rs`).

**In-memory state in stdio MCP servers.** A stdio MCP server runs as a child process of the host. The host keeps it running between tasks, stops it after `ROBROZ_MCP_IDLE_SECS` unused (default 600 seconds), and stops all pooled processes when it exits (Ctrl-C or SIGTERM, `host/src/main.rs`). Anything such a server keeps only in its own memory is lost then. robroz has no built-in memory MCP server; its own memories are in the database.

## Backup

There is no automatic backup in the code. Back up by hand, and always before an upgrade.

**The database holds secrets.** `settings` holds the model key and the search key, and `mcp_servers` holds MCP secrets. Store backups as securely as the host itself: same access limits, no shared folders, no public storage.

**The database is in rollback-journal mode.** The host does not change SQLite's journal mode. Pick one of:

1. Stop the host, then copy the database file. If a `robroz.db-journal` file sits next to it, copy that too.
2. While the host is running, use SQLite's online backup:

   ```sh
   sqlite3 robroz.db ".backup robroz-backup.db"
   ```

Do not copy the database file alone while the host is running.

**Back up the Web Push key, encrypted only.** Include `vapid-private.key` in every backup, but only in an encrypted backup. Do not leave it out: browser push subscriptions are tied to this key, so a restore without it gives the host a new key and every existing subscription stops working. Restore the key together with the database it was backed up with.

On every start the host compares the SHA-256 fingerprint of the current VAPID public key with the one stored in `push_meta`. If they differ, the key has changed: in one transaction the host deletes every push subscription, every pending notification and the coalescing state, stores the new fingerprint, and writes one `warn:` line to stderr with the number of rows deleted and the first 8 characters of the old and new fingerprints, never key material. Browsers then have to subscribe again. On the first start with Web Push, the host only stores the fingerprint and deletes nothing.

**Back up the folders too.** Copy `groups/` (`ROBROZ_VOLUMES`) and `control/` (`ROBROZ_CONTROL`) together with the database, so delivery paths and task files still match. With the Docker install, copying `<install dir>/data` covers all three and the Web Push key, so that copy must go into an encrypted backup. The API token is in `<install dir>/secrets/robroz_token`; back it up separately if you want to keep it.

## Upgrade and rollback

- Before upgrading, stop the host and take a backup as above.
- Rerunning the install script upgrades the images and recreates the host container. It does not touch `.env`, the token or `data/` ([install.md](install.md#one-command-install-docker)).
- On startup the new host upgrades the schema in place: new tables and columns only.
- Rollback: stop the host, restore the backup (database, `vapid-private.key`, `groups/` and `control/`), and run the previous version. There are no down-migrations ([accounts-design.md](accounts-design.md#8-migration)).
