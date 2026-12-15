# PLANA 中继扩展——服务档案之上的链式通信

状态：**生效**（核心实现于 `plana-rpc-client::relay` 与 npm 包
`@celestia-island/plana-rpc-client`；Tauri 适配与标准指令电池在
`plana-tauri`。英文权威版：[relay-profile.md](../../en/rpc/relay-profile.md)）

本文档是对[服务档案](service-profile.md)的**扩展**，绝非替代。服务档案
定义的是"一跳"：客户端直连服务端。中继扩展定义的是当通信双方必须
**经由**对方时怎么办：webview 经由宿主进程、宿主经由网关、网关经由下
一个中继。链可以任意长；本档案就是每一跳都要实现的那个单跳契约。

## 1. 拓扑

链 A₀ → A₁ → … → Aₙ（n ≥ 2）。角色按位置定义：

- **边缘端**（A₀）：UI/客户端——webview、egui 界面、CLI。只说纯
  JSON-RPC，且**如同直连一般**寻址远端（反向代理错觉）。
- **中继**（任意中间 Aᵢ）：宿主进程——Tauri 后台、egui 宿主、daemon、
  网关。每个中继独立路由每一帧：本地 / 转发 / 拒绝。
- **上游**（Aₙ）：一个服务档案服务端——**或另一个中继**。正是这一替
  代让四端、五端乃至 N 端成立：扩展只标准化"跳"，链由跳自然组合。

## 2. 两个通道

**边缘通道**（任意相邻两方）：一个传输 trait、三个操作——`call` 承载
请求-响应对（`call` → `reply`），`send` 承载单向帧（`event` 与所有 `op`
帧），`listen` 承载入站车道。每条消息都是一个完整 wire 帧
（`plana::jsonrpc::Frame`）加中继扩展成员：两条通道的区别只在是否欠一个
应答，帧本身带什么从不改变，故 `op` 帧的 `op_id` / `phase` / `seq` /
`ref` 跨跳保真。通道刻意与传输无关：Tauri invoke/事件、egui 通道、
stdio、进程内直连都只是同一契约的适配器（Rust 核心 `EdgeTransport`：
`call`、`send`、`listen`；JS 侧同名接口）。

三条规则让两条车道可以分别实现而不出错。`call` 只承载 `call` 或 `reply`，
别的一律拒绝；`send` 只承载 `event` 或 `op`，同样拒绝另一对——车道走错的
帧是错误（`WrongLane`），绝不悄悄改道。`call` 以**整帧** reply 兑现，并与
请求的 `id` 关联：`kind` 不是 `reply`、或 `id` 对不上的应答被拒
（`Uncorrelated`）。`listen` 交出整帧，因此订阅方能分辨 `event` 与 `op`、
并读到该 op 的 `op_id` / `phase` / `seq`，无需二次查表。

边缘消息是扁平 JSON：帧自身的成员，`relay` 与它们平级——那也是扩展成员
该在的位置
（`{"jsonrpc":"2.0","kind":"op","op_id":…,"phase":"progress",…,"relay":{"hops":1}}`）。
解析走线框规则（`Frame::parse_value` 的 `WireMode::Strict`），因此违规帧
在通道边界就被拒，而不是落到某个碰巧看一眼的远端；显式的 `relay: null`
读作不存在。

**上游通道**（中继 → 服务端）：服务档案原文——WebSocket + HTTP POST 回退、
能力协商、心跳、关闭码、三条出站车道。中继扩展不新增任何服务端语法。

## 3. 路由——每跳三态

入站帧按方法名的前导点分命名空间路由：

1. **本地**——`relay` 命名空间（保留）或应用自挂的本地命名空间（如
   `flasher.*` 特权磁盘 I/O，永不上转发路径）。
2. **转发**——**最长前缀白名单**命中，把命名空间映射到经
   `relay.conn.open` 打开的命名端点；同前缀以最后一次编辑为准。
3. **拒绝**——未列出的命名空间一律 `-32601`，中继**绝不猜**端点。

没有点的方法没有命名空间，因此路由不到任何地方（拒绝）。两者合起来即
扩展之名的由来：反向代理（边缘原样看到服务端的方法表面）+ 正向代理
（中继按自身白名单与代理策略出站）。

## 4. 保留的 `relay.*` 命名空间

结构性不可转发：路由表拒绝一切以 `relay` 为首段的条目，因此无论配置
如何被改写，系统控制方法都拉不上服务器连接。预标准化表面（按需挂
载，后挂覆盖先挂）：

| 方法 | 用途 |
|---|---|
| `relay.net.set_proxy` | 出站代理——`scheme`（`http`/`https`/`socks5`）、`host`、可选 `username`/`password`；空 host = 显式直连。 |
| `relay.net.configure_entrypoint` | 标准登录握手入口 `{url}`——公开前门；内层转发是服务端的事。 |
| `relay.conn.open` | 打开/复用到某端点的 WebSocket 或 HTTP 长轮询连接；返回转发映射所用的句柄。 |
| `relay.fwd.map` | 增加一条白名单 `{namespacePrefix, endpoint}`。 |
| `relay.fwd.list` | 列出端点与白名单。 |
| `relay.window.minimize` / `relay.window.maximize_toggle` / `relay.window.close` | 宿主窗口控制（任意宿主框架可实现）。 |
| `relay.window.state` | 窗口标签与最大化态，供界面外框同步。 |

这也解释了应用首启界面为何只有"入口 + 代理"两项：其余一切连接事实
都由这两个原生物派生。

## 5. 多跳信封

- 端到端关联：JSON-RPC `id` 原样穿透所有跳，中继成员绝不改写它。
- 防环：扩展成员 `relay: {hops, via?}` 计数跳数；每个转发的中继将其加
  一，并对计数**已达**上限（默认 4）的帧报错拒转（而不是转发出去）。
  守卫在转发之前求值，边缘自己发起的帧按零跳计（其成员缺省）。
- `via` 仅作诊断轨迹，绝不承载逻辑：每个转发跳追加自己的端点名，丢掉它
  不影响行为。
- 中继在结构上无法改动过境帧：转发逐成员克隆该帧，只推进中继上下文，故
  `kind`、`id`、`op_id`、`phase`、`seq`、`ref`、`params`、`result`、
  `error` 与 `expires_*` 原样到达。
- 没有任何一跳知道自己在链上的绝对位置——每跳套用同一契约。

## 6. 代理策略

每跳一个决策：中继设置覆盖 → 部署配置文件的 `plana.proxy` /
`plana.proxy_scheme` / `plana.proxy_username` / `plana.proxy_password`
（已退役的 `PLANA_PROXY*` 环境名不再服务它们）→ **直连**。ambient 的
`HTTP(S)_PROXY` 永不生效：流量策略是显式配置。该跳上所有拨号器都**必须**
消费同一决策——宿主的 `RpcSink` 按解析出的决策拨号，故 WS 与 HTTP 两条
车道不会分叉。

同一决策也喂给下载通道：`relay::net::download_client` 据此构造
reqwest 客户端（rustls TLS、重定向仅跟随 https、有界连接/读超时、代
理原样套用，`Direct` 即显式 `no_proxy`）；`relay::net::mirror_ladder`
把清单的 `(prefix, regions)` 镜像列表编成「用户镜像 → 源 → 公共镜
像」的有序候选梯子（WoWSP 顺序：前缀原样拼接，空 regions 的镜像属死
配置，直接剔除）。

## 7. 包落点

- 协议核心（框架无关）：crates.io 的 `plana-rpc-client::relay` 与
  npm `@celestia-island/plana-rpc-client` 的对应模块——随两包既有发
  布管线走。
- Tauri 适配 + 标准电池（`bridge_call` 与 `bridge_send` 两条命令、
  `bridge_event` 通知车道、含窗口控制在内的预挂载处理器）：`plana-tauri`
  （crates.io；默认 `bridge` feature，纯电池宿主可关）。传输契约就是
  §2 的三个操作，宿主按自家框架给它们拼写：JS 孪生实现的 Tauri 适配器用
  `bridge_call` invoke 走 `call`、用 `bridge_send` invoke 走 `send`，而
  Tauri crate 自身同时提供这两条命令与 `bridge_event` 通知车道——跑 JS
  适配器的宿主挂的是这一对 invoke。
- Tauri 之外的框架适配器（egui、stdio）随各自宿主实现 `EdgeTransport`
  与电池钩子。

## 8. 一致性要点

- 中继必须对每个请求恰好应答一次（id 关联），并必须拒绝与请求关联不上
  的应答。
- 中继必须拒绝而非猜测（不可路由帧回 `-32601`）。
- 任何配置下中继都不得转发 `relay.*` 方法。
- 中继必须在转发前执行跳数上限。
- 中继必须让帧跨跳保真：只有 `relay` 成员可以变，且只因计跳而变。
- 中继必须保持车道分离：把 `event` / `op` 帧交给 `call`（或把 `call` /
  `reply` 交给 `send`）是错误，不是改道。
- 边缘信封可携带 `relay` 扩展成员；服务档案的服务端忽略未知成员（其帧
  解析器只读自己认识的成员，且只拒绝某个 kind 明令禁止的成员），上游的
  严格性不受影响。
