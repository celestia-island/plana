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

错误走两条通道，客户端始终可以区分：

| 失败 | 线上形态 |
| --- | --- |
| 协议层：未知方法、未知工具、参数畸形、JSON 无法解析 | JSON-RPC `error` 对象（`-32601`、`-32602`、`-32600`、`-32700`） |
| 工具层：处理器返回 `ToolError` | 一个**成功**的结果：`{ "content": [{ "type": "text", "text": "…" }], "isError": true }` |

## 2. 方法

| 方法 | 结果 |
| --- | --- |
| `initialize` | `protocolVersion`（见 §3）、`capabilities.tools.listChanged = false`、来自 `ServerInfo` 的 `serverInfo`、配置了的 `instructions` |
| `ping` | `{}` |
| `tools/list` | `{ "tools": [ToolSpec…] }` |
| `tools/call` | `{ "content": [...], "isError"? }` |
| `prompts/list` · `resources/list` · `resources/templates/list` | `{ "prompts": [] }` · `{ "resources": [] }` · `{ "resourceTemplates": [] }`——以空作答，因为有些 harness（OpenCode）会无条件调用它们 |
| 任意 `notifications/*` | 不响应 |
| 其他一切 | `-32601` |

规则：请求 `id` 原样回显（字符串或数字）；`null` 或缺省的 `id` 是通知，不回复；
`jsonrpc` 必须恰为 `"2.0"`；批量数组以 `-32600` 拒绝（MCP 在 `2025-06-18` 删掉了
批处理）。服务端在调用之间不保留任何状态——`initialize` 可以重复、跳过或与调用
交错。

## 3. 协议版本协商

服务端持有一个 `VersionSet`（默认 `2024-11-05`、`2025-03-26`），对 `initialize`
回答「不高于请求版本的最高支持版」：

| 客户端请求 | 服务端回答 |
| --- | --- |
| `2024-11-05` | `2024-11-05` |
| `2025-03-26` | `2025-03-26` |
| `2025-11-25`（DSH 与 OpenCode 的请求值） | `2025-03-26`——最新的支持版，绝不报错 |
| 缺省 | `2025-03-26` |
| 比所有支持版都旧 | `2024-11-05` |

版本按字符串比较（`YYYY-MM-DD` 的字典序即时间序）。新的版本只有在某个真实
harness 跑通之后才会加入默认集。

## 4. 传输

**stdio**（`run_stdio`）：stdin/stdout 上的换行分隔 JSON-RPC；stdout 只写响应，
通知不写任何东西。每个请求在自己的任务里分发，所以一次漫长的 `tools/call` 不会
拖延排在它后面的 `ping`。循环在 EOF 处结束——此时所有在飞请求都已作答；启动
除了读第一行之外不做任何事。

**Streamable HTTP**（`HttpLeg`，`2025-03-26` 线型）：单个 `POST` 端点；请求以
`200` 加 JSON 体作答，通知以 `202` 无体作答，`GET` 与 `DELETE` 答 `405`。无状态——
不签发、不要求、不理会 `Mcp-Session-Id`。用
`HttpLeg::new(server, bearer).mount_at("/mcp")` 挂进任意 axum `Router`。

## 5. 鉴权

stdio 腿不做鉴权：谁拥有管道，谁就拥有进程。HTTP 腿由 `Bearer` 守卫：

- `Bearer::Closed`（默认）——未配置 token；每个请求都答 `503`，不分发任何东西。
  在运维打开它之前，这个面保持关闭。
- `Bearer::Open(token)`——要求 `Authorization: Bearer <token>`，常量时间比较；
  缺失与错误的 token 都答 `401` 并带 `WWW-Authenticate: Bearer`。

## 6. 本腿不包含

会话、SSE 应答形态与服务端主动流、批量输入、`notifications/*` 发射
（`list_changed`、进度）、`elicitation`、资源与提示词内容、结构化的 `outputSchema`
结果。每一项都等到有消费者需要时再加；契约的形状保证它们能装进 `McpHandler`
之后而不改动两条传输。
