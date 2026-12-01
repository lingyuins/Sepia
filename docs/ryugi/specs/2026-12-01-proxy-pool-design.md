# Sepia 代理池 · 设计（规划，未实现）

状态：**仅规划**。本文档定义代理池的目标、数据模型、接入点与分期，不含任何代码改动。实现前需用户确认分期与机场格式取舍。

关联用户意图（m00002 / m00064）：
- 「引入代理池功能，这个代理池功能先规划。」——只规划，不实现。
- 作用范围（m00064 多选）：推理转发（inference）、模型发现（discovery）、插件宿主 HTTP（plugin_http）、应用内自更新（self_update）。**不含**模型元数据同步（metadata）与 AI 服务池（ai_pool）。
- 代理来源（m00064 verbatim）：「静态列表 + 订阅 URL 定时拉取（隧道/机场式代理源，二期）,需要支持大部分的代理格式」。

## 意图

让 Sepia 的出站请求可以经一组可配置、可轮换、可健康检查的代理出口，解决三类现实问题：

1. **上游地域/风控限制**：部分供应商对来源 IP 有地域或风控要求，固定出口 IP 易被限流/封禁；代理池提供多出口轮换。
2. **隧道/机场订阅**：用户已有隧道或机场订阅链接，希望网关直接消费订阅里的节点，而不是手工逐个填代理地址。
3. **出口可观测**：每个代理的可用性、延迟、最近失败原因可查，失败自动摘除、恢复自动回补。

代理池是**网关级共享资源**，不是供应商级配置：一个池可被多个供应商/路由按需引用；供应商不绑定代理时仍直连（保持现状，零回归）。

## 已定（规划基线）

- 代理池为网关级实体，独立于供应商/路由；供应商可选引用一个池（`providers.proxy_pool_id`，NULL = 直连）。
- 一期只做**静态代理列表**：手工录入代理 URL，支持 `http`/`https`/`socks5`/`socks5h`（含用户名:密码认证）。
- 二期做**订阅 URL 定时拉取**：消费隧道/机场式订阅，解析出节点并入池；订阅刷新与静态条目共存。
- 作用范围严格限定四处出站：推理转发、模型发现、插件宿主 HTTP、自更新下载。元数据同步与 AI 服务池**不接代理**（它们是网关自身的管理面拉取，走直连，避免把管理面流量也绕进用户代理）。
- 代理选择策略一期固定**轮询 + 失败摘除**：按池内健康节点轮询；连续失败 N 次摘除并进入冷却，冷却到期或手动恢复后回补。不做加权/延迟优先（留后续）。
- 代理凭据加密存储（复用 `KeyStore`），列表/接口永不返回代理 URL 里的密码明文。
- 全局总开关 `proxy_pool_enabled`（默认关）；关闭时所有引用池的供应商回退直连，不报错。
- 健康检查为**被动**（真实请求失败计数）+ 可选**主动**探测（一期不做主动探测，避免额外出口流量与费用）。

## 非目标

- 不做代理市场/公共代理抓取/自动购买。
- 不做供应商级独立代理配置（代理是池级共享，供应商只引用池）。
- 不做元数据同步、AI 服务池、MCP、passkey、控制台静态资源等管理面/入站流量的代理。
- 一期不做主动健康探测、不做加权/延迟优先选择、不做按路由/按模型的代理亲和。
- 不在网关内实现机场协议栈（vmess/vless/trojan/ss 等）的完整客户端——见「机场格式取舍」。

## 数据模型（规划）

新迁移（编号待实现时取最大+1，当前最大 `0025_route_max_attempts.sql`）：

```sql
-- 代理池
CREATE TABLE proxy_pools (
  id INTEGER PRIMARY KEY,
  name TEXT NOT NULL,
  enabled INTEGER NOT NULL DEFAULT 1,
  -- 选择策略：一期固定 round-robin；预留列
  strategy TEXT NOT NULL DEFAULT 'round-robin',
  -- 连续失败摘除阈值与冷却秒数
  fail_threshold INTEGER NOT NULL DEFAULT 3,
  cooldown_seconds INTEGER NOT NULL DEFAULT 60,
  created_at TEXT NOT NULL DEFAULT (datetime('now')),
  updated_at TEXT NOT NULL DEFAULT (datetime('now'))
);

-- 静态代理条目（密码加密：nonce + ciphertext，复用 KeyStore）
CREATE TABLE proxy_entries (
  id INTEGER PRIMARY KEY,
  pool_id INTEGER NOT NULL REFERENCES proxy_pools(id) ON DELETE CASCADE,
  -- 完整代理 URL 的加密形态；scheme/host/port 明文用于展示与选择
  scheme TEXT NOT NULL,           -- http | https | socks5 | socks5h
  host TEXT NOT NULL,
  port INTEGER NOT NULL,
  username TEXT,                  -- 可空；密码单独加密
  secret_nonce BLOB,
  secret_ciphertext BLOB,
  enabled INTEGER NOT NULL DEFAULT 1,
  source TEXT NOT NULL DEFAULT 'static',  -- static | subscription（二期）
  subscription_id INTEGER,        -- 二期：来源订阅
  position INTEGER NOT NULL DEFAULT 0,
  created_at TEXT NOT NULL DEFAULT (datetime('now'))
);

-- 运行期健康态（进程内 RoutingStats 式共享，或落库以便重启保留——一期落库）
CREATE TABLE proxy_health (
  entry_id INTEGER PRIMARY KEY REFERENCES proxy_entries(id) ON DELETE CASCADE,
  consecutive_failures INTEGER NOT NULL DEFAULT 0,
  cooldown_until TEXT,            -- NULL = 健康
  last_error TEXT,
  last_latency_ms INTEGER,
  updated_at TEXT NOT NULL DEFAULT (datetime('now'))
);

-- 二期：订阅源
CREATE TABLE proxy_subscriptions (
  id INTEGER PRIMARY KEY,
  pool_id INTEGER NOT NULL REFERENCES proxy_pools(id) ON DELETE CASCADE,
  url TEXT NOT NULL,              -- 订阅链接（可能含 token，按敏感处理）
  format TEXT NOT NULL,           -- 解析器标识：clash | v2ray-base64 | sip008 | raw-uri-list …
  refresh_seconds INTEGER NOT NULL DEFAULT 3600,
  last_refreshed_at TEXT,
  last_error TEXT,
  enabled INTEGER NOT NULL DEFAULT 1
);

-- 供应商引用（NULL = 直连，保持现状）
ALTER TABLE providers ADD COLUMN proxy_pool_id INTEGER REFERENCES proxy_pools(id) ON DELETE SET NULL;
```

说明：
- `proxy_entries` 不存完整 URL 明文，密码经 `KeyStore` 加密；展示用 `scheme://username:***@host:port`。
- `proxy_health` 落库使重启后摘除态保留；进程内仍缓存一份避免每次请求查库（与 `RoutingStats` 同模式）。
- 删除池 `ON DELETE SET NULL` 使引用它的供应商自动回退直连，不级联删供应商。

## 接入点（四处出站，严格限定）

当前出站客户端构造点（实现时据此接入）：

| 出站面 | 现状构造点 | 代理接入方式 |
| --- | --- | --- |
| 推理转发 inference | `relay.rs:16 protected_http_client(connect_seconds)`，经 `server.rs:52 AppState::http()` 缓存（按 connect 预算重建） | `protected_http_client` 增可选 `Option<reqwest::Proxy>` 参数；`AppState::http()` 改为按 (connect, 选中代理) 缓存或按代理建客户端池。每次尝试按池策略选一个健康代理 |
| 模型发现 discovery | `discovery::discover_models(&state.http(), …)`（admin.rs / ai.rs / probe.rs 多处） | 复用同一 `state.http()` 选择逻辑；发现走供应商引用的池 |
| 插件宿主 HTTP plugin_http | `plugin.rs` host `http.request` 能力，用 `state.http()`（plugin.rs:607 等） | 插件出站同样经供应商/池选择；`manifest.http_origins` 白名单不变，代理只改出口不改可达域 |
| 自更新 self_update | `self_update.rs:50 github_client()`（独立 client，follow redirects） | `github_client` 增可选代理参数；自更新走「全局默认池」或专用设置（自更新无供应商上下文，用网关级默认池） |

关键约束：
- `reqwest::Proxy::all(url)` 支持 http/https/socks5/socks5h；**socks5/socks5h 需给 reqwest 加 `socks` feature**（`backend/Cargo.toml:22` 当前 features 无 socks）。http/https 代理无需新 feature。
- 代理只影响**出口连接**，不改 TLS 校验、不改 `User-Agent`、不改 redirect 策略（推理仍 `Policy::none()`，自更新仍 `limited(10)`）。
- 共享客户端缓存键须含代理身份：现状 `AppState.http` 缓存 `(connect_seconds, Client)`；接代理后不能所有代理共用一个 Client（reqwest Client 的 proxy 是构建期固定）。方案：按代理 entry 建 Client 并缓存（`HashMap<entry_id, Client>`），或每次尝试用 `RequestBuilder` 级代理——reqwest 0.12 的 proxy 是 Client 级，故按 entry 缓存 Client。connect 预算变化时整体重建。
- 失败摘除与推理既有 `key_health` 冷却是**两层独立**机制：代理失败计代理健康，上游 429/401 计 Key 健康；一次尝试可能同时触发两者。代理摘除后该尝试换下一个代理重试（计入 `max_attempts` 预算，与无限重试功能正交）。

## 代理选择与失败处理（一期）

- 选择：池内 `enabled=1` 且 `cooldown_until` 已过（或 NULL）的条目，按 `position` 轮询（进程内游标，与 round-robin 路由同模式）。
- 失败：连接失败/TLS 失败/代理返回 407 等 → `consecutive_failures += 1`；达 `fail_threshold` → 置 `cooldown_until = now + cooldown_seconds`，记 `last_error`。
- 成功：`consecutive_failures = 0`，清 `cooldown_until`，记 `last_latency_ms`。
- 池内无健康代理：回退直连（不硬失败），并记一条池级警告（控制台可见）。理由：代理是增强而非硬依赖，全池故障不应让推理整体不可用。
- 与无限重试（`max_attempts=0`）组合：每轮尝试可选不同代理；代理全摘除时回退直连，仍按轮循环。

## 机场格式取舍（二期核心决策，需用户确认）

用户要求「支持大部分的代理格式」。现实分两类：

1. **reqwest 原生可消费**：`http://`、`https://`、`socks5://`、`socks5h://`（含认证）。订阅若直接给出这些 URI（raw-uri-list / SIP008 部分），一期解析器即可入池。
2. **机场隧道协议**：`vmess://`、`vless://`、`trojan://`、`ss://`（Shadowsocks）、Clash YAML / v2ray base64 订阅里大量是这类。**reqwest 不能直接消费**——它们不是 HTTP/SOCKS 代理，而是需要本地客户端先起一个 SOCKS/HTTP 入口的隧道协议。

取舍方案（实现前必须选定其一）：

- **方案 A（推荐，保守）**：网关只消费 HTTP/SOCKS 代理。订阅解析器识别 Clash/v2ray/SIP008/raw-uri 格式，**只提取其中已是 http/socks 的节点**；vmess/vless/trojan/ss 节点标记为「需本地转换」并跳过，控制台披露跳过数量与原因。用户若要用机场节点，需在网关外自行跑 clash/sing-box 等把机场订阅转成本地 SOCKS 入口，再把该入口（`socks5://127.0.0.1:7890`）作为静态代理录入。网关不内置机场协议栈。
  - 优点：不引入重型隧道依赖、不在网关内跑第三方协议客户端（安全/维护边界清晰）、一期即可用。
  - 缺点：机场用户需多一步本地转换。
- **方案 B（激进）**：网关内置 sing-box/clash 核心或等价 Rust 实现，把机场节点在网关内转成 SOCKS 出口。
  - 优点：订阅直接可用。
  - 缺点：引入重型依赖与协议栈攻击面、授权/维护成本高、与「网关是 AI 网关不是代理客户端」定位冲突。**不推荐**。

本文档按**方案 A** 规划；若用户选 B 需重做二期设计。

订阅解析器（二期，方案 A 下）：
- `raw-uri-list`：每行一个代理 URI，直接入池（仅 http/socks）。
- `v2ray-base64`：base64 解码后每行一个 URI，同上过滤。
- `clash`：YAML `proxies:` 列表，提取 `type: http/socks5` 节点；`vmess/vless/trojan/ss` 跳过并计数。
- `sip008`：Shadowsocks SIP008 JSON——**全部是 ss 节点，方案 A 下整体跳过**（披露）。
- 刷新：`refresh_seconds` 定时拉取（复用 hourly sweep 式后台任务），解析后**按 (scheme,host,port,username) 身份合并**进池（保留健康态），订阅来源条目 `source='subscription'`；订阅删除时其条目级联清理，静态条目不受影响。
- 订阅 URL 可能含 token，按敏感字段处理（日志/接口脱敏）。

## 管理 API 与前端（规划）

- 管理端点（admin-only，沿用 `/api/v1` 鉴权与 `MUTATION_DOMAINS` SSE）：
  - `GET/POST /proxy-pools`、`PUT/DELETE /proxy-pools/{id}`
  - `GET/POST /proxy-pools/{id}/entries`、`PUT/DELETE /proxy-pools/{id}/entries/{entry_id}`
  - `POST /proxy-pools/{id}/entries/{entry_id}/enabled`（启停）
  - `GET /proxy-pools/{id}/health`（健康态）
  - 二期：`GET/POST /proxy-pools/{id}/subscriptions`、`POST /proxy-pools/{id}/subscriptions/{sub_id}/refresh`
- 供应商创建/编辑增可选 `proxy_pool_id`（省略保留，null 直连）；`GET /providers` 返回引用。
- 前端：设置页新增「代理池」卡片（全局开关 + 池列表 + 条目编辑 + 健康态）；供应商弹窗增「代理池」下拉（直连/各池）。i18n 三语。
- MCP：一期不暴露代理池工具（管理面留控制台）；后续按需加读工具。
- 安全：代理密码加密、接口脱敏；订阅 URL token 脱敏；代理出站仍受插件 `http_origins` 白名单约束（代理不改可达域）。

## 分期

- **一期（静态池）**：数据模型（pools/entries/health + providers.proxy_pool_id）、reqwest socks feature、四处出站接入、轮询+失败摘除+全摘除回退直连、管理 API + 前端、加密与脱敏、回归测试（本地可控 SOCKS/HTTP 代理上游）。
- **二期（订阅）**：subscriptions 表、定时刷新、raw-uri/v2ray-base64/clash 解析器（方案 A 过滤）、订阅条目合并与级联、前端订阅 UI、跳过披露。
- **后续（非本期）**：主动健康探测、加权/延迟优先选择、按路由代理亲和、MCP 代理工具。

## 回归与验证（实现时）

- 本地起可控 HTTP/SOCKS 代理（测试内嵌或 `ssh -D`/小型代理 fixture），断言推理经代理出口、代理失败摘除后换代理、全摘除回退直连。
- 代理密码不出现在任何接口/日志（脱敏回归）。
- `proxy_pool_enabled=0` 时引用池的供应商直连，零回归。
- 删除池 → 供应商 `proxy_pool_id` SET NULL → 直连。
- socks5h（远端 DNS）与 socks5（本地 DNS）行为区分。
- 与无限重试组合：代理轮换不破坏 `max_attempts=0` 的按轮循环。

## 待用户确认

1. 机场格式取舍：方案 A（只消费 http/socks，机场节点需本地转换）还是方案 B（内置隧道栈）？本文档按 A 规划。
2. 自更新代理来源：用「网关级默认池」还是独立设置项？（自更新无供应商上下文。）
3. 全池故障回退直连 vs 硬失败：本文档选回退直连（代理是增强非硬依赖），是否认可？
4. 一期是否就要主动健康探测，还是只做被动失败计数？本文档一期只做被动。