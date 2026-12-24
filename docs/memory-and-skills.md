# 记忆和技能

bro 记住的关于你的事（记忆），和 bro 会的做法（技能）。两者都只是拼进模型 system 提示的文字，不开放任何权限；权限只由 [permissions.md](permissions.md) 里的策略决定。接口字段和报错见 [api.md 的「记忆」「技能」「确认卡」](api.md#memories)，客户端页面见 [client.md](https://github.com/PandaQuQ/robroz-client/blob/main/docs/client.md#memories-page)。

## 记忆

- 三种 `kind`：`profile`（你是谁）、`habit`（你的工作习惯）、`project`（项目记录）。
- `scope` 分三种（PM 定的）：
  - `user` 是**个人资料库**（「关于我」）：关于你的基础信息，所有 bro 都能读。只有你能写（`POST` / `PATCH /api/memories`）。这里只放 `kind: profile`，别的 `kind` 返回 400 `profile_scope_kind`「关于我只能放 profile」。
  - `shared` 是**所有 bro 都记得的记忆**（v0.3，`contract-v0.4.1`，契约只增不改）：只存一份，不给每个 bro 复制。任何 `kind` 都行，不占「关于我」的 1000 字额度，每条照常最多 2000 个字符。只有你能写：bro 提议写 `shared` 的，照样存进它自己名下。技能不收 `shared`（400 `bad_scope`）。
  - `bot:<botId>` 是**这个 bro 自己的记忆**：各个 bro 互相看不到（bro 必须存在）。
- 读的一方（客户端、按契约解析的代码）碰到不认识的 `scope` 字符串不能报错：`robroz_contract::MemoryScope` 反序列化成 `MemoryScope::Other(原值)`，原样显示，再序列化还是原来那个字符串（`MemoryScope::from_wire`、`Memory::scope_kind()` 同理）。`MemoryScope::parse` 仍然严格，宿主机拿它校验写入，不认识的照旧 400。
- `text` 去掉首尾空白后非空，最多 2000 个字符。
- 个人资料库另有一个 1000 字符的额度：`scope: user`、`kept` 或 `pending`、没忘掉的条目，`text` 加起来最多 1000 个字符（按 Unicode 标量值数，和 `memory_too_long` 一样，不按字节）。`POST` / `PATCH` 会让它超过 1000 时返回 400 `profile_memory_full`「关于我最多 1000 个字」，不会悄悄丢掉。已经超过 1000 的旧库，改小或不变的 `PATCH` 仍然可以。
- `sourceTaskId`（可选，`contract-v0.4.1`，契约只增不改）：bro 提议的记忆记下是哪个任务提的；你自己写的不带。
- 旧库迁移（只做一次）：`scope: user` 里没忘掉、`kind` 不是 `profile` 的记忆原地挪走，id、`kind`、`text`、`source`、`status`、时间戳都不变，不复制：
  - `source: bot` 的，按 `approvals` 表里关于它的确认卡（`subject_kind = memory`、`subject_id` = 记忆 id；卡回答过也还在）找到提它的 bro，这个 bro 还在就挪成 `bot:<那个 bro>`，`sourceTaskId` 取卡上的 `task_id`。待确认的那张卡还指着同一条，不新发卡。
  - `source: user` 的，或者 `bot` 的查不到卡、提它的 bro 已经不在了，挪成一条 `shared`。
  - 做完记在 `memory_migrations` 表里（`split_profile_library`），不会再做；不用等有 bro。
- 你自己记的（`POST /api/memories`）直接是 `kept`，`source=user`。bro 提的先是 `pending`，`source=bot`，要在确认卡上点了才算数。
- 「忘掉」是软删：记下忘掉的时间，以后任何列表都不返回。忘掉 `pending` 的记忆时，它那张没回答的确认卡一起关掉，记成 `denied`，`answeredBy` 为 `null`。
- `status` 只能通过确认卡改，`PATCH` 里带了也不理会。
- 代码：`host/src/memories.rs`。

## 技能

- 一项技能是 `slug` + `title` + `instruction`。`slug` 是身份，小写字母、数字和单个连字符，不能以连字符开头或结尾，最多 64 个字符，建了以后不能改。`title` 最多 80 个字符，`instruction` 最多 8000 个字符。
- `scope` 和记忆一样。
- 生命周期同记忆：人写的直接 `kept`，bro 提的先 `pending`。同一个 `slug` 没忘掉时不能再建（409），忘掉以后可以再写一条。
- 技能还要**按群启用**（`PUT /api/groups/{id}/skills/{slug}`）才会进提示。`kept` 但没在这个群启用的技能，这个群里的任务用不到。
- 代码：`host/src/skills.rs`。

## 拼进提示

接了模型时，宿主机给执行这个任务的 bro 拼 system 提示（`host/src/pump.rs:system_extra`）：

```
<固定开场白 robroz_model::SYSTEM_PROMPT>

About the user:
[profile] 我叫 Panda

You remember:
[habit] 周报用中文
[project] （shared）…
[profile] …

Your skills:
### 写周报 (weekly-report)
先列三点
```

| 段 | 选哪些 | 排序 | 上限 | 代码 |
| --- | --- | --- | --- | --- |
| 个人资料库 | `scope` 为 `user`，`status=kept`，没忘掉 | `updatedAt` 从新到旧 | `text` 合计 1000 个字符，单独算 | `memories::profile_kept`、`profile_prompt_section` |
| 记忆 | 先 `scope` 为 `bot:<执行者>`，再 `shared`；都要 `status=kept`，没忘掉 | 两部分各自 `updatedAt` 从新到旧 | 整段 4000 个字符，两部分共用；碰到第一条放不下的就停 | `memories::kept_for`、`shared_kept`、`prompt_sections` |
| 技能 | 同上，并且**已在该群启用** | `updatedAt` 从新到旧 | 整段 8000 个字符 | `skills::kept_for`、`prompt_section` |

- 超过上限时不截半条；个人资料库和技能段仍按从新到旧丢掉最旧的整条。
- `You remember:` 整段不超过 4000 字符时，按原顺序全量注入；**超过 4000 字符时启用按任务相关度检索**（见下节「超 4000 字符检索」）。
- 一条都没有时不加这一段；没有记忆时技能段直接接在开场白后面。
- `pending`、`rejected` 和忘掉的都不进去。
- 没接模型时（没设 `ROBROZ_MODEL_KEY`）不拼，也不影响回显。

### 超 4000 字符检索（默认本地 FTS5，向量可选）

当执行任务的 bro 名下记忆（`bot:<执行者>` + `shared`，`status=kept` 且未忘掉）拼出 `You remember:` 超过 4000 字符时，宿主机用当前任务 prompt 做检索，在 4000 字符预算内优先塞进最相关的整条记忆（个人资料库 `About the user:` 的 1000 字符独立预算不变，始终全量前置）：

- **检索范围**：仅限该 bro 自己的 `bot:<执行者>` 与 `shared` 的 `kept` 未忘掉条目，绝不跨 bro 检索。
- **默认模式 `fts5`（本地免费，默认开启）**：
  - 使用 SQLite FTS5 虚拟表（`memories_fts`，随记忆新增/修改/软删/审批状态变更同步），以当前任务 prompt 为查询按 BM25 相关度排序（同分时 `bot:<执行者>` 优先于 `shared`，再按 `updatedAt` 从新到旧）。
  - 按排序依次装入 4000 字符预算，装不下的单条跳过、绝不截半条；若命中条数未填满预算（或无命中），再按 `updatedAt` 从新到旧（先 `bot:<执行者>` 后 `shared`）补齐剩余未选中的条目。
- **可选模式 `vector` / `hybrid`（默认关闭）**：
  - 通过环境变量 `ROBROZ_MEMORY_RETRIEVAL` 显式开启（见 [configuration.md](configuration.md#memory-retrieval)），调用 OpenAI 兼容的 `{baseUrl}/embeddings` 接口生成向量并缓存于 SQLite（按 `(memory_id, updated_at, model)` 键控，修改记忆自动失效）。
  - `vector` 按余弦相似度排序；`hybrid` 用 RRF（Reciprocal Rank Fusion）合并 FTS5 与向量排序。
- **强制降级**：`vector` / `hybrid` 未配齐、嵌入接口报错或超时（默认 `ROBROZ_MEMORY_EMBED_TIMEOUT_MS=5000`）时，**绝不阻塞或失败当前任务**；宿主机记录脱敏告警日志并自动退回本地 `fts5`（无命中再退回最新优先）。
- **契约影响**：只改宿主机侧 prompt 选取逻辑与环境变量配置，`/api/memories` 与 `robroz-contract` 现有字段零破坏。代码：`host/src/memory_retrieval.rs`。

## bro 怎么提议

bro 不能直接写记忆或技能，只能在 prompt 或模型回复里写一行提议：

```
robroz-memory:{"kind":"habit","text":"周报用中文","scope":"user"}
robroz-skill:{"slug":"weekly-report","title":"写周报","instruction":"先列三点","scope":"user"}
```

- 记忆的 `kind`、`text` 必填；技能的 `slug`、`title`、`instruction` 必填；`scope` 都可省，默认 `bot:<执行这个任务的 bro>`。
- bro 提的记忆一律存进它自己的 `bot:<执行这个任务的 bro>`，不管那一行写的是什么 `scope`。写了 `scope: user` 或 `scope: shared` 的不拒收，改存到它自己名下，确认卡上也显示成它自己的记忆。写了别的 bro 的也一样。`scope` 写法不对或 bro 不存在的照旧跳过。技能提议不变，那一行写的 `scope` 照用，`user` 也可以。
- runner 把它们写进群目录 `tasks/{taskId}/proposals.jsonl`，每行 `{"type":"memory",…}` 或 `{"type":"skill",…}`。这些行不进 `result.txt`。
- 任务成功跑完（`done` 且没有 `failure`）后宿主机读这个文件，读完就删。没跑完、卡住、带 `failure` 的任务提的都不收。
- 不收（直接跳过、不报错、不影响任务）：JSON 不对、`type` 不认识、必填字段不对或超长、`scope` 写法不对或 bro 不存在；已有同 `scope`、同 `kind`、同样文字（连续空白算一个）且没忘掉的记忆，不论状态；已有同 `slug` 且没忘掉的技能，不论状态。
- 一个任务最多收前 20 条，记忆和技能合计（`PROPOSALS_PER_TASK_MAX`）。
- 每收一条存一条 `pending` 的记忆或技能，再发一张 `confirm` 卡。代码：`host/src/proposals.rs`。

## 确认卡

- 回答用审批卡的接口：`POST /api/approvals/{confirmId}/approve` 是「记下／保存」，变成 `kept`；`/deny` 是「不用」，变成 `rejected`，记录留着但不进提示，bro 也不会再提同一条。只能答一次，再答 409「已经答过了」。
- 列表里 `pending` 条目带 `confirmId`，用它调这两个接口，聊天里那张卡会跟着变。
- 卡上的内容（记忆的 `kind`、`text`、`scope`；技能的 `slug`、`title`、`instruction`、`scope`）是条目**现在**的样子，`pending` 时 `PATCH` 改了会再推一次。
- 存在和审批卡同一张表，但只以 `confirm` 事件出现，不影响状态卡的 `waitingFor`。新卡算一条未读。
- 技能卡点了「保存」只是变成 `kept`，还要在群里启用才会进提示。
