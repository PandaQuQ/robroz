# 数据持久化

这一页讲 robroz 把数据存在哪里，重启、删容器、删群之后哪些还在，以及怎么备份。内容按当前 `main` 写。和代码不一致时，以代码为准。各个变量和默认值见 [配置](configuration.md#数据放在哪里)。

English: [persistence.md](../persistence.md)

## 数据存在哪里

host 的数据在磁盘上分三处：

| 位置 | 变量 | 默认值 | 存什么 |
| --- | --- | --- | --- |
| 数据库 | `ROBROZ_DB` | `./robroz.db` | 一个 SQLite 文件：群、bro、消息、任务、卡片、记忆、技能、设置、MCP 服务器配置 |
| 群目录 | `ROBROZ_VOLUMES` | `./data/groups` | 每个群一个目录 `ROBROZ_VOLUMES/{groupId}`，在任务容器里挂成可写的 `/workspace` |
| 控制目录 | `ROBROZ_CONTROL` | `./data/control` | 每个任务一个目录 `ROBROZ_CONTROL/{taskId}`，在容器里挂成只读的 `/control` |

相对路径按启动 host 时的当前目录算。换个目录启动，就像换了一份数据。控制目录必须在群目录外面，否则 host 拒绝启动。

用一条命令的 Docker 安装（见 [安装上手](install.md)）时，三样都在 `<安装目录>/data` 下：`<安装目录>/data/robroz.db`、`<安装目录>/data/groups`、`<安装目录>/data/control`。安装目录默认是 `~/robroz`。

### 数据库

主要的表，按内容分：

| 内容 | 表 |
| --- | --- |
| 群、bro、成员关系 | `groups`、`bots`、`memberships`、`users` |
| 消息和搜索 | `messages`，外加全文索引 `messages_fts` |
| 任务和结果 | `tasks`、`deliveries`、`turns`、`follow_ups`、`router_plans`、`step_clocks` |
| 卡片 | `approvals`（审批卡和确认卡）、`choices`、`review_rules`（放行规则） |
| 例行任务 | `schedules` |
| 记忆和技能 | `memories`、`skills`、`group_skills`（哪个群启用了哪些技能）、`memory_migrations`（已经跑过的一次性记忆迁移） |
| 设置 | `settings`（模型和联网搜索的设置，包括它们的密钥） |
| MCP | `mcp_servers`（包括密钥）、`group_mcp`（哪个群启用了哪些服务器） |
| 已读位置和实时推送 | `group_reads`、`group_changes`、`event_log_meta` |
| 内部记录 | `container_reaps`（已删任务里还没停掉的容器）、`group_tombstones`（已删群的名字） |

- `group_changes` 只是实时推送用的变更记录。host 每小时整理一次，每张卡只留最新一条，并删掉超过 `ROBROZ_EVENT_RETENTION_HOURS` 的行（默认 168 小时，也就是 7 天）。卡片本身还在各自的表里。
- 启动时，host 会补上缺的表和列，原有的行不动（见 [accounts-design.md](accounts-design.md#8-迁移)）。
- 启动时，host 还会跑一次性的记忆迁移，见[记忆](#记忆)。

### 群目录

`ROBROZ_VOLUMES/{groupId}/tasks/{taskId}/` 下面有这些文件：

| 文件 | 内容 |
| --- | --- |
| `result.txt` | 任务结果。交付卡的 `path` 指向它 |
| `outbound.txt` | 这个任务的出网 GET 计数 |
| `intent` | 表示这次运行停在了阻塞行。容器退出时 host 删掉它；任务下一次运行前，host 也会清掉残留的 |
| `progress` | 状态卡上的最新进度。任务下一次运行前 host 会清掉它 |
| `proposals.jsonl` | 这次运行提议的记忆和技能，一行一条。任务完成后 host 读取它；任务下一次运行前，host 会清掉它 |

群里的 bro 共用这个目录。bro 在这里写的文件一直留着，直到删群。runner 也可以在 `/workspace` 里写别的文件，这些文件同样留着。

### 控制目录

`ROBROZ_CONTROL/{taskId}/` 下面有：`prompt.txt`（任务的 prompt）、`reply.txt`（模型的回答）、`takeover`（接管标记）、`mcp-pending.json`（等审批的 MCP 工具调用，暂停在这里）。

## 哪些会保留

| 发生了什么 | 数据库 | 群目录 | 控制目录 |
| --- | --- | --- | --- |
| host 重启 | 保留 | 保留 | 保留 |
| 任务容器被删 | 保留 | 保留 | 保留 |
| 删群 | 这个群自己的行被删，见下 | 这个群的目录 `ROBROZ_VOLUMES/{groupId}` 被删 | 这个群各任务的控制目录被删 |

**host 重启。**磁盘上的东西都在。任务跑到一半，容器不见了（host 或 Docker 重启、手动 `docker rm`），任务会变成 `done`，写着「没写出结果」，不会再跑一遍（`host/src/pump.rs`）。

**任务容器被删。**host 用 `docker run -d` 起任务容器，没有 `--rm`。运行结束后，host 用 `docker rm -f` 删掉容器（`host/src/sandbox.rs`）。群目录是 bind mount，删容器不会动它。

**删群**（`DELETE /api/groups/{id}`，`host/src/groups.rs`）。完整列表见 [api.md](../api.md#delete-apigroupsid)。

- 删掉：群本身、它的消息（和搜索索引里的行）、任务（连同 turns、follow-ups、router plans、step clocks）、交付、选项卡、例行任务、这个群的成员关系、在这个群里启用的技能和 MCP 服务器（只删启用关系）、已读位置，以及这个群的大部分审批卡。
- 保留：bro 和它们的私聊、记忆、技能、MCP 服务器配置和密钥、其他群。这个群里还没处理的 bro 审批卡会留下，在 bro 主人的私聊里显示为已过期的提醒；`group_tombstones` 留着这个群的名字，给这些提醒用。
- 文件：数据库事务提交之后，host 删掉这个群的群目录，以及被删任务的控制目录。

## 记忆

记忆和技能存在数据库里（`memories`、`skills`），重启不会丢。「忘掉」是软删：这一行还在，只是记下了 `forgotten_at`，任何列表都不再返回它。记忆和技能的规则（谁能写、bro 的提议怎么确认、交给模型时怎么选）见 [记忆和技能](memory-and-skills.md)。

记忆的范围（`scope`）有三种：`user`（个人资料库，「关于我」）、`shared`（只存一份、每个 bro 都记得）、`bot:<botId>`（这个 bro 自己的）。数据库里也可能有别的字符串；这些能列出、能改，但不会进提示。规则见 [记忆和技能](memory-and-skills.md)。

**一次性迁移。**带这个迁移的版本第一次启动时，host 把旧的 `scope` 为 `user`、`kind` 不是 `profile` 的记忆原地挪走：id 和时间戳不变，不复制。`source` 为 `bot`、确认卡上的 bro 还在的，挪成 `bot:<那个 bro>`，`sourceTaskId` 取卡上任务的 id。其余这类记忆都变成一条 `shared`。做完在 `memory_migrations` 里记一条 `split_profile_library`，不会再做（`host/src/memories.rs`）。迁移只改 `scope`（和 `sourceTaskId`），不删任何行。

接了模型时，host 会在每个任务的 system 提示里加上记忆段和技能段（`host/src/pump.rs`、`memories::prompt_sections`）：

- `About the user:` 个人资料库（`scope` 为 `user`、`kept`、没忘掉），按 `updatedAt` 从新到旧，存的 `text` 合计最多 1000 个字符（`PROFILE_MEMORY_MAX`）。
- `You remember:` 先放这个 bro 自己的记忆（`bot:<执行者>`），再放 `shared` 的，都要 `kept`、没忘掉，两部分各自按 `updatedAt` 从新到旧。两部分共用 4000 个字符，段标题也算在里面（`MEMORY_PROMPT_MAX`）。
- 技能段：最多 8000 个字符，段标题也算在里面（`host/src/skills.rs` 的 `SKILL_PROMPT_MAX`）。

字符按 Unicode 标量值算。每一段碰到第一条放不下的，就停在这里，这一条和后面的都不进提示。不会把一条截成半截。没进提示的条目还在数据库里，列表里也照样能看到。

## 哪些不会带过去

**任务之间的对话历史。**一个新任务调模型时，只有 system 提示（加上记忆段和技能段）和这个任务自己的 prompt（`host/src/tools.rs:complete`），不会加上以前的对话。当前 `main` 有两种情况会带上同一次交流里前面的内容：

- 跟进（follow-up）：你对一个还有没做完任务的 bro 说话，这句话会接到那个任务上。如果这句话是在某一步运行时来的，下一步的 prompt 会引用那一步的回答（`host/src/follow_ups.rs`）。
- 群轮次：一轮里，后面 bro 的 turn prompt 会引用这一轮前面 bro 的回答，每条最多 2000 个字符（`host/src/turns.rs`）。

**stdio MCP 服务器内存里的状态。**stdio MCP 服务器是 host 的子进程。host 让它在任务之间一直跑着；`ROBROZ_MCP_IDLE_SECS` 秒没被用到就停掉它（默认 600 秒）；host 退出时（Ctrl-C 或 SIGTERM）会停掉所有常驻的 MCP 进程（`host/src/main.rs`）。这类服务器只放在自己内存里的东西，这时就没了。robroz 没有自带的「记忆」MCP 服务器，它自己的记忆在数据库里。

## 备份

代码里没有自动备份。请手动备份，升级前一定要备份。

**数据库里有密钥。**`settings` 里有模型密钥和联网搜索密钥，`mcp_servers` 里有 MCP 密钥。备份要和 host 本身一样妥善保管：访问限制一样，不放共享目录，不放公开存储。

**数据库用的是回滚日志模式。**host 不改 SQLite 的日志模式。两种安全的做法：

1. 停掉 host，再复制数据库文件。如果旁边有 `robroz.db-journal`，一起复制。
2. host 运行时，用 SQLite 自带的在线备份：

   ```sh
   sqlite3 robroz.db ".backup robroz-backup.db"
   ```

host 运行时，不要只复制数据库文件。

**目录也要备份。**把 `groups/`（`ROBROZ_VOLUMES`）和 `control/`（`ROBROZ_CONTROL`）跟数据库一起复制，交付卡的路径和任务文件才对得上。用 Docker 安装的，复制 `<安装目录>/data` 就包含这三样。API 令牌在 `<安装目录>/secrets/robroz_token`，想保留的话另外备份。

## 升级和回滚

- 升级前先停掉 host，按上面的方法备份。
- 重跑安装脚本会升级镜像、重建 host 容器，但不动 `.env`、令牌和 `data/`（见 [安装上手](install.md)）。
- 新版 host 启动时原地升级数据库结构，只加新表和新列。
- 回滚：停掉 host，恢复备份（数据库、`groups/` 和 `control/`），再运行旧版本。没有向下迁移（见 [accounts-design.md](accounts-design.md#8-迁移)）。
