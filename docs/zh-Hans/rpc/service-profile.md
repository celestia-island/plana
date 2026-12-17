# PLANA 服务档案——严格 WebSocket JSON-RPC 2.0

状态：**草案**（由 `plana-rpc-server` 实现，一致性测试套件位于
`packages/rpc-server/tests/conformance.rs`。英文权威版：
[service-profile.md](../../en/rpc/service-profile.md)）

本文档定义 celestia 托管服务对外暴露的线上协议档案，第三方可自行重新
实现。协议与 [`plana-rpc-server`] 框架均为开放实现；托管实例（如
`gateway.celestia.world`）是 celestia 自己的部署。

本档案是 JSON-RPC 2.0 的一个**窄方言**：客户端能做的是请求/响应调用、
心跳，以及在连接声明了对应能力后的客户端 `event` 帧（`client-events`）
或客户端 `op` 帧（`op`）。没有批量输入，没有服务端主动发起的流（已建立
连接上由 handler 推送的内容除外）。每一帧都是 §1.1 定义的四类线框形状
之一；`protocol_version` 恒为 `1`，能力按特性名协商。

## 1. 信封

- 信封为 `plana::jsonrpc`（`packages/plana/src/jsonrpc/types.rs`）规范定义的
  JSON-RPC 2.0——全舰队唯一的规范定义。每帧必须携带
  `"jsonrpc": "2.0"`。
- 每个 WebSocket **text** 帧一个 JSON 对象。二进制帧是协议违规（关闭码
  `1003`）。
- `call` 携带 UUID `id`：版本 4 或 7、小写且带连字符（`Uuid::parse_str`
  加一次字符串往返回比）。UUID v7 是客户端规范格式（时间有序、字典序可
  排）。数字 `id` 只在 §1.1 的旧形状上合法；kind `call` / `reply` 要求
  UUID 字符串，而 `strict` 根本不发旧形状帧，因此在 strict 下针对非 UUID
  id 的帧级拒绝以 `id: null` 应答。
- 带 `id` 的请求必须恰好被应答一次，响应回显该 id（成功携带
  `result`；失败携带 `error` 且无 `result`）。
- 对无法解析的帧，错误响应携带 `"id": null`（JSON-RPC 2.0 强制）。线框
  把这条收窄了：`reply` 只有在 `error.code` 为 `-32700` 或 `-32600` 时才
  允许 null id，因此帧级拒绝在 id 本身是合法 reply id 时回显发送方的 id，
  否则答 `null`（`strict` 会把旧形状的 id 归一为 `null`，而不是发出一帧
  旧形状）。

### 1.1 线框帧与协商能力

对端使用 `plana::jsonrpc::wire`（`packages/plana/src/jsonrpc/wire.rs`）
定义的四类帧形状。每帧携带 `kind`（`call` / `reply` / `event` / `op`）与
`jsonrpc`，其余成员按 kind 而定：

| 帧 | 必填 | 禁止 |
|---|---|---|
| `call` | `id`（UUID v4/v7）、非空 `method` | `op_id`、`phase`、`seq`、`ref`、`result`、`error`、`expires_in`、`expires_at` |
| `reply` | `id`（UUID v4/v7；`-32700`/`-32600` 错误应答可为 null）；`result` / `error` 恰有其一——除非它是 op 受理帧，此时携带 `op_id` + `expires_in` 且二者皆无 | `method`、`params`、`phase`、`seq`、`ref`；受理帧另禁 `result` 与 `error`；非受理帧另禁 `expires_in` 与 `expires_at` |
| `event` | 非空 `method` | `id`、`op_id`、`phase`、`seq`、`ref`、`result`、`error`、`expires_in`、`expires_at` |
| `op` | `op_id`（UUID v4/v7）、`phase`、`seq`（1..=2^53-1）、非空 `method` | `id`、`expires_in`、`expires_at`；按 phase：`progress`/`ask`/`input` 禁 `result`、`error`、`ref`；`answer` 必填 `ref`（指向未应答 `ask` 的 seq，1..=2^53-1）并禁 `result`/`error`；`done` 禁 `error`、`params`、`ref`；`error` 必填 `error` 并禁 `result`、`params`、`ref` |

op 受理型 `reply` 的 `expires_in` 取值 `1..=86400` 秒，可选 `expires_at`
为正的安全整数（Unix 纪元毫秒）。判据是**成员是否存在**而不只是取值：
禁止成员上显式的 `null` 与任何其他值一样被拒——解析器在读原始键集之后
才映射帧。

六种 `op` phase 为 `progress` / `input` / `ask` / `answer` / `done` /
`error`。客户端只可发起 `input` 与 `answer`；服务端只可发起 `progress`、
`ask`、`done` 与 `error`。`done` 与 `error` 是终止态，一个通道以恰好一帧
终止帧结束。

帧校验失败以 `-32600` 加机器可读的 `data.reason` 应答（取自线框枚举
`FrameReason`，序列化为 snake_case）；语法错误仍是 `-32700`。词表为
`parse`、`invalid_shape`、`batch_not_supported`、`transport_unsupported`、
`missing_kind`、`unknown_kind`、`jsonrpc_version`、`id_missing`、
`id_not_uuid`、`id_forbidden`、`method_missing`、`method_forbidden`、
`params_forbidden`、`result_and_error`、`result_missing`、`result_forbidden`、
`error_required`、`error_forbidden`、`op_id_missing`、`op_id_invalid`、
`op_id_forbidden`、`phase_missing`、`phase_unknown`、`phase_forbidden`、
`seq_missing`、`seq_invalid`、`seq_forbidden`、`ref_required`、
`ref_invalid`、`ref_forbidden`、`expires_required`、`expires_invalid`、
`expires_forbidden`、`terminal_violation`、`kind_method_mismatch`、
`direction_violation`。其中 `terminal_violation` 与 `kind_method_mismatch`
在本版**没有生产者**（枚举里有，代码里没人产生），但从对端读到的实现仍须
能解析它们。

能力按连接协商，绝不靠升版本号：
`rpc.negotiate {"protocol_version": 1, "features": [...]}` 记录对端能力
集（`kind`、`op`、`event-fanout`、`client-events`、`reverse-call`），并应答
`{"protocol_version", "features", "client_features", "wire_mode"}`
——服务端能力集、记录下来的回声、以及当前配置的方言。未知特性名应答
`-32602`（拼写错误不能读成「不支持」），`protocol_version` 不为 `1` 同样
如此。声明 `op` 或 `reverse-call` 在两端都会蕴含 `kind`：这两条路径发送
kind 帧。同一连接上的第二次握手与第一次合并。

实例恒定声明 `kind` 与 `op`，只有真的挂了广播 hub（§8.3）时才声明
`event-fanout`；`reverse-call` 在本版没有任何服务端声明。参考客户端默认
声明 `kind`、`op`、`client-events`，把 `event-fanout` 留给调用方选择——
声明它会改变服务端可以推送的内容。

三种线框模式为 `legacy`、`dual`（默认）与 `strict`。`dual` 下服务端接受
两种形状，但只向声明了 `kind` 的对端发 `kind` 帧；方言跟随连接的声明而非
单个请求的形状——声明了 `kind` 的对端，连形状是旧的请求也会收到 kind 应答
（只要该请求的 id 是 UUID）。某条应答若成不了合法 kind 帧——旧式 id、非
语法错误的 null id——则回退成旧形状。`legacy` 永远应答线框之前的形状；
`strict` 要求 `kind`，并以 `-32600` + `data.reason = "missing_kind"` 拒绝
旧形状帧。
把互相矛盾的 JSON-RPC 成员配在一起的旧帧在 `dual` 与 `legacy` 下以 `-32600` +
`data.reason = "invalid_shape"` 拒绝，而不是被读两遍。

入站 `event` / `op` 帧要求对端声明 `client-events` / `op`：未声明时的 kind
帧以 `-32600` + `data.reason = "direction_violation"` 拒绝；而线框之前的
客户端（从未声明该特性）发来的普通通知被静默丢弃——那是老客户端本来就
有的行为，保留它是为了不把能干活的旧客户端变成错误循环。心跳属控制帧，
两种方言下都豁免该门控（§5）。

## 2. 传输

| 传输 | 地址 | 说明 |
|---|---|---|
| WebSocket | `GET {path}` 升级 | 主传输；每连接一个逻辑会话 |
| HTTP POST | 同 `{path}` | 退化环境回退（对应 `@celestia-island/plana-rpc-client`）；单请求对象进、单响应对象出；handler 通知被丢弃 |

POST 回退的 HTTP 状态映射：一切已应答的调用（含 JSON-RPC 应用错误）均
`200`；不是合法帧的请求体（含批量输入）`400`；连接认证钩子拒绝时 `401`。
连接数上限是 **WebSocket 准入门规**——超额升级在握手前以 HTTP `429` 加
`-32050` 响应体拒绝——而一次性 POST 传输不占连接名额。应答镜像入站方言
（旧请求得到旧应答），`strict` 实例永远答 kind 帧。

该传输**只承载调用**：合法的 `event`、`op` 或 `reply` 帧以 `200` +
`-32600` + `data.reason = "transport_unsupported"` 应答，`rpc.negotiate`
因属连接状态同样被拒。同一道边界也按方法生效：`op.attach`、`op.detach`、
`event.subscribe`、`event.unsubscribe` 都需要连接状态，在 POST 上答
`transport_unsupported`。客户端可以在本地直接拒绝，省掉这次不可能成功的
往返。

## 3. 允许的 HTTP 面（其余一切都是 RPC）

仅以下三类豁免于"仅 RPC"规则：

1. **探针**——`GET /api/health`（引擎健康体）、healthz/readyz/ping、网
   络描述。负载均衡器与 malkuth 信息落地页说的是 HTTP，不是 RPC。
2. **凭据转发登录**——OAuth `authorize`/`callback` 浏览器重定向（HTTP
   302 流无法骑在浏览器尚未打开的 WS 上）。回调交给 SPA 一次性票据；
   SPA 打开 socket 并经 RPC（如 `rescue.open_session`）铸造会话。凭据
   除单次票据外绝不出现在 JS 可读的响应体或 URL 中。
3. **特殊协议**——MQTT 等非 HTTP 监听器占用独立端口/路径属显式部署决
   策，不在本档案范围内。

## 4. 方法命名

服务 RPC 使用 `lowercase.dotted` 命名空间（`rescue.open_session`、
`device.register`、`enrollment.mint`）。`Sync.*` / `Base.*` PascalCase
目录属于 entelecheia 工作区同步方言，不用于新服务表面。保留的通知名是
`Base.Heartbeat` / `Base.HeartbeatAck`（为 `plana-rpc-client` 默认协议的
客户端兼容性而保留）。

框架会安装下列内置方法；服务可以在自己的方法表里覆盖其中任何一个，或通过
请求守卫拒绝——只有一个例外：`rpc.negotiate` 两者都到不了，分发器在方法表与
守卫之前就回答了它：

| 方法 | 用途 |
|---|---|
| `rpc.negotiate` | 每连接的能力握手（§1.1） |
| `op.status` | 权威的 op 状态与结果（§8.2） |
| `op.cancel` | 尽力而为的取消请求 |
| `op.attach` / `op.detach` | 绑定 / 释放接收该 op 帧的连接 |
| `ops.result` | 旧式取回别名：只答结果形状 |
| `ops.cancel` | `op.cancel` 的旧式别名，应答形状相同 |
| `event.subscribe` / `event.unsubscribe` | 加入 / 离开一个广播主题（§8.3） |

`ops.settled {op_id, status}` 不是客户端调用的方法：它是推送车道上发出的
**建议性**结算通知（§8.1）。

## 5. 心跳与活性

- 客户端按自身节拍（plana-rpc-client 默认 15s）发送 `Base.Heartbeat`
  （无 id）。该帧按协商方言渲染：kind 连接上是 `kind: "event"` +
  `method: "Base.Heartbeat"` 的帧，旧连接上是裸通知。它**绝不手搓**——
  在 kind 连接上发裸通知等于发了一个旧形状帧（会被计为 legacy，`strict`
  更会以 `missing_kind` 拒绝），而那正是让健康客户端被读成断连的原因。
- 心跳是**控制帧，不是应用流量**：两种方言下都无需声明 `client-events`
  即被接受，因为拒绝心跳等于把健康连接读成断连。其余客户端事件一律受
  门控（§1.1）。
- 服务端在**控制车道**上应答 `Base.HeartbeatAck`——一条能越过 reply 与
  push 车道任何积压的优先队列，因此饱和的 reply 车道不会被误读为断连。
  应答跟随对端方言：声明了 `kind` 的对端收到 `kind` event 帧，其余收
  到旧形状通知。
- 任何入站帧（含 WebSocket Ping/Pong）都会重置空闲计时器。空闲窗口
  （默认 45s ≈ 3× 节拍）内无入站帧 ⇒ 服务端以 `4000` 关闭。

## 6. 关闭码

| 码 | 含义 |
|---|---|
| 1000 | 正常关闭 |
| 1003 | 纯文本档案上的二进制帧 |
| 1008 | 连接级策略违规 |
| 1011 | 服务端意外故障 |
| 4000 | 空闲/心跳超时 |

## 7. 错误码

标准 JSON-RPC（`-32700`/`-32600`/`-32601`/`-32602`/`-32603`）与 plana 舰队
扩展码（`plana::jsonrpc::error_codes`，特别是 `-32005` AUTH_ERROR）。本档
案新增：

| 码 | 含义 |
|---|---|
| `-32050` | 连接数达上限（被拒的 WebSocket 升级的响应体，HTTP 429） |
| `-32051` | 已声明延迟操作、却随后超出超时上限的派发；`data` 携带 `stalled`、`op_id`、`expires_in`、`expires_at` 与 `limit_ms`（见 §8） |
| `-32052` | 延迟操作 id 未知：从未签发、被服务端保留上限淘汰，或属于其他 principal（`data.reason = "unknown_op_id"`；因此本码可能在该 id 窗口**尚未**到期时出现） |
| `-32053` | 延迟操作 id 已签发但其有效期窗口已过（`data.reason = "op_id_expired"`） |
| `-32054` | 容量类拒绝：下表四种形态之一 |
| `-32055` | worker 接受 `op.cancel` 并放弃了该操作（延迟结果错误码） |
| `-32056` | op phase 违规：`op` 帧与通道状态不符（`data.reason = "phase_violation"`，另带下表列出的 `data.detail`） |

`-32054` 是**一个码四种形态**，靠 `data` 区分：

| 形态 | `data` |
|---|---|
| 延迟注册表达 pending 上限 | `{"pending", "max_pending"}`（无 `reason`） |
| op 注册表达保留上限且条目全是活的 | `{"reason": "op_registry_full", "max_entries"}` |
| op 输入字节预算或输入队列耗尽 | `{"reason": "op_input_capacity", "detail"}`，`detail` = `op_input_bytes` / `op_input_queue` |
| 事件 hub 订阅条数超出预算 | `{"reason": "hub_capacity", "max_topics"}` |

`-32056` 的 `data.detail` 词表为 `method_mismatch`、`server_phase`、
`seq_replayed`、`ref_missing`、`no_outstanding_ask`、`not_attached` 与
`op_terminal`。所有权判定先于一切内容规则，因此不属于该 op 的连接发来的
帧无论写的是什么方法或 phase，都报 `not_attached`。

`-32600` 上还可能带两个 `data.reason`：`op_frame_refused`（§8.2）与
`feature_required`（§8.3）。事件主题形状不对时 `-32602` 携带 `topic_empty`
或 `topic_too_long`（附 `max_topic_len`）；params 整体形状不对则答
`-32602` 且不带 `reason`。

应用错误**应当**在 `error.data.code` 中携带稳定的机器可读字符串（如
`"quota_exhausted"`），与人类可读消息并存。

## 8. 限制、超时与取消

- 最大并发连接：默认 100（与 scepter 对齐）；超额升级在握手前以
  HTTP 429 + `-32050` 拒绝。
- 帧/消息预算：默认 1 MiB / 4 MiB。
- 运行超过超时上限（默认 8s，低于客户端 10s 应答窗口）的 handler 会被
  **取消**并以结构化超时错误应答：已声明延迟操作的请求应答 `-32051` +
  `data.stalled=true`，并附上仍可收取的 op 句柄（`data.op_id` /
  `data.expires_in` / `data.expires_at`）；未声明延迟就超时的请求保持
  `-32603` + `data.stalled=true` 与 `data.limit_ms`。迟到的结果绝不落到
  线上。⇒ **handler 必须可安全取消。**
- **派发超时上限是「以秒计的活性护栏」，绝不是上游预算。** 它的作用是
  掐掉卡死或失控的派发，而不是限定上游可以跑多久；上游慢也不能靠调大
  它来解决。任何上游可能超过它的 handler——支付/结算请求、供应商回调、
  LLM 调用，以及一切计量型或改状态的调用——**必须**立即以延迟操作引用
  应答（见 §8.1）。改状态的派发被超时取消时后果最严重：上游可能在取消
  **之后**才完成，钱或额度花了却没有结果返回调用方。
- 批量输入（JSON 数组）以 `-32600` + `data.reason="batch_not_supported"`
  拒绝（v1）。
- 出站流量走三条车道：**control**（心跳应答、关闭——无界且优先排空）、
  **reply**（调用响应——默认有界 64；一条响应等发送预算（默认 2s）仍拿
  不到位置，就把该连接判为**卡死**并拆掉，因此停止读取的客户端不可能
  永久占住一个连接名额）、**push**（event、op 帧、服务端发起的调用——
  默认有界 256，满则丢弃并计数，慢客户端永远不能阻塞 reply 车道或正在
  结算操作的 worker）。

### 8.1 延迟操作

本档案对「不属于自己的上游延迟」的答案：handler 立即应答，调用方稍后取回。

- **立即应答。** 支持延迟的 handler 应答一帧 kind `reply`，携带 `op_id`
  （UUID v4）、`expires_in` 与 `expires_at`，且没有 `result`；旧形状把同样
  三个字段放进 `result` 里。`op_id` 是随机 UUID——不可猜测、绝非自增计数
  ——因为该 id 对有权取回的人就是一张通行证。
- **归属。** 受理记录记下已认证主体（**principal**）与发起连接；
  `op.status`、`op.cancel`、`op.attach`、`op.detach` 都经这条记录解析，
  因此服务端没签发过的 id、或属于其他 principal 的 id，一律 `-32052`
  ——与从未存在过的 id 不可区分。同一 principal 重连可 attach，不同主体
  不能接管通道。**未配置 principal 钩子的部署把所有连接放在匿名 principal
  上，此时任何知道该 id 的客户端都能取回它**：按主体隔离是服务配置该钩子
   （§9）后作出的决定，不是 id 本身的属性。
- **有效期窗口。** `expires_in` 是**自创建起算的剩余**有效期，客户端
  可见 id 的预期区间为 **10–30 分钟**（默认 30）。窗口锚定在创建时刻而
  非结算时刻，因此在窗口内重连的客户端仍能取回结果。部署可配置 1ms–24h，
  注册表如实公布被配置的值，所以这个区间是每个部署各自发布的契约。
- **取回。** `op.status {op_id}` → 结果形状——`op_id`、`status`、`method`、
  `expires_in`、`cancel_requested`，以及 `result` / `error`——另附通道簿记
  字段 `attached`、`pending_asks`、`next_seq` 与 `input_bytes`。`status` 为
  `pending` / `completed` / `failed` 之一，进入终态后 `result` / `error`
  恰有其一。`ops.result {op_id}` 是旧式别名，只答结果形状。取回是**非破坏
  性**的：
  已结算的结果在窗口内可反复取回，因此丢一个响应帧不会让调用方损失结果。
  从未签发的 id 应答 `-32052`，被服务端保留上限提前淘汰的 id 同样应答
  `-32052`；窗口已过的 id 应答 `-32053`（随后条目即被清除）。
- **取消。** `op.cancel {op_id}` → `op_id`、`status` 与
  `cancel_requested`。设计上就是尽力而为：它只记录一个 worker 可观察的
  标志（无需调度器），接受取消的 worker 以 `-32055` 结算该操作。对已结算
  的操作取消是合法应答，`cancel_requested: false`。
- **结算通知。** 当发起连接（或被重新 attach 的连接）仍在线时，推送车道
  发出 `ops.settled {op_id, status}`。它是**建议性的，绝不是权威路径**：
  不携带载荷、入队不等待，连接不在或 push 车道已满时静默丢弃（慢客户端
  绝不能把已结算该操作的 worker 卡住）。因此客户端始终以 `op.status`
  兜底。它与携带该 `op_id` 的响应之间**没有顺序保证**（立即结算的 worker
  可能先于该响应到达），因此客户端必须忽略自己不认识的 id 的通知。
- **worker 失败也是一份应答。** 返回错误的 worker 把该操作结算为
  `failed`；**panic** 的 worker 会被接住并结算为 `-32603`，消息为固定
  文案、说明 worker 发生 panic（panic 载荷绝不回显）。延迟操作绝不会因为
  worker 死掉而永远停在 `pending`。
- **有界性。** 服务端限制 pending 操作数量（达上限应答 `-32054`），用同
  一个保留条目数约束 op 注册表，并清理过期条目，因此两张表与断连客户端都
  不会无界增长。契约里还有三点必须说明：该上限约束的是**条目数而非字节
  数**（已结算的结果在被取回或过期前一直保留其载荷）；上限是**服务端**
   **全局**的（需要按调用方公平性时用请求守卫）；op 注册表满时**拒绝而非
  淘汰**——活的 op 绝不会为了让位被删掉。达到保留上限时会淘汰最旧的已结算
  条目，这是「未被取回的结果可能在窗口到期前消失」的唯一情形（此后该 id
  应答 `-32052`）。

### 8.2 op 通道

一个被受理的 op 是双向通道，不是一对调用。它的权威是服务端的 op 注册表
（`packages/rpc-server/src/wire.rs` 的 `PendingOps`），后者拥有受理记录
——op id、方法、principal、已附加连接、窗口——以及通道状态：下一个服务端
`seq`、未应答的 `ask` seq、已接受的字节数、通道是否已终止。条目在结算后
仍然存在，因此即使终止帧在饱和的 push 车道上被丢弃，`op.status` 依然
权威。

- **服务端帧。** `progress` / `ask` / `done` / `error` 携带严格递增的
  `seq`（从 1 开始）与受理时的 `method`。`ask` 把自己的 seq 登记为未应
  答；终止帧只发一次、带真实 seq，之后不再推任何帧。
- **客户端帧。** 只有 `input` 与 `answer`，各自带严格递增的 `seq`；
  `answer` 必须在 `ref` 里指向一个未应答的 `ask`；帧的 `method` 必须等于
  受理时的方法；每 op 的输入字节预算（默认 1 MiB 的 `params`）与有界输入
  队列（64 帧）共同约束调用方能塞给 worker 的量。
- **拒绝策略——owner 与陌生人分开。** **已附加 owner** 的违规（phase 方向
  不符、`seq` 重放、`ask` 不存在、方法不符、输入容量耗尽）会结束通道：
  该 op 被结算为 failed，由注册表推送唯一一帧带真实 seq 的终止 `error`
  帧（`-32056`，或 `-32054` + `reason = "op_input_capacity"`）。来自**不
  拥有**该通道的连接（未知 id、已过期 id、另一个 principal、未 attach）
  的帧属陌生人的帧：在**发送方自己的**车道上以普通 `-32600` 应答，真实
  通道原样不动。op 帧没有可用于关联的 id，因此这条应答带 `id: null`
  ——只有 invalid-request 应答允许 null id——其 `data` 对象含 `reason`
  （`op_frame_refused`）、`code`、`detail` 与 `registry_reason`：注册表
  自己的码（`-32052` / `-32053` / `-32056`）、它的 `detail` 与 `reason` 字符串。对已发出终止帧的 op 再发帧则不应答、直接
  丢弃：第二帧终止帧本身就是线框违规。
- **attach 与 detach。** `op.attach {op_id}` 把调用方连接绑定到它拥有的
  op，重连的客户端由此恢复接收该 op 的帧与建议性结算通知；
  `op.detach {op_id}` 释放绑定，worker 继续运行、结果仍可取回。两者都答
  `op.status` 形状，都先在注册表里证明所有权再动任何状态，且都只在
  WebSocket 上可用（POST 上答 `transport_unsupported`——在那里 attach 只能
  解绑别人的活通道）。
- **推送至多一次。** `op.status` 才是权威读；需要结果的客户端必须能回退到
  它，本地缓冲滞后应当被报告而不是被掩盖。
- **不托管框架时嵌入注册表。** 保留自有 WebSocket 循环的服务照样可以嵌入 op
  注册表：`OutboundHandle::bounded` 给它一条建立在有界通道上的推送车道，由宿主
  自己排空，语义与服务端车道完全一致——`try_send`、满即丢并计数
  （`push_dropped`）、永不等待——因为走的是同一条代码路径。宿主再按内置方法的
  顺序证明所有权（先在注册表 lookup 再 `attach`、先 `DeferredOps::rebind` 再迁移
  通道），并在自己的方法表里路由 `op.*`。

旧式取回对与 op 表面都由框架自身提供（`plana-rpc-server` 的内置方法表，
§4），WS 与 HTTP POST 两种传输都可用；服务可以在自己的方法表里覆盖某个
名字，或通过请求守卫拒绝。线格式即 `plana::jsonrpc::deferred` 与
`plana::jsonrpc::wire` 中的类型；`plana-rpc-client` 把它们暴露为
`OpSession`（见 §11）。

### 8.3 广播事件

服务端可以选择挂载广播 hub（默认不挂）。订阅是**建议性投递意向**：发布方
以非阻塞发送把每帧交给订阅者的 push 车道，车道满或连接已走则丢弃并计数。
订阅方**不可漏**的任何东西都不得依赖 hub——长任务的权威路径始终是
`op.status`，需要完整性的消费者从权威读重新同步，而不是等一个不会来的
重放。

- `event.subscribe {topic}` 加入主题，`event.unsubscribe {topic}` 离开。
  两者都是幂等的：重复订阅刷新车道并应答同一个计数，退订一个从未加入过
  的主题应答 `removed: false` 而不是失败。
- 订阅属于 `(连接, principal)` 而非连接本身：共享同一连接的两个主体不会
  共享订阅，重连的客户端从零开始——不继承任何订阅。连接关闭时它持有的
  订阅全部释放。
- 门控三步、顺序固定且彼此可区分：实例未挂 hub → `-32600` +
  `data.reason = "feature_required"` 且 `detail: "server_disabled"`；
  HTTP POST 传输 → `-32600` + `transport_unsupported`；对端未在
  `rpc.negotiate` 声明 `event-fanout` → `feature_required` 且
  `detail: "client_not_declared"`。两个 `feature_required` 应答都带
  `data.feature = "event-fanout"`，`transport_unsupported` 不带。
- 每连接主题预算（默认 64）超限时以 `-32054` +
  `data.reason = "hub_capacity"` 拒绝。
- 扇出帧是 `event`，其 `method` **就是**主题名、`params` 是发布方载荷；
  旧连接上同一件事以普通通知到达。主题按字节比较（不做大小写折叠、不做
  规范化），长度上限 128 字节，只有 trim 后为空或超长的名字会被拒。

## 9. 认证模型

三层可组合，均可按部署选配：

1. **连接认证**（升级时，拒绝则 HTTP 401）：钩子看到原始
   headers/URI——bearer token、一次性票据、mTLS 身份。产出每连接一份
   不透明上下文。
2. **请求守卫**（派发前，拒绝则 JSON-RPC 错误）：基于连接上下文的方法
   级授权。舰队约定：认证拒绝用 `-32005`。按调用方的公平性也归这里，因为
   它能看到正在派发的方法。
3. **连接绑定会话**（强交互服务推荐）：会话句柄存于服务端内存、以连
   接为键，绝不序列化给客户端——没有可泄漏的 bearer token，URL 里也没
   有 token。重连 ⇒ 重新认证。长期凭据属于第 1 层，不属于会话句柄。

第四道更窄的钩子挨着它们：**principal** 提取器把连接上下文变成操作所属的
主体（用户 id、租户、token 指纹——随服务自身的认证模型）。op 归属比较的
是 principal 而非连接 id，因此重连的客户端仍能访问自己的操作。未配置该
钩子时，所有连接都带匿名 principal（§8.1）。

## 10. 一致性

声称实现本档案的实现须通过 `packages/rpc-server/tests/conformance.rs` 的
套件（**15 例**）：请求/响应往返与 id 回显、UUID v7 id 原样接受、未知方法
的 `-32601`、handler 错误连 `data` 一起映射、解析错误保持连接且 `id:null`、
批量拒绝、控制车道上的心跳应答（含控制车道越过繁忙车道）、超时取消、空闲
关闭 `4000`、升级拒绝 401、守卫拒绝 `-32005` 且不派发、同方法映射表上的
HTTP POST 回退、handler 推送通知，以及停止读取的客户端被断开而不是把服务
端卡死。

线框表面（§1.1、§5、§8.2）由 `packages/rpc-server/tests/wire.rs` 覆盖
（**17 例**）：各模式下的协商 `kind` 帧与旧形状对照、strict 拒绝旧帧并以
kind 应答、`-32700`/`-32600` 分层、受特性门控的客户端事件与保留的旧式静默
路径、两种方言的心跳、op 受理记录、`op` 门控、无配对客户端 reply、HTTP
仅调用、延迟后超时的 `-32051` 应答、push 车道丢弃而不拖延 reply 车道、出错
handler 在两个平面上放弃其延迟操作，以及 reverse-call 应答（受理型与普通
型）。

op 通道（§8.1、§8.2）由 `packages/rpc-server/tests/op_channel.rs` 覆盖
（**26 例**）：WS 上完整的 input → ask → answer → done 生命周期、没有未应
答 ask 的 answer、重放的客户端 `seq`、客户端发来的服务端 phase、从不触碰
活 op 的陌生人、attach 把通道移到重连的同 principal 连接、另一个 principal
无法发帧/取回/取消、HTTP 无法 detach、派发之外开始的 op 不可取回、终止帧
释放阻塞的 worker、注册表上限跟随归一后的保留数（含淘汰顺序、预约与被拒
派发）、cancel 结算且别名形状不变、detach 后状态仍权威、输入预算、两种
应答形状、HTTP 取回状态，以及终止 op 之后的帧被丢弃。

事件 hub（§8.3）由 `packages/rpc-server/tests/hub.rs` 覆盖（**8 例**）：
幂等的 subscribe/unsubscribe、只扇出到该主题的订阅者、按 principal 划定
作用域并统计丢弃、主题预算、漏掉的订阅者绝不拖慢发布方、关闭的连接不留
残留、三处门控，以及客户端事件钩子抵达 hub。

延迟操作契约（§8.1）由 `packages/rpc-server/tests/deferred.rs` 覆盖
（**12 例**：在远小于上游耗时的超时上限下立即应答、结算后可反复取回、从
第二条连接以及经 HTTP 传输取回、结构化 `-32052`/`-32053` 与 `-32602`、
建议性 `ops.settled` 通知、过期清理、`-32054` 容量拒绝、`ops.cancel` 标志、
服务覆盖内置取回方法、worker panic，以及作为反向对照的超时守卫本身）。

客户端侧，`packages/rpc-client/tests/wire.rs`（**23 例**）端到端覆盖协商
方言（kind 客户端、旧客户端对 kind 服务端、关闭握手、对不握手对端降级、
strict 服务端、按方言渲染心跳、POST 传输打到 strict 服务端）、op 会话
（input/ask/answer/done、按 id 路由、以 status 作权威兜底、重连后重新
attach、共享客户端序号、重建会话续号、会话之间到达的帧不丢）与订阅
（扇出到订阅与通用通知车道、resubscribe 重放连接忘掉的主题、声明与 hub
门控、拒绝原因外露、主题精确匹配、POST 上本地拒绝 WS-only 方法）。
`packages/rpc-client/tests/deferred.rs` 另加 **12 例**覆盖
`RpcClient::await_op`（通知优先、无通知时轮询、跨重连取回、截止时间、未知/
过期 id 的终结语义、失败结果作为值返回、退化轮询节奏不得变成忙轮询、两个
极端值、零截止时间不发起读取、失效客户端快速失败、不可解析的 `ops.result`
报协议错误）；`packages/rpc-client/tests/client.rs`（**12 例**）与
`packages/rpc-client/tests/transports.rs`（**9 例**）覆盖关联、超时、心跳
看门狗、重连预算、Unix socket 与 `wss` 拨号；relay 模块另有 **28 例**内联
用例。TypeScript 孪生实现的五个套件（`packages/rpc_client/src/*.test.ts`）
在同一表面上共 **74 例**。

## 11. 参考实现

- **TypeScript 客户端**——`@celestia-island/plana-rpc-client`（npm）：
  分层传输 WS + HTTP 回退、可插拔心跳（默认 `Base.Heartbeat` 通知模式）、
  401 上的 token 刷新、指数退避重连。每次（重）连都跑 `rpc.negotiate`，
  默认声明 `kind` + `op` + `client-events`，把应答折算成方言（客户端声明
  `kind` ∧ 服务端宣告 `kind` ∧ 模式 ≠ `legacy`），并以服务端的**回声**
  为「连接记录了什么」的权威——回声缺失的代价是方言降级，绝不是发出对端
  读不懂的帧。op 会话在通道可用时以 `op.status` 读取、不可用时兜底到 `ops.result`；订阅经 `resubscribe`
  重放；POST 路径发 wire v1 调用形状，并在本地拒绝 WS-only 方法。
- **Rust 客户端**——`plana-rpc-client`（本工作区）：持久 WS 连接与 id
  关联（UUIDv7）、逐调用超时、心跳看门狗、指数退避重连（含快速失败
  `Failed` 态）、通知订阅、一次性 HTTP POST 回退（`http::post_rpc`）。
  它说同一套握手与方言规则，暴露 `Dialect` / `Negotiated`、每个被受理任务
  一个 `OpSession`（`next`、`send_input`、`answer`、`status`、`cancel`、
  `attach`、`detach`、`await_done`）、可 `resubscribe` 的事件订阅，以及
  作为被拒 op 帧诊断线索的 `last_refusal`。方言承载不了 op 帧时以类型化的
  `Unsupported` 错误拒绝，而不是悄悄丢弃。
- **Rust 服务端**——`plana-rpc-server`（本工作区）：支撑 §10 的框架与
  一致性套件，含 op 注册表、事件 hub 与三车道写入器。

## 12. 私有部署（受支持的部署形态）

本档案刻意与端点解耦：**任何实现都不得硬编码官方主机**。每个参考服务
的端点都来自配置，因此完全私有的舰队（纯内网工厂、气隙实验室、本地机
房）可以自行组合：

- 连接认证钩子后面自选的身份源（bearer token、一次性票据、mTLS——
  §9）；
- 任意内网地址上的 `plana-rpc-server`（或任何一致的第三方服务端），
  由纯 TCP 或内部反向代理前置；
- 以 URL 指向它的 `plana-rpc-client` /
  `@celestia-island/plana-rpc-client`——ws://、wss://、http(s)://、裸
  pod 地址都合规。

活参考：celestia 演示注册网关——一台内网 pod 上的 `evernight-gateway`
实例，其 chest-token 校验密钥与演示 chest 对齐，由 nginx 路径车道前
置；烧写器经 `?token=` 传送接入，与托管配置零代码差异。完整自托管配置
面见 `evernight/packages/gateway` 与
`evernight-appliance/packages/flasher/README.md`。
