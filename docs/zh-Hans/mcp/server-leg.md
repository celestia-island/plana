# PLANA MCP 服务端腿——无状态的 Model Context Protocol 端点

状态：**生效**（实现于 `plana-mcp-server`；本文档的可执行形式见
`packages/mcp-server/tests/`。英文权威版：[server-leg.md](../../en/mcp/server-leg.md)）

`plana-mcp-server` 让任何 celestia 服务把自己的动词暴露为 Model Context
Protocol（MCP）工具，使外部 agent harness（Claude Code、Codex、OpenCode、DSH 等）
可以把该服务当作执行后端来驾驭。本 crate 只是协议与传输腿：它负责 JSON-RPC 2.0
分发、协议版本协商与两条传输，全部挂在同一个工具处理器契约上；工具集本身属于
嵌入它的服务。

## 1. 处理器契约

服务实现 `McpHandler`：`list_tools()` 返回对外宣告的 `ToolSpec` 列表，
`call_tool(name, arguments)` 执行其中一个。分发器在每次 `tools/call` 之前都会
查询 `list_tools()`，因此未知工具是协议错误而不是一次进入处理器的调用；请让这个
列表保持廉价。

`ToolSpec` 携带 `name`、`description`、`inputSchema` 以及可选的 `annotations` 对象
（MCP `ToolAnnotations`，camelCase：`title`、`readOnlyHint`、`destructiveHint`、
`idempotentHint`、`openWorldHint`；未设置的 hint 不序列化）。这些提示是建议性的——
客户端用它们决定是否弹确认或把工具当作可重试——不是安全边界。

错误走两条通道，客户端始终可以区分：

| 失败 | 线上形态 |
| --- | --- |
| 协议层：未知方法、未知工具、参数畸形、JSON 无法解析 | JSON-RPC `error` 对象（`-32601`、`-32602`、`-32600`、`-32700`） |
| 工具层：处理器返回 `ToolError` | 一个**成功**的结果：`{ "content": [{ "type": "text", "text": "…" }], "isError": true }` |

第三条通道是传输自身的限制，落在保留的实现定义段：stdio 一行超过配置上限回
`-32000`；被 stdio 在飞上限拒绝的 `tools/call` 回 `-32001`。

## 2. 方法

| 方法 | 结果 |
| --- | --- |
| `initialize` | `protocolVersion`（见 §3）、`capabilities.tools.listChanged = false`、来自 `ServerInfo` 的 `serverInfo`、配置了的 `instructions` |
| `ping` | `{}` |
| `tools/list` | `{ "tools": [ToolSpec…] }` |
| `tools/call` | `{ "content": [...], "isError"? }` |
| `prompts/list` · `resources/list` · `resources/templates/list` | `{ "prompts": [] }` · `{ "resources": [] }` · `{ "resourceTemplates": [] }`——以空作答，因为有些 harness（OpenCode）会无条件调用它们 |
| JSON-RPC 批量数组 | 逐条分派 → 一个应答数组；全是通知时无应答（见 §3 批量规则） |
| 任意 `notifications/*` | 不响应 |
| 其他一切 | `-32601` |

规则：对请求的每条应答都原样回显其 `id`（字符串或数字）；`null` 或缺省的 `id` 是
通知，不回复——分发器与 stdio 腿的 `Busy` 拒答都遵守这一点；`jsonrpc` 必须恰为
`"2.0"`；标量（非对象）消息答 `-32600`、`id: null`。服务端在
调用之间不保留任何状态——`initialize` 可以重复、跳过或与调用交错。

## 3. 协议版本协商

服务端持有一个 `VersionSet`。**未用 `with_versions` 时**两条传输各有默认集：stdio
`{2024-11-05, 2025-03-26}`，Streamable HTTP `{2025-03-26}`（`2024-11-05` 没有
Streamable HTTP 传输——它的 HTTP 形态是 HTTP+SSE，本腿不提供，所以一个请求
`2024-11-05` 的 HTTP 客户端得到 `2025-03-26`）。服务端的 `with_versions` 或 HTTP
腿的 `with_versions` 可覆盖该集合。

`initialize` 回答「不高于请求版本的最高支持版」；当所有支持版都高于请求（请求比最
旧支持版还旧）时，回答最旧的支持版：

| 客户端请求 | 服务端回答（stdio 默认） | 服务端回答（HTTP 默认） |
| --- | --- | --- |
| `2024-11-05` | `2024-11-05` | `2025-03-26` |
| `2025-03-26` | `2025-03-26` | `2025-03-26` |
| `2025-11-25`（DSH 与 OpenCode 的请求值） | `2025-03-26`——最新的支持版，绝不报错 | `2025-03-26` |
| 缺省 | `2025-03-26` | `2025-03-26` |
| 比所有支持版都旧 | `2024-11-05` | `2025-03-26` |

版本按字符串比较（`YYYY-MM-DD` 的字典序即时间序）；集合不校验日期格式。新的版本
只有在某个真实 harness 跑通之后才会加入默认集。

**批量规则。** 批量数组按服务端最新支持版决定收或拒（`VersionSet::batching_allowed`，
即最新 < `2025-06-18`）：用默认集（`2024-11-05` / `2025-03-26`）时数组就是 JSON-RPC
批量——逐条分派并回一个数组，全是通知时什么都不回；最新支持版为 `2025-06-18` 或
更新的服务端以单个 `-32600` 拒绝数组（该版本删掉了批量）。空批量答 `-32600`；批量里
的非对象元素在数组内各自答 `-32600`。

**批量上限。** 批量项数超过 `BatchLimits::max_batch_items`（默认 `DEFAULT_MAX_BATCH_ITEMS`
= 64）或其中 `tools/call` 项超过 `max_batch_calls`（默认 64）时，整批在任何一项运行前
以单个 `-32600` 拒绝；`McpServer::with_batch_limits` 可改。被拒批量若全是通知则不回包；
**空**批量恒被拒绝，与版本无关。被分派的批量会一次性物化全部应答，峰值内存 ≤
`max_batch_items` × 单条应答大小——这正是设上限的理由：64 让这个乘积对任何工具表都很小，
又给真实 harness 的批量留足余量（试过的 harness 都只发几项）。stdio 腿的上限检查在
取任何在飞许可**之前**，所以超限批量在忙与不忙两种状态下都回同一个 `-32600`；在那里
`max_batch_calls` 只是防御上限——8 个许可远在 64 个调用之前就会耗尽，过了上限却拿不齐
许可的批量以 busy 作答（见下）。

## 4. 传输

**stdio**（`run_stdio`）：stdin/stdout 上的换行分隔 JSON-RPC；stdout 只写响应，通知
不写任何东西。响应完成即写出、按 `id` 关联；循环在 EOF 处结束——此时所有在飞请求都已
作答；启动除了读第一行之外不做任何事。三条界：

- **行长**——一行在换行前至多 `max_line_bytes` 字节（默认 `DEFAULT_MAX_LINE_BYTES`
  = 1 MiB，远高于任何 `tools/call` 信封）。读端同时只持有行前缀加一个缓冲块；超限行
  被排到换行并答 `-32000`（`id` 为 `null`）——会话继续。
- **并发调用**——按项计费：每条消息按其 `tools/call` 项数占许可（单条调用占 1；批量
  每个调用项占 1，且在运行前一次性拿齐），上限 `max_in_flight_calls`（默认 8）。
  `initialize`、`ping`、各 list、畸形输入与不含 `tools/call` 的批量由读端内联应答、不占
  许可也不起任务，所以慢调用永远不会堵住它们；参数畸形的 `tools/call` 仍占许可（计费
  先于分派）。拿不齐许可的消息立刻以 `-32001`（`Busy`）拒绝而不是排队——排队会把读端
  连同后面的 `ping` 一起卡住。拒答保持 JSON-RPC 形状：请求回一条带自身 id 的错误对象，
  批量回一个数组、每个带 id 的项各一条错误对象，通知不回；而且有界：忙拒数组超过
  `max_busy_bytes`（默认 `DEFAULT_MAX_BUSY_BYTES` = 64 KiB）时收缩为一条 `id` 为 `null` 的
  `-32001` 对象（"batch refused"），被拒批量绝不放大其输入。消费方按它对自己 `busy`
  的重试方式重试。
- **坏字节**——非 UTF-8 的行答 `-32700`（`id` 为 `null`）并跳过；只有真正的 I/O 错误
  才结束会话。

**Streamable HTTP**（`HttpLeg`，`2025-03-26` 线型）：单个端点；`POST` 以 `200` 加
JSON 体作答，通知（或全是通知的批量）以 `202` 无体作答。无状态——不签发、不要求、
不理会 `Mcp-Session-Id`。用 `HttpLeg::new(server, bearer).mount_at("/mcp")` 挂进
任意 axum `Router`。每个请求按以下顺序过闸：

1. **准入**——`Bearer::Closed` 对一切答 `503`；`Bearer::Open` 对缺失/错误 token 答
   `401`。此前不看任何其他东西，所以关闭的面连 `GET` 或超限 `POST` 都答 `503`
   （错 token 则连 `GET` 都答 `401`）。
2. **方法**——只服务 `POST`；`GET` 与 `DELETE` 答 `405` 并带 `Allow: POST`。
3. **Origin**——无 `Origin` 的请求放行（非浏览器 MCP 客户端不带）；带 `Origin` 的必须
   命中请求自己的 `Host`（默认端口归一化）或用 `HttpLeg::allow_origin` 加过的源，
   否则 `403`。`Origin: null` 一律不放行。这是 MCP 的 DNS 重绑定防护：它覆盖浏览器
   （别的源上的页面不能驱动端点）；它不是鉴权——鉴权是 bearer——缺 `Origin` 也不
   证明任何东西。允许列表按源文本精确匹配，所以在重写 `Host` 的反向代理后面必须显式
   列出对外源。
4. **请求体**——最多读 `max_body_bytes` 字节（默认 `DEFAULT_MAX_BODY_BYTES` = 2 MiB，
   由本腿显式设定）；超出答 `413`。`HttpLeg::with_max_body_bytes` 可设别的上限。本腿
   自己读原始 body，所以 axum 的 `DefaultBodyLimit` 对它不生效；宿主在 router 外套限时
   须与之一致。
5. **解析/分派**——非 JSON 的 body 以 `200` 答 `-32700` 错误对象（不是 `400`：MCP 未
   规定该情形的状态码）；JSON-RPC 应答为 `200`，通知为 `202`。

## 5. 鉴权

stdio 腿不做鉴权：谁拥有管道，谁就拥有进程。HTTP 腿由 `Bearer` 守卫，且是上面闸序的
第一道：

- `Bearer::Closed`（默认）——未配置 token；每个请求都答 `503`，不分发任何东西。
  在运维打开它之前，这个面保持关闭。
- `Bearer::Open(token)`——要求 `Authorization: Bearer <token>`；缺失与错误的 token
  都答 `401` 并带 `WWW-Authenticate: Bearer`。比较（`ct_eq`）对等长值内容常量时间、
  长度不等时早退，因此 token 长度会泄漏（可接受：长度不视为机密；evernight 的 `ct_eq`
  同形）。

## 6. 本腿不包含

会话、SSE 应答形态与服务端主动流（含进度通知与 `list_changed`）、进度 token 与取消
句柄——`notifications/cancelled` 被忽略，在飞 `tools/call` 从不由本腿取消（消费方改轮询）、
`elicitation`、资源与提示词内容、结构化的 `outputSchema` 结果。请求头
`MCP-Protocol-Version`（`2025-06-18`+）被忽略：本腿无状态，协商取自 `initialize` /
自身集合。`server/discover`（`2026-07-28`）未实现：本腿只答旧式 `initialize` 形态。
连接并发、超时与调用速率限制归宿主——本腿限的是请求体与 stdio 行，不是请求速率。每一项
都等到有消费者需要时再加；契约的形状保证它们能装进 `McpHandler` 之后而不改动两条传输。
（`McpServer::handle_line` 是公开的便捷方法——解析一行并分派——留给自己做分帧的调用方；
两条腿都用 `handle_message`。）
