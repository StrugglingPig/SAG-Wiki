# SAG-Wiki Team 多 Agent 知识库技术方案（v2 完善版）

- 文档版本：v2.0
- 日期：2026-12-02
- 状态：已实现（本文件描述最终落地形态）
- 上游输入：`/Users/openresty/Downloads/技术方案.md`（v1.0 需求方案）

## 0. 本版与 v1 的差异

v1 是需求草案。本版结合 SAG-Wiki 现有代码（`core/src/http_api.rs`、`core/src/http_api/access.rs`、
`core/src/http_api/mcp.rs`、`core/src/indexer.rs`、`core/src/store.rs`、`core/src/service.rs`）逐条校正，
落地以下调整：

| v1 提案 | 本版落地 | 原因 |
| --- | --- | --- |
| Key 权限 `read / ingest / delete` | `read / write / delete` | `write` 同时覆盖文件写入与链接抓取，符合"上传、修改、查询"的实际语义 |
| Team/Key 只能由 Web 管理页创建 | 保留，但 Web 管理页拆出**独立 `/admin` 面** | 普通资料页的网页访问码在 Linux 默认可关闭，不能作为 Team/Key 的授权边界 |
| 独立管理员密码 + Argon2 + Session + CSRF | 管理员密码（PBKDF2-HMAC-SHA256）+ 短时 Session Token + 登录限速 | 仓库无可用 Argon2 依赖时用等强度 KDF；CSRF 由"自定义请求头 + 非 Cookie 凭据"天然满足 |
| `sag-remote put` 独立 CLI | 复用现有 `sag` CLI，新增**只读** `sag team ...` 诊断命令 | v1 明确禁止 CLI 创建 Team/Key；写入统一走 HTTP/MCP |
| Agent 大文件不走 MCP 消息体 | **MCP 提供 `write_document`（≤4 MiB）**，同时保留 HTTP `PUT /v1/files` | 用户要求"Agent 的功能操作都通过 MCP 操作"；超限二进制仍走 HTTP |
| 控制面 `control.sqlite` | 采用，但**与检索库分离** | 避免 Team 生命周期影响 `sag.sqlite` 的 schema 版本 |
| 索引任务异步 + 状态查询 | 采用，但**不新写索引器**：复用 `IndexRequest::Paths` | 保持单一索引入口，避免与 watcher/增强 worker 竞态 |

## 1. 目标与边界

目标：把 SAG-Wiki 变成云托管的、单团队多 Agent 知识库。

- 管理面：管理员在 `/admin` 创建 Team；一个 Team 可创建多个 Key，每个 Key 独立授权
  `read / write / delete`，作用域固定为该 Team 的工作目录。
- 数据面：Agent 携带 Team Key，通过 **MCP** 完成上传、修改、删除、查询；HTTP API 作为等价入口，
  用于超限二进制和脚本化运维。
- 隔离：Team 是目录与权限边界；Key 不能越出所属 Team。

非目标（沿用 v1）：多租户 SaaS、跨 Team 访问、单文件 ACL、多标签多父级、分布式 SQLite、
通过 MCP 管理 Team/Key、浏览器跨域调用 MCP。

## 2. 总体架构

```text
                       Admin SPA (/admin)
                              │  管理员密码 → Session Token
                              ▼
                    /admin/api/*  (独立鉴权面)
                              │
  ┌───────────────────────────┴───────────────────────────┐
  │ 控制面 control.sqlite                                    │
  │  teams / team_keys / ingestion_jobs / ingest_sources    │
  │  admin_credentials / admin_sessions / audit_log          │
  └───────────────────────────┬───────────────────────────┘
                              │
  Agent ──MCP/HTTP──► SAG Service ──► Team Root
                       (24681)          <SAG_DATA_DIR>/teams/<team.id>
```

## 3. 领域模型

```rust
pub struct Team {
    pub id: String,        // 服务端生成 UUID v4，客户端不可指定
    pub name: String,
    pub root: PathBuf,     // TEAM_BASE_DIR/<team.id>（已 canonicalize）
    pub status: TeamStatus // active | archived
}

pub struct TeamKey {
    pub id: String,
    pub team_id: String,
    pub name: String,
    pub prefix: String,          // 仅用于展示，如 sag_abcd…wxyz
    pub digest: Vec<u8>,         // SHA-256(secret)，服务端不存明文
    pub permissions: Permissions { read: bool, write: bool, delete: bool },
    pub status: KeyStatus,       // active | disabled | deleted
    pub created_at: i64,
    pub last_used_at: Option<i64>,
}
```

`IngestionJob`：`id / team_id / key_id / kind(file|link|delete) / logical_path / status /
revision / error / created_at / finished_at`。
状态机：`queued → writing → indexing → ready | unchanged | conflict | failed | stale`。

`IngestSource`：记录链接来源的 `source_url / final_url / content_type / etag /
last_modified / content_hash / fetched_at / status / error`。

## 4. Team 与工作目录

- `TEAM_BASE_DIR` 环境变量可覆盖；默认 `<SAG_DATA_DIR>/teams`。
- 创建 Team 时：生成 UUID → `create_dir_all` → 校验非符号链接 → `canonicalize` →
  `indexer::add_root` 注册为 SAG 根目录 → 写入 `teams` 表。任一步失败回滚目录与记录。
- Team 根目录不可由客户端指定，Team 不可跨 Team 访问。

## 5. 鉴权与授权

认证：`Authorization: Bearer <TEAM_KEY>`（HTTP 与 MCP 共用）。

```text
Bearer Key → 查 control.sqlite team_keys → 常量时间比较 digest
           → 校验 key.status == active && team.status == active
           → 得到 (team_id, team_root, permissions)
```

授权：

| 权限 | 能力 | MCP 工具 | HTTP |
| --- | --- | --- | --- |
| `read` | 检索、列目录、任务状态、文档元数据 | `search` `folders` `list_documents` `ingest_status` | `GET /v1/status` `/v1/folders` `/v1/search` `/v1/ingest/jobs/{id}` `/v1/documents` |
| `write` | 上传/覆盖文件、抓取链接、刷新链接 | `write_document` `ingest_link` | `PUT /v1/files` `POST /v1/links` `POST /v1/links/refresh` |
| `delete` | 删除文件/链接文档 | `delete_document` | `DELETE /v1/files` |

Team Key 的读范围实现为 `KeyScope::Folders{ [team_root] }`，复用现有 `access.rs` 的目录授权逻辑，
因此搜索、列目录天然被限制在 Team 根目录内。

**既有 API Key 保持只读**：v1 的老 Key 仍只有 `read` 语义，不获得写入能力，避免既有部署被
新功能意外放大权限。

## 6. 路径安全

Agent 只提交 Team 内相对路径。服务端校验顺序：

1. 拒绝空路径、绝对路径、含 `..` 分量、含控制字符、含保留设备名的路径；
2. 统一 `/` 与 `\` 分隔符，拒绝 Windows 盘符与 UNC；
3. 逐级创建父目录，每级校验不是符号链接；
4. `canonicalize` 目标，确认 `starts_with(team_root)`；
5. 目标已存在且是符号链接时拒绝写入。

## 7. 写入与索引

```text
PUT /v1/files?path=…
  → 读 body（上限 100 MiB）→ 写临时文件（同目录）→ fsync
  → 计算 SHA-256 → 与现有文件 hash 比较
  → 相同：unchanged，直接返回（不重建索引）
  → 不同：原子 rename 覆盖 → IndexRequest::Paths{root: team_root, paths:[abs]}
  → 轮询索引状态：documents.hash == 本次 SHA-256（或 conversions.source_hash 命中）
  → ready
```

- 更新复用同一逻辑路径，路径即文档身份。
- 删除：移除文件 → `IndexRequest::Paths` 指向已删除路径 → 索引器走 `Work::Remove` 清理
  chunks / FTS；轮询直到 `documents` 行消失。
- 链接：`POST /v1/links` → SSRF 校验 → 下载（≤100 MiB、30 s、重定向逐跳复检）→
  HTML 转 Markdown / 纯文本直存 → 落盘 → 索引 → 记录 `IngestSource`。
  `refresh` 时 `304` 或 hash 未变 → `unchanged`；`404/410` → `stale`（保留旧文件但不声称最新）。

## 8. 管理员面

- `/admin`：独立 SPA 入口（复用同一 bundle，`data-sag-admin` 标记）。
- `POST /admin/session`：管理员密码 → 短时 Session Token（默认 12 h，存内存 + SQLite）。
- `/admin/api/*`：全部操作要求 `X-Sag-Admin-Token`。
- 密码存储：`admin_credentials(salt, iterations, hash)`，PBKDF2-HMAC-SHA256 / 210000 轮 /
  16 B 随机盐 / 常量时间比较。设置入口：`sag team admin-password set`（仅本机）。
- 登录限速：同一 IP 连续失败进入退避。
- 完整 Team Key 只在创建响应返回一次；列表只给 prefix。
- 审计：`audit_log` 记录 Team/Key 的创建、停用、启用、删除，以及所有写入/删除/链接操作。

## 9. MCP 工具

| 工具 | 权限 | 说明 |
| --- | --- | --- |
| `search` | read | 语义检索 |
| `folders` | read | 列出 Team 目录 |
| `list_documents` | read | 列出 Team 内文件（相对路径） |
| `ingest_status` | read | 查询写入/链接任务状态 |
| `write_document` | write | 新建或覆盖文件（`content` 文本或 `content_base64`） |
| `ingest_link` | write | 提交 URL，抓取转 Markdown 并入库 |
| `delete_document` | delete | 删除 Team 内文件 |

`write_document` 与 `ingest_link` 返回 `job_id`，Agent 用 `ingest_status` 轮询至 `ready`。

## 10. 兼容性

- `http-api.json` 中的既有 Key 与 `KeyScope` 语义不变。
- 控制面首次使用时按需创建 `control.sqlite`，不改动 `sag.sqlite`。
- Team 根目录通过既有 `indexer::add_root` 注册，检索、watcher、FTS、SAG2/Jev 全部复用。

## 11. 验收

1. `/admin` 用管理员密码登录后可创建 Team，服务端生成 UUID 与工作目录。
2. Team 下可创建多个 Key，分别勾选 read/write/delete。
3. 只读 Key 调用 `write_document` 返回 403；只写 Key 调用 `search` 返回 403。
4. Agent 用 `write_document` 写入后，`ingest_status` 为 `ready`，`search` 能命中新内容。
5. 同一路径重复写入相同内容返回 `unchanged` 且不重建索引。
6. `delete_document` 后该文件不再出现在搜索结果。
7. Team A 的 Key 无法读写 Team B 的任何路径（路径穿越、`..`、符号链接均被拒绝）。
8. 停用 Key 后其请求立即返回未认证。
9. 链接抓取拒绝内网地址与 `file://` 等非 http(s) scheme。
10. 管理员与 Agent 的全部关键操作都有审计记录。
