# 版本化 RPC 与 Event Backpressure 契约

状态：**已实施**（Phase A/B/C 于 2026-08-26 落地）
日期：2026-08-21
关联：[server.md](server.md)——运行模式与多 Server 语义、幂等创建故障模型

## 1. 背景与目标

server-client-integration 三个阶段合并后，HTTP+SSE 成为唯一的前端-引擎通道。
当前 API 能跑，但缺少正式契约：

- **DTO 不透明**：`CreateSessionRequest.binding` 是 `serde_json::Value`，客户端和
  server 各自手抄结构，没有编译期保障。
- **错误契约不完整**：server.md 列了 `unavailable` 但实现没有；error type 散在
  `error_response()` 辅助函数里，没有正式枚举。
- **SSE 语义未声明**：server.md 画了 `id: 42` 和 `Last-Event-ID`，但实现没有
  event ID、没有 replay。broadcast lag 时发 `resync_required`，但这是实现行为，
  不是契约。
- **版本政策缺失**：`/v1/` 前缀已存在，但没有稳定性承诺、演进规则或 deprecation
  窗口。

**目标**：把 HTTP+SSE API 从"能跑"变成"有契约"，让多端（CLI/TUI/Web/远程）可以
基于同一份正式契约开发，不复制 Engine authority。

**非目标**：
- 不换传输协议（不引入 gRPC、WebSocket、GraphQL）。
- 不做远程访问/多 server 集群（v2 范围）。
- 不做 OAuth/JWT 认证（v2 范围）。
- 不实现 event replay 或持久 event log（见 §5 决策）。

## 2. 版本化政策

### 2.1 URL 版本

- 所有端点在 `/v1/` 前缀下。`/health` 例外（无版本，基础设施探针）。
- **v1 稳定性承诺**：v1 端点的请求/响应结构、状态码、错误类型在 v1 生命周期内
  只做向后兼容变更（见 §7）。
- **v2 演进**：breaking change 走 `/v2/` 前缀，v1 和 v2 并存一个 deprecation
  窗口（至少 2 个 minor release），v1 在窗口后移除。
- **早期例外（已决策 2026-08-21）**：项目早期、无外部用户期间，允许 breaking change
  直接改 v1，不强制走 /v2/ 并存。但必须在 CHANGELOG 和 PR 描述中明确标注 breaking。
  第一个外部用户出现后，恢复正式 v2 政策。

### 2.2 什么是 breaking change

| 变更类型 | Breaking? | 处理 |
|---|---|---|
| 新增可选字段（`#[serde(default)]`） | 否 | 直接加到 v1 |
| 新增端点 | 否 | 直接加到 v1 |
| 新增错误 type | 否* | 直接加到 v1 |
| 新增 SSE event type | 否* | 直接加到 v1 |
| 移除/重命名字段 | 是 | v2 |
| 改变字段类型 | 是 | v2 |
| 改变状态码语义 | 是 | v2 |
| 移除端点 | 是 | v2 |
| 移除错误 type | 是 | v2 |

\* 客户端必须容忍未知错误 type 和未知 SSE event type（当作 `failed` / 忽略）。
这是 v1 契约的一部分：**未知变体不是 breaking change**。

### 2.3 版本协商

- 不使用 `Accept-Version` header 或 content negotiation。URL 前缀是唯一版本标识。
- server 不实现 v2 时，`/v2/` 请求返回 `404`（不是 `400`）。

## 3. 类型化 DTO 契约

### 3.1 原则

- 所有请求/响应 DTO 在 `latte-server` 中定义为 `pub struct`，派生
  `Serialize/Deserialize`。
- **禁止 `serde_json::Value` 作为字段类型**，除非该字段是真正的不透明 JSON
  （如 transcript payload）。
- DTO 与 `latte-core` 类型共享时，直接引用 core 类型（如 `SessionId`、
  `SessionSnapshot`），不重新定义。

### 3.2 当前需类型化的字段

| 端点 | 字段 | 当前类型 | 目标类型 |
|---|---|---|---|
| `POST /v1/workspaces/{ws}/sessions` | `binding` | `serde_json::Value` | `SessionProviderBinding` |
| `POST /v1/sessions/{id}/model` | `binding` | `serde_json::Value` | `SessionProviderBinding` |

`GET /v1/workspaces/{ws}/bindings` 的 `binding` 字段**已经是**
`SessionProviderBinding`（`BindingCatalogEntry` 在 `latte-headless/src/registry.rs`
中已类型化），无需改动。

`SessionProviderBinding` 已在 `latte-core` 定义且派生 `Serialize/Deserialize`，
直接引用即可。server 侧的 `resolve_session_bound` 已经消费这个类型，类型化后
消除一层 JSON 序列化/反序列化。

### 3.3 DTO 清单

以下 DTO 已类型化，保持不变：

- `CreateWorkspaceRequest` / `WorkspaceResponse`
- `CreateSessionRequest` / `SessionCreatedResponse`
- `FollowUpRequest` / `SwitchModelRequest` / `CancelRequest`
- `QueueFollowUpRequest` / `ResolvePermissionRequest` / `ProvideInputRequest`
- `ErrorResponse` / `ErrorBody`
- `PaginationQuery`

以下响应体当前是 `serde_json::Value` 或 `Json<Value>`，应在 v1 内类型化
（非 breaking，因为 JSON 结构不变）：

- `GET /v1/sessions/{id}` → `SessionResponse { snapshot: SessionSnapshot }`
- `GET /v1/sessions/{id}/context` → `SessionContextResponse { session_id: String, usage: ContextUsage }`（只读用量投影，见 [context-design.md](context-design.md) §4.5；`ContextUsage` 为类型化 DTO，精确字节 + 估算 token + 丢弃段数 + 压缩策略状态，未知 session 返回 404）。字段契约：
  - 所有字节/计数字段（`request_budget_bytes`、`used_bytes`、`remaining_bytes`、`context_cap_bytes`、`estimated_*_tokens`、`discarded_segments`）在 Rust 侧均为 **`usize`**（不是 `u64`），wire 上是 JSON 非负整数；客户端按非负整数解析即可，不要假设固定位宽。
  - **字节权威、token 仅估算**：`*_bytes` 是精确 wire 字节，唯一的硬约束；`estimated_*_tokens` 恒为对应字节数 `div_ceil(bytes_per_token)` 的展示估算，永不作为闸门。
  - `used_bytes` 计量的是"下一次请求会是什么形状"：system 头 + 拟合后保留的持久历史 **+ 会携带的确定性 `<repository-context>` 尾部**；一次性 `<system-reminder>` 是进程内、只读投影无从得知的量，**不计入**（reminder 装填后的真实请求才含它）。
  - `compaction_strategy` 为枚举（`off` / `summarize_on_discard` / `elide_tool_results_then_summarize`，snake_case）。新增策略属于 §7.1 的向后兼容枚举扩展，旧客户端必须容忍未知变体（按 `off`/未知降级展示，不得崩溃）。
- `POST /v1/sessions/{id}/follow-up` → `FollowUpResponse { accepted_revision: u64, workspace_id: String }`（`workspace_id` 是客户端订阅正确事件流的必需字段，当前实现已返回）
- `POST /v1/sessions/{id}/cancel` → `SessionResponse`
- `POST /v1/sessions/{id}/model` → `SessionResponse`
- `POST /v1/sessions/{id}/queue` → `QueueResponse { queue_id: String, position: u64 }`（支持客户端预先生成并传入可选 `queue_id` 以在 `202` 回执丢失后幂等去重、查询状态；载荷一致性按固定长度 SHA-256 摘要校验，同一 `queue_id` 携带不同载荷返回 `422 idempotency_mismatch`；若该 `queue_id` 已在有界终态历史中结算为 `rejected` 或 `discarded`，即使会话再次运行且权限恢复，重传相同请求也会保留原终态并返回 `409 conflict`，不会覆盖终态或重新入队；新版客户端连接旧版无 `queue_id` 的 v1 服务端时将 `202 {"position": n}` 兼容识别为无单项追踪的已接受排队，不会误判失败触发重复重试）
- `GET /v1/sessions/{id}/queue/{queue_id}` → `QueueItemStatusResponse { queue_id: String, status: "queued" | "dispatched" | "rejected" | "discarded" | "expired", ... }`（按 `queue_id` 查询单项状态：出队建轮成功返回 `status: "dispatched"` 与关联 `turn_id` 供客户端精确匹配本人提交；因权限姿态已变化而被拒返回 `status: "rejected"` 及 `expected_permission_mode`、`actual_permission_mode`；因当前轮次被取消或终态丢弃返回 `status: "discarded"`；超出有界历史或未知 `queue_id` 返回 `status: "expired"`）
- `POST /v1/sessions/{id}/permissions/{req_id}` → `SessionResponse`
- `POST /v1/sessions/{id}/input` → `SessionResponse`
- `POST /v1/sessions/{id}/effects/{effect_id}/reconcile` → `SessionResponse`
- `PATCH /v1/sessions/{id}` → `SessionResponse`
- `POST /v1/sessions/{id}/fork` → `SessionResponse`
- `GET /v1/workspaces/{ws}/sessions` → `SessionListResponse { sessions, next_cursor }`
- `GET /v1/workspaces/{ws}/sessions/search` → `SessionListResponse`
- `GET /v1/workspaces/{ws}/bindings` → `BindingsResponse { bindings: Vec<BindingCatalogEntry> }`

新增端点直接按类型化 DTO 落地：

- `POST /v1/sessions/{id}/compact` → `CompactSessionResponse { snapshot: SessionSnapshot, state: ManualCompactionState }`（空闲手动压缩，见 [context-design.md](context-design.md) §4.7；`state` 为 `compacted { tier, revision }` 或 `nothing_to_compact { reason }`，空态是 200 而非错误；非空闲/版本冲突返回 409，未知 session 返回 404）
- `POST /v1/sessions/{id}/permission-mode`，请求体 `SetPermissionModeRequest { permission_mode: PermissionMode, expected_permission_mode_version: Option<u64> }` → `PermissionModeResponse { session_id: String, permission_mode: PermissionMode, permission_mode_version: u64 }`（持久更新指定会话的权限姿态 `ask` / `auto_edit` / `full_auto`，每次成功写入由服务端在写事务内单调递增 `permission_mode_version`，直接由本次提交事务返回回执并同步暴露于 `SessionSnapshot.{permission_mode, permission_mode_version}`；客户端携带 `expected_permission_mode_version` 做服务端版本 CAS 条件更新时，若与当前持久化版本不一致则返回 409 `conflict` 并回带当前版本，不依赖客户端本机时钟；此外 `FollowUpRequest` 与 `QueueFollowUpRequest` 支持可选 `expected_permission_mode` 校验，`FollowUpRequest` 在建轮事务内原子校验，`QueueFollowUpRequest` 在入队及后续出队建轮事务中均保留并校验该权限姿态，若等待期间权限姿态被改动，出队时仅拒绝该失配项、按 `queue_id` 记录并发出 `queue_status`（`rejected`）事件，然后继续处理队列中后续条件仍匹配的排队项；未知 session 返回 404）
- `POST /v1/sessions/{id}/reminder`，请求体 `ArmReminderRequest { text: String }` → `ReminderResponse { session_id: String, bytes: u64 }`（装填一次性、非持久的 `<system-reminder>` 槽，见 [context-design.md](context-design.md) §4.8；`bytes` 为脱敏后 UTF-8 字节数。仅 `Ready` 会话可装填：非空闲返回 409 并回带 `current_revision`；空文本/超 4096 字节/坏 body 返回 400 `rejected`；未知 session 返回 404。装填值只保存在进程内存中，被下一次 turn 构建消费一次，不进 transcript，重启即失；无对应 CLI 命令）

## 4. 错误契约

### 4.1 错误类型枚举

正式定义 v1 错误 type（`ErrorBody.error_type` 的合法值）：

| error_type | HTTP 状态码 | 含义 | 可重试? |
|---|---|---|---|
| `rejected` | 400 | 请求参数无效 | 否 |
| `unauthorized` | 401 | Bearer token 缺失/无效 | 否 |
| `not_found` | 404 | session/workspace 不存在 | 否 |
| `idempotency_mismatch` | 422 | 同一 Idempotency-Key 搭配不同 payload | 否（客户端 bug，不应重试） |
| `conflict` | 409 | revision fence 冲突 | 是（刷新 snapshot 后重试） |
| `failed` | 500 | server 内部错误 | 是（指数退避） |

**移除**：server.md 中的 `unavailable`（503）未实现且无场景，从文档删除。

### 4.2 错误响应结构

```json
{
  "error": {
    "type": "conflict",
    "message": "revision mismatch: expected 42, current 43",
    "current_revision": 43
  }
}
```

- `current_revision` 仅在 `conflict` 时出现，供客户端刷新后重试。
- `message` 是人类可读的英文诊断，不保证稳定。客户端应基于 `type` 编程，
  不基于 `message`。

### 4.3 客户端错误映射与三维状态合成

`ClientError` 枚举优先匹配 `error.type`，未知类型再按 HTTP 状态码降级：

| ClientError | exit_code | code | 对应 HTTP / `error.type` |
|---|---|---|---|
| `Unreachable` | 71 | `server_unreachable` | 连接失败/超时 |
| `Usage` | 2 | `usage` | 400 / `rejected` |
| `NotFound` | 4 | `not_found` | 404 / `not_found` |
| `Unauthorized` | 70 | `unauthorized` | 401 / `unauthorized` |
| `Conflict` | 1 | `conflict` | 409 / `conflict` |
| `IdempotencyMismatch` | 1 | `idempotency_mismatch` | 422 / `idempotency_mismatch` |
| `Internal` | 70 | `internal` | 5xx / `failed` |
| `Unclassified` | 1 | `unclassified` | 其他未知非 5xx 响应（不再与服务端 500 `failed` 重名） |

CLI JSON 信封同时表达三个正交状态维度：
1. `data.session.lifecycle`（`SessionLifecycle`）：会话后续是否还可接收 follow-up（例如权限拒绝或可重试失败后仍为 `ready`）。
2. `data.session.turns[last].{status, failure_code}`（`SessionTurnSummary`）：最新一次 Turn 的执行结局（`completed` / `failed` + `permission_denied` | `cancelled` | `runtime_failed` 等）。
3. 顶层 `status` 与进程退出码（`TerminalOutcome::classify`）：综合前两个维度得出的单次 CLI 调用结局（`completed`=0、`waiting`=10、`interrupted`=130、`failed`=1）。

## 5. SSE Event Backpressure 契约

### 5.1 决策：Resync 是契约

**SSE 是通知通道，不是持久事件日志。** 客户端不依赖 SSE 事件的完整性或顺序性；
所有状态权威来自 `GET /v1/sessions/{id}` 的 snapshot。

这是当前实现的正式化，不是新设计。选择此方案的理由：

- **简单**：不需要 event ID、replay buffer、持久 log。
- **正确**：broadcast channel 天然不保证 delivery；假装保证会引入微妙 bug。
- **足够**：TUI/CLI 的交互模式是"收到通知 → 拉 snapshot"，不是"重放事件流"。

### 5.2 事件类型

| event | data 字段 | 语义 | 丢失影响 |
|---|---|---|---|
| `session_changed` | `{session_id, revision}` | session 的持久状态变更 | 客户端下次 resync 时补齐 |
| `progress` | `{session_id, turn_id, progress}` | 瞬态流式进度 | 丢失只影响 UI 流畅度，不影响正确性 |
| `queue_status` | `{session_id, queue_id, status}` | 排队项离开等待队列时的单项结局通知（`dispatched { turn_id }` / `rejected` / `discarded`） | 客户端在 resync 时可通过 `GET /v1/sessions/{id}/queue/{queue_id}` 补齐单项结局 |
| `resync_required` | `{}` | 客户端必须全量 resync | 不适用（这就是 resync 信号） |

**未知 event type**：客户端必须忽略（不报错、不断开）。这允许 v1 内新增 event type。

### 5.3 Backpressure 语义

- **Broadcast channel**：server 用 `tokio::sync::broadcast` 扇出事件。每个客户端
  有独立的 receiver。
- **Lag 处理**：receiver 落后于 channel 容量时，server 发 `resync_required`，
  客户端全量拉 snapshot。不断开连接。
- **慢消费者隔离**：一个慢客户端不影响其他客户端（broadcast 天然隔离）。
- **无 event ID**：SSE 事件不带 `id:` 字段。客户端不发送 `Last-Event-ID`。
- **无 replay**：server 不缓存历史事件。重连后客户端立即 resync（见
  [server.md](server.md) §11.4）。

### 5.4 心跳

- server 周期性发送 SSE keep-alive 注释行（`: heartbeat`），防止中间代理超时；
  当前实现间隔 2s（同时保证 embedded-server 关闭时空闲流不挂起）。
- 客户端 30s 无事件/心跳判定断线，触发重连 + resync。

### 5.5 与 server.md 的对齐

server.md §5.5 当前描述了 `id: 42` 和 `Last-Event-ID`，与实现不符。修正为：
- 移除 `id:` 行和 `Last-Event-ID` 描述。
- 移除"慢客户端会被断开"（实际是 lag → resync，不断开）。
- 补充"未知 event type 必须忽略"。

## 6. 分页契约

### 6.1 历史行为（已被 6.2 取代）

初版 server 是 single-page 的：list 忽略 `PaginationQuery` 返回全部 session；
search/exact-title 只消费 `limit`（`limit=0` 被 clamp 为 1）；cursor 被接受但
不生效。Phase B 已实现 cursor 分页，**§6.2 是当前正式契约**。

### 6.2 正式契约（Phase B 已实施）

- cursor 是不透明字符串，客户端不解析。
- `next_cursor` 为 `null` 表示无更多页。
- 默认 50，最大 200。超过 200 截断为 200。
- `limit=0` 返回空页（不是错误）。
- 非法 cursor 返回 `400 rejected`。

实现位于 engine 的 keyset 分页（`(updated_at_ms, rowid)` 降序），list 返回
`SessionSnapshot` 页，search/exact-title 返回 `SessionSummary` 页。

## 7. 兼容性规则

### 7.1 向后兼容变更（直接加到 v1）

- 新增可选字段（`#[serde(default)]`）
- 新增端点
- 新增错误 type（客户端容忍未知 type）
- 新增 SSE event type（客户端容忍未知 type）
- 新增枚举变体（客户端容忍未知变体）

### 7.2 Breaking 变更（走 v2）

- 移除/重命名字段或端点
- 改变字段类型
- 改变状态码语义
- 收紧校验（原来合法的请求变非法）

### 7.3 客户端兼容义务

v1 客户端必须：

- 容忍未知 JSON 字段（`serde` 默认行为）。
- 容忍未知错误 type（CLI 侧映射为 `unclassified`）。
- 容忍未知 SSE event type（忽略）。
- 容忍未知枚举变体（当作未知/默认）。

## 8. 实施计划

### Phase A：文档对齐（~0.5 天）

- [x] 修正 server.md §5.5：移除 event ID/Last-Event-ID，补充 resync 契约
- [x] 修正 server.md §5.6：移除 `unavailable`，对齐错误类型枚举
- [x] 本设计文档合并到 `docs/design/`

### Phase B：DTO 类型化 + 分页实现（~1.5 天）

- [x] `CreateSessionRequest.binding` / `SwitchModelRequest.binding` 改为
      `SessionProviderBinding`（`BindingCatalogEntry.binding` 已经是该类型，无需改动）
- [x] 响应体从 `Json<Value>` 改为类型化 struct（§3.3 清单）
- [x] 实现 server 侧 cursor 分页（list + search + exact-title），使 §6.2 升格为正式契约
- [x] UT + E2E 覆盖

### Phase C：契约测试（~1 天）

- [x] 新增 contract test：每个端点的请求/响应 JSON schema 快照
- [x] 新增 contract test：错误类型枚举完整性（含 422 idempotency_mismatch）
- [x] 新增 contract test：SSE event type 完整性
- [x] CI 中运行 contract test，防止意外 breaking change

**总计：~3 个工作日。**

实施备注（2026-08-26）：

- 请求体错误统一走 `ValidatedJson` 提取器，映射为 `400 rejected` 类型化错误信封
  （原先 axum 默认 422 纯文本）；422 现在只表示 `idempotency_mismatch`。
- list 端点从"返回全部 session"变为默认 50 条/页（早期 v1 breaking，按 §9 决策执行）。
- binding 类型化的持久化兼容性由 `typed_binding_round_trips_through_persistence`
  契约测试守护（§9 开放问题已闭环）。

## 9. 已决策

- **v2 触发条件（已决策 2026-08-21）**：项目早期、无外部用户期间，允许 breaking change
  直接改 v1，不强制走 /v2/ 并存。但必须在 CHANGELOG 和 PR 描述中明确标注 breaking。
  第一个外部用户出现后，恢复"任何 breaking 走 v2"的正式政策。
- **binding 类型化的迁移**：现有 session 的 binding 已持久化为 JSON。类型化后
  反序列化是否兼容？——**已验证**：`SessionProviderBinding` 派生了 `Deserialize`
  且字段未变，契约测试 `typed_binding_round_trips_through_persistence` 覆盖
  发送 → 持久化 → snapshot 读回的完整 round-trip。
