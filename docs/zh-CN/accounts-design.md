# 多用户账号设计

状态：**设计稿，等 Panda 审阅。** 只改文档。本页不改代码，也不改契约。

本页是重建的 `robroz-accounts-design.md`：这份 v0.3 多用户账号设计稿随 Dell 清盘丢失。重建依据是下面列出的已知决定，以及 `main` 上 `24f4205` 的代码。对现状代码的描述如果和 [api.md](../api.md)、[permissions.md](../permissions.md) 或 `crates/robroz-contract` 不一致，以后者为准。英文版：[accounts-design.md](../accounts-design.md)。

## 已知决定

> **2026-11-27 决定（Panda）：用户之间完全隔离。**
>
> - 群、bro、任务、消息、审批卡、记忆和私聊都归各自的 owner。用户不能加入、查看或在别人的群里发言，也看不到别人的 bro。
> - 访问别人的资源（群、bro、任务、卡片、文件、MCP 配置）一律返回 **404**，不返回 403，不暴露资源是否存在。列表接口（`GET /api/groups`、`GET /api/bros`、未读、事件、stream）只返回调用者自己的资源。
> - 管理员只管用户、令牌和宿主级设置，不能通过 API 看到别人的群或 bro；要开例外须经 Panda 同意。

v0.3 另外纳入的决定：

- **角色：** `admin` 和 `member`。`/api/mcp/servers`、`/api/mcp/servers/{id}/test`、`/api/mcp/servers/{id}/tools` 按角色限制。现在任何调用者都能访问。
- **没有所属 bro 的卡：** `may_answer` 的兜底分支现在允许任何人回答这类卡。v0.3 只允许管理员回答。
- **Allow 规则的增删：** `POST /api/settings/review-rules` 和 `DELETE /api/settings/review-rules/{id}` 只是提议：它们生成一张 `rule_add` / `rule_delete` 确认卡，由管理员批准。成员能不能提议仍待定（已知问题 [#210](https://github.com/PandaQuQ/robroz/pull/210)）。
- **兼容：** v0.2 单令牌模式保持不变。账号功能是可选开启的。每人的令牌只存哈希，从不写进日志。契约只增不改。
- **用量统计**（[#230](https://github.com/PandaQuQ/robroz/issues/230)）：用量按人区分：所有人，包括管理员，都只看自己的（PM 决定，正在 #238 中落实）。
- **令牌失败限流**在 [#234](https://github.com/PandaQuQ/robroz/issues/234) 跟踪，本页不设计。

## 1. `main` 现状（`24f4205`）

v0.2 账号的第一部分已经发布（[#174](https://github.com/PandaQuQ/robroz/pull/174)，见 `CHANGELOG.md`）：

- `users` 表：`id`、`name`、`role`（`admin` / `member`）、`created_at`。迁移会建一个引导管理员 `local-admin`（`host/src/users.rs:25-40`，`robroz_contract::BOOTSTRAP_ADMIN_ID`）。
- 每个请求都是这个管理员。环境变量令牌（`ROBROZ_TOKEN` / `ROBROZ_TOKEN_FILE`）和不带令牌的回环访问都解析成它。请求上的 `CurrentUser` 只能由进程内代码（测试）设置，不能从网络请求带进来（`host/src/users.rs:1-12, 52-61`）。
- `GET /api/me` 返回调用者（`host/src/users.rs:127-145`）。
- bro 有主人：`bots.owner_user_id`；没有这一列值的行归引导管理员（`host/src/users.rs:83-95`）。`GET /api/bros` 只列调用者自己的 bro（`host/src/bros.rs:263-277`）。改名、打开私聊、把 bro 拉进群只有主人能做，否则 403 `not_bro_owner`，带 `ownerUserId` / `ownerName`（`host/src/bros.rs:112-124, 285-360`）。
- 私聊在一个用户和一个 bro 之间（`groups.dm_user_id`、`dm_bot_id`；`host/src/bros.rs:15, 37`）。人发的消息记 `author_user_id`（`host/src/lib.rs:919-929`）。

**鉴权。** 一枚共享的 Bearer 令牌，来自 `ROBROZ_TOKEN` 或 `ROBROZ_TOKEN_FILE`（不能两个都设），至少 16 个字符，恒定时间比较；`ApiToken` 的 `Debug` 已脱敏（`host/src/auth.rs`）。设了令牌之后，每个 `/api` 请求都要带 `Authorization: Bearer …`；缺了或错了返回 401，带 `WWW-Authenticate: Bearer`（`host/src/auth.rs:104-119`）。监听非回环地址却没有令牌时拒绝启动，退出码 2（`host/src/auth.rs:86-94`，`host/src/main.rs:86-88, 101`）。

**还没检查调用者的地方**（现在每个调用者都是 `local-admin`，所以今天没有影响，但账号功能必须补上）：

| 接口 | 现状 | 代码 |
| --- | --- | --- |
| `GET /api/groups` | 列出全部群，包括私聊 | `host/src/lib.rs:736-758` |
| `GET /api/groups/{id}/events`、`/stream`、`/unread`、`/read`、`/tasks`、`/say`、`/messages`、`/schedules` | 不检查调用者，只看群是否存在 | `host/src/lib.rs:1198-1235`、`host/src/stream.rs:266`、`host/src/unread.rs:80-125` |
| `GET /api/groups/{id}/members`、`/search`；`PATCH` / `DELETE /api/groups/{id}` | 检查调用者，但和调用者无关的群返回 **403** `not_group_member` / `not_group_creator`；**管理员能看到所有群** | `host/src/groups.rs:122-160, 166-252, 540-575` |
| `PATCH /api/bros/{id}`、`POST /api/bros/{id}/dm` | 别人的 bro 返回 **403** `not_bro_owner` | `host/src/bros.rs:285-360` |
| `GET /api/approvals/{id}` | 不检查调用者 | `host/src/approvals.rs:146` |
| `POST /api/approvals/{id}/approve` 和 `/deny` | 只限主人；设置类卡只限管理员；兜底分支允许任何人 | `host/src/approvals.rs:766-801` |
| `/api/mcp/servers`、`…/{id}`、`…/{id}/test`、`…/{id}/tools`、`…/{id}/approve-command` | 不检查调用者；全局目录 | `host/src/mcp.rs:639-850` |
| `GET/PUT /api/groups/{id}/mcp…` | 不检查调用者 | `host/src/mcp.rs:852-931` |
| `/api/memories`、`/api/skills` | 不检查调用者；`scope=user` 指宿主上所有 bro | `host/src/memories.rs:3-10, 36-47` |
| `POST /api/queue/{id}/remove` | 跟进项（#241，忙时排队）：还没检查调用者，和 `/say` 一样。开了账号以后必须检查调用者能否看到这个群，否则 404 | `host/src/queue.rs`（#241，尚未合并） |
| `GET /api/groups/{id}/handoffs/{handoffId}/transcript` | 跟进项（#245，交接）：还没检查调用者，只看群是否存在，和 `/events` 一样。开了账号以后必须检查调用者能否看到这个群，否则 404 | `host/src/handoff.rs:transcript_route` |
| `POST` / `DELETE /api/settings/review-rules…` | 不检查角色；生成一张卡 | `host/src/review/rules.rs:116-157` |

`may_answer` 细节（`host/src/approvals.rs:766-801`）：卡不存在 → `Ok`（后面返回 404）；卡属于一个还存在的 bro → 只有这个 bro 的主人；设置类卡（`botId` = `settings`）→ 只有管理员；**最后一个分支**（卡的 bro 已经不存在）→ `Ok`，任何人。`docs/permissions.md:48` 已经写明 v0.3 会让最后一个分支只有管理员能回答，并且删除 bro 时把它待处理的卡标为已过期。

文件：宿主路由里没有文件下载接口（`host/src/lib.rs:436-530`）。隔离规则里的「文件」指群目录（`{ROBROZ_VOLUMES}/{groupId}`）和控制文件，只有宿主和 runner 会碰。

## 2. 目标和非目标

**目标。** 让一个小团队共用一台自建宿主。每个人有自己的令牌，只看到自己的群、bro、任务、卡片和记忆。现有 v0.2 部署（一个 `ROBROZ_TOKEN`，或回环不带令牌）保持原样。

**非目标。** 不做 SaaS，不做第二个租户（`tenant_id` 仍是 `local`，`host/src/lib.rs:66`）。不做 SSO、OAuth、邮箱验证。不做密码。不做每人一把模型密钥。用户之间不共享群（2026-11-27 决定已排除）。

## 3. 数据模型（提议，只增）

- `users`：已有。加 `disabled_at`（可空）。
- 新表 `tokens`：`id`、`user_id`、`name`（设备名）、`prefix`、`hash`、`created_at`、`last_used_at`、`revoked_at`。
- `bots.owner_user_id`、`groups.created_by`、`groups.dm_user_id`、`messages.author_user_id`：已有。
- `group_reads` 只以 `group_id` 为主键（`host/src/unread.rs:20-24`）。群隔离之后每个群只有一个 owner，一个已读位置就够。
- 记忆和技能：`scope=user` 现在指宿主上所有 bro（`host/src/memories.rs:3-10`）。需要一个 owner 列，让每个用户的 `user` 范围只属于自己（见待定问题 5）。
- `approvals`：记下是谁提议了设置类卡，管理员能看到是谁提的（见第 6 节）。

不加 `group_people` 表：用户之间不共享群。

## 4. 令牌

- 每个用户可以有多枚个人令牌，一台设备一枚。宿主生成高熵随机密钥，只显示一次，只存哈希（例如 SHA-256；`robroz-mcp` 和 `robroz-policy` 已经依赖 `sha2`）。保留一小段 `prefix`，方便在列表里认出是哪枚。哈希恒定时间比较，和 `ApiToken::matches` 一样（`host/src/auth.rs:48-55`）。
- 令牌从不写进日志、不出现在报错里、创建之后不再返回。
- 已撤销的令牌、已停用用户的令牌，和错误令牌一样返回 401。
- **账号功能可选开启。** 库里没有个人令牌时，宿主表现和 v0.2 完全一样：环境变量令牌，或回环不带令牌，都是 `local-admin`。
- **v0.2 单令牌模式：** `ROBROZ_TOKEN` / `ROBROZ_TOKEN_FILE` 继续可用，解析成 `local-admin`（管理员）。开启账号后只存哈希，每次启动 upsert（第 9 节，决定 3）。
- 令牌失败次数：由 [#234](https://github.com/PandaQuQ/robroz/issues/234) 限制（按 IPv4 地址或 IPv6 /64，429 带 `Retry-After`）。

## 5. 角色和权限

宿主两种角色：`admin` 和 `member`（`robroz_contract::UserRole`）。管理员管宿主（用户、令牌、宿主级设置），不管别人的 bro。

| 操作 | 管理员 | 成员 |
| --- | --- | --- |
| 管理用户（创建、改名、改角色、停用）；给别人发第一枚令牌 | 可以 | 不可以 |
| 管理自己的令牌 | 可以 | 可以 |
| 改模型和搜索设置 | 可以 | 按现状只读（只有 `hasKey` / `keyLast4`），需 Panda 同意（待定问题 7） |
| MCP 服务器目录：列表、添加、修改、删除、`/test`、`/tools`、stdio 的 `approve-command` | 可以 | 不可以（待定问题 6） |
| Allow 规则：提议增删 | 可以 | 待定问题 4 |
| Allow 规则确认卡（`rule_add` / `rule_delete`） | 回答 | 不可以 |
| 建 bro 或群 | 可以（以自己身份） | 可以（以自己身份） |
| 查看、改名、删除自己的群；自己的 bro | 可以 | 可以 |
| 看别人的群、bro、任务、卡片、文件、MCP 配置 | **不可以，404** | **不可以，404** |
| 批准或拒绝卡 | 只限自己 bro 的卡；设置类卡和没有所属 bro 的卡由管理员 | 只限自己 bro 的卡 |
| 用量统计 | 只看自己的 | 只看自己的 |

最后一个管理员不能被停用或降级。

### 审批卡

- 属于一个还存在的 bro 的卡：只有这个 bro 的主人。已实现（`host/src/approvals.rs:790-791`）。
- 设置类卡（`botId` = `settings`）：只有管理员。已实现（`host/src/approvals.rs:792-798`）。
- 没有所属 bro 的卡（兜底分支）：v0.3 只有管理员（`host/src/approvals.rs:799`）。
- 别人的群或私聊里的卡，对其他人返回 404，而不是现在的 403 `approval_forbidden` / `not_owner`。主人专属的 403 只对「看得到卡但不是主人」的调用者有意义；完全隔离下这种情况不会出现（第 9 节，决定 2）。

## 6. 隔离规则

- **404，不是 403。** 请求别人的资源时，返回和资源不存在时完全相同的 404 响应体，包括相同的 `code`（例如 `group_not_found`、`bro_not_found`、`approval_not_found`；`crates/robroz-contract/src/error_codes.rs`）。响应体和状态码都不能有差别，不暴露资源是否存在。
- **列表过滤：** `GET /api/groups`、`GET /api/bros`、`GET /api/unread`、事件和 stream 只返回调用者自己的资源。
- **管理员也一样。** 管理员不能通过 API 看到别人的群或 bro（2026-11-27 决定）。现在 `can_see` 允许管理员看到所有非私聊的群（`host/src/groups.rs:131`）。
- **私聊**仍在一个用户和自己的 bro 之间。
- **记忆和技能：** 只按 bro 的主人列出和注入。
- **用量**（[#230](https://github.com/PandaQuQ/robroz/issues/230)）：按人区分。所有人，包括管理员，都只看自己的用量。这是正在契约 PR [#238](https://github.com/PandaQuQ/robroz/pull/238) 中落实的 PM 决定：用量表带 `user_id`，去掉 `userId` 和按用户分组。
- **MCP：** MCP 服务器配置是宿主全局的，不属于某个用户。隔离规则里的「别人的 MCP 配置」理解为群级的 MCP 启用（`/api/groups/{id}/mcp`），跟随群的归属。

## 7. 接口轮廓（只列名字，全部只增）

已有接口的请求和返回形状不变，只改变谁能调用、列表里有什么。对成员收窄列表只在账号开关打开后生效（第 9 节，决定 1）。

新接口（提议）：

- `GET /api/users`、`POST /api/users`、`PATCH /api/users/{id}`：管理员。`POST` 可以一次性返回第一枚令牌。
- `GET /api/tokens`、`POST /api/tokens`、`DELETE /api/tokens/{id}`：调用者自己的令牌。`POST` 一次性返回密钥；列表项有 `prefix`、`name`、`lastUsedAt`，从不带密钥。

状态码：**401** 是缺令牌、错令牌、已撤销或已停用。**404** 是资源不存在，或是别人的资源。**403** 保留给「调用者有效，但不允许做这件事」且存在性不是秘密的情况，例如成员调用只有管理员能用的设置接口。

## 8. 迁移

- 只增：新表和可空列，不删东西。
- 升级前备份 `ROBROZ_DB`。回滚就是恢复备份和旧程序，不做向下迁移。
- 已有的群、bro、私聊、消息、记忆和已读位置归引导管理员，v0.2 已经这样处理。
- 用同一枚环境变量令牌的 v0.2 客户端继续可用，能看到引导管理员拥有的一切，也就是全部已有数据。

## 9. 决定和待定问题

### PM 已决定

1. **收窄列表、403 改 404（PM 已决定）。** 两者都只在账号开关打开后生效。单令牌模式和 v0.2 一个字节都不差，所以不违反契约「只增不改」。开了账号之后，才收窄列表、把 403 改成 404。
2. **主人专属的 403（PM 已决定）。** 开了账号以后，`approval_forbidden`、`not_owner`、`not_bro_owner` 一律改成 404，不暴露别人的资源是否存在。单令牌模式不变。PM 补充：完全隔离下，用户永远看不到别人的 bro，所以账号模式下不会出现 403 `not_bro_owner`。单令牌模式仍返回 403 `not_bro_owner`，手机端「只有这个 bro 的主人能改头像」之类的提示（[robroz-client](https://github.com/PandaQuQ/robroz-client) 的 `mobile/src/api.rs`）照常显示。
3. **环境变量令牌（PM 已决定）。** `ROBROZ_TOKEN` 只存哈希，每次启动 upsert 成管理员的 `environment` 令牌，这样换密钥就能生效。
8. **`usage_forbidden`（PM 已决定）。** 在 [#238](https://github.com/PandaQuQ/robroz/pull/238) 里从契约中删掉。
9. **回环不带令牌（PM 已决定）。** 只要存在个人令牌，本机回环也必须带令牌。
11. **账号开关（PM 已决定）。** 用显式配置开启，不会因为建了第二个用户而自动打开。

### 等 Panda 定

4. **成员能不能提议 Allow 规则的增删**（#210）？选项：（a）成员可以提议，管理员批准 `rule_add` / `rule_delete` 卡；（b）成员对 `POST` / `DELETE /api/settings/review-rules` 得到 403。
   *PM 建议 (a)：成员可以提规则改动，由管理员批卡片。*
5. **记忆和技能的 `scope=user`。** 用一个只增的列改成按 owner 区分，已有行归引导管理员？
   *PM 建议：给 `scope=user` 加一个 owner 列，老数据归引导管理员。*
6. **成员和 MCP 接口。** 整个目录（`/api/mcp/servers`、`…/{id}`、`/test`、`/tools`、`approve-command`）只限管理员，还是允许成员只读列表？成员还能在自己的群里启用 MCP（`/api/groups/{id}/mcp`）吗？
   *PM 建议：MCP 目录只有管理员能管；成员能看列表，但看不到密钥，在自己的群里可以照常开关 MCP。*
   *PM 已决定（这条建议的补充）：开了账号以后，成员看 MCP 列表只返回 `name`、`id` 和启用状态；`url` 去掉查询串，`args` 不返回。管理员和单令牌模式照旧原样显示。这样不用等 [#235](https://github.com/PandaQuQ/robroz/issues/235) 也安全，#235 仍等 Panda 点头。*
7. **模型和搜索设置。** 成员能读（`hasKey` / `keyLast4`）吗，还是只限管理员？
   *PM 建议：模型和搜索设置只有管理员能看。*
10. **用户账号删除后，他的 bro 和群怎么办？** （a）先导出，再随账号删除；（b）转给管理员。（b）和「管理员看不到别人的 bro」冲突。
   *PM 建议 (a)：先导出，再连同 bro 和群一起删。*

**这些是风险，不是问题。** 模型和 MCP 密钥仍以明文存在 SQLite 里，和现在一样。stdio MCP 服务器是宿主的子进程。没有共用宿主跑构建，检查交给 GitHub CI，而 CI 目前每次运行都启动失败，原因是 GitHub Actions 故障（已确认）。
