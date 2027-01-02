<div align="center">

<img src="frontend/public/favicon.svg" width="96" alt="Sepia logo">

# Sepia

**面向个人与小团队的多供应商 AI 网关与运行控制台**

<p align="center">
  <strong>简体中文</strong> |
  <a href="#sepia-english">English</a>
</p>

<p align="center">
  <a href="./LICENSE">
    <img src="https://img.shields.io/github/license/lingyuins/Sepia?color=brightgreen" alt="license">
  </a><!--
  --><a href="https://github.com/lingyuins/Sepia/releases/latest">
    <img src="https://img.shields.io/github/v/release/lingyuins/Sepia?color=brightgreen&include_prereleases" alt="release">
  </a><!--
  --><a href="https://github.com/lingyuins/Sepia/pkgs/container/sepia">
    <img src="https://img.shields.io/badge/docker-GHCR-blue" alt="docker">
  </a><!--
  --><a href="https://hub.docker.com/r/lingyuins/sepia">
    <img src="https://img.shields.io/badge/docker-Docker%20Hub-blue" alt="docker hub">
  </a>
</p>

<p align="center">
  <a href="#capabilities">功能特性</a> •
  <a href="#protocols">协议与端点</a> •
  <a href="#quick-start">快速开始</a> •
  <a href="#deployment">部署</a> •
  <a href="#client-usage">客户端接入</a> •
  <a href="#development">开发与验证</a>
</p>

</div>

---

<a id="sepia"></a>

## 📝 项目简介

Sepia 是一个自托管的多供应商 AI 网关。连接上游模型服务，向客户端暴露一致的 OpenAI、Anthropic 和 Gemini 接口，并在一处管理路由、访问控制、配额、请求观测与费用统计。

用它为个人或小团队共享已授权的模型访问、切换供应商而无需重新配置每个客户端，或通过 Web 控制台运营私有的多模型服务。上游支持 OpenAI、Anthropic、Google Gemini 及其他兼容服务。

仓库包含可运行的 React 18 + TypeScript 控制台、Rust/Axum 网关、默认 SQLite（可选 PostgreSQL/MySQL 8）持久化及协议集成测试。没有预置供应商、演示请求或虚构监控数据。本地 WASM 插件运行时已实现（wasmtime 沙箱），插件通过本地 `.zip` 包安装；没有公共插件市场或自动更新。网关还内置 MCP 服务器（Streamable HTTP），AI 客户端可凭 Sepia 签发的客户端密钥直接管理供应商与路由、查询 Token 用量。

> [!IMPORTANT]
> 请合法获取上游 API 密钥、账号与模型服务权限，并遵守上游服务条款及所在司法辖区的法律法规。将本项目用于面向公众的生成式 AI 服务时，需自行完成相应的备案、许可、内容安全与日志留存等义务。

---

<a id="capabilities"></a>

## 功能特性

| 领域 | 能力 |
| --- | --- |
| 供应商与模型 | 管理 OpenAI、Anthropic、Gemini 兼容上游；多上游密钥、逐密钥模型范围限定、模型发现、统一多渠道地址故障转移、启停与分组；内置请求改写（静态请求头、参数正则替换、参数默认值、系统提示词替换） |
| 供应商在线监测 | 「设置 → 网关」配置间隔、超时、连续失败/恢复阈值及 HTTP 状态码例外；对启用监测的供应商周期探测，并在趋势页展示最近 24 次检查。例外仅适用于已收到的 HTTP 响应；超时、连接失败或无可用密钥仍按失败处理 |
| 智能路由 | 按模型或模式匹配路由；十一种内置策略（会话粘滞、顺序优先、加权、轮询、随机、P2C、最少使用、成本优先、延迟优先、上下文适配、粘性）叠加故障转移，新路由默认使用会话粘滞；全局与逐路由尝试预算均为 0–64（全局默认 3，路由默认继承；0 仅对可恢复失败无限重试）；多密钥轮换、失败冷却、最终上游模型记录；路由测试对每个候选发送一次真实最小推理探测
| 统一协议 | 原生及跨协议 JSON/SSE 转换，支持文本、函数工具、工具调用/结果及图像、音频、文件内容的显式映射 |
| OpenAI Responses | 函数工具、多模态输入、`previous_response_id`、会话、输入项目分页、后台轮询/取消及流事件回放 |
| 辅助端点 | embeddings、rerank、moderations、图像生成/编辑、语音合成/转写/翻译、视频生成与轮询、搜索及 Suno 风格代理，原样透传至 OpenAI 上游并复用鉴权、路由、配额与故障转移 |
| 模型广场 | 按家族聚合模型，展示各渠道可用性、输入输出和缓存读写价格。详情可按变体切换综合参考价、models.dev、OpenRouter 和 LiteLLM。同步或新增模型时按原名及归一化名称匹配参考价，逐渠道回填空价。可发送三道指纹挑战题对渠道做离线参考库比对（诊断探针，不计请求日志与配额） |
| 客户端密钥 | 可自定义或自动生成；新密钥经验证器动态码验证后可复制；模型/路由范围、金额与 Token 额度、RPM/TPM、IP/CIDR、分组与供应商限制、有效期；支持编辑、启停与删除；可单独授予 MCP 读/写访问 |
| 请求观测与费用 | 实时显示在途请求、已生成字数、首字延迟与耗时；终态记录客户端 IP/User-Agent、缓存读取/写入与推理 Token；缓存读写可分别计价（未设置时回退输入价）；可选正文记录（默认关闭，1 MiB 截断）；保留期 0 = 永久，超期请求、尝试与正文分批清理；重启恢复孤儿请求并退还未结算预留 |
| 概览与分析 | 可调整布局的概览看板，滑动/日历/自定义时间窗口与密钥筛选，模型或上游模型/客户端用量排名、实时尝试链路图、Token 活动、密钥额度与账单；洞察、趋势、排行和 MCP 调用审计独立成页 |
| 出站代理池 | 设置 → 代理管理 HTTP/HTTPS/SOCKS5/SOCKS5H 节点、订阅与粘贴导入；vmess/vless/trojan/ss 通过本地 sing-box 边车转发；供应商绑定、轮询与被动健康冷却，无可用节点时回退直连（不是强制代理或断网保护） |
| 主站与副站 | 初始化时选择站点角色，之后也可在设置中转换。主站签发配对令牌，副站凭主站地址与令牌配对后定时拉取并同步渠道（含上游密钥）、路由、分组、客户端密钥、代理池、插件、AI 服务池、工作区设置与模型广场参考数据；副站配置只读，主站不可达时沿用上次同步的配置继续服务，可随时解除配对转为主站 |
| 本地隐私保护 | 「设置 → 隐私」开关（默认关闭）。聊天请求在网关本地按规则检测邮箱、电话、中国大陆手机号与身份证号、账号、银行卡、IP、URL、API 密钥/密钥，以及中英文写法的登录密码（如「密码是 …」「password: …」，长度不限格式，6 位起即识别），按策略脱敏（替换为占位符，并在 JSON 与流式回复中还原）、拦截或提醒；支持分类开关、白名单、自定义正则和试运行。只检测正文、工具参数和工具结果，签名与加密续传内容原样转发；占位符由网关主密钥派生，命中的原文不写入请求记录 |
| MCP 服务器 | 内置 `/mcp` Streamable HTTP 端点，44 个管理工具（23 读 + 21 写）。可查供应商、路由、密钥、模型目录、分组、插件、设置、代理池、用量、分析、时间序列、实时路由、在途请求、服务商在线监测历史、渠道报错、请求详情、审计与版本更新检查。写入覆盖供应商创建/编辑（协议、代理池、请求改写、在线监测、自动模型同步）、路由增改删、启停、定价、网关设置、分组增删改、模型元数据同步、服务商模型同步、目录检测、推理测试、模型名归一化规则与真实路由探针。以客户端密钥鉴权并逐请求复核授权，读写权限默认关闭，调用审计随请求保留期清理 |
| AI 辅助管理 | 可选 OpenAI 兼容 AI 服务池（默认关闭）；按模型家族分批生成路由提案，人工勾选后走正常路由 API 创建；模型名归一化规则编辑器与离线 AI 工作流 |
| 插件系统 | 本地 `.zip` 安装（manifest 权限校验、SHA256 记录、semver 拒降级），wasmtime 沙箱执行（fuel/epoch 超时、内存上限、无 WASI）；请求/路由/响应改写、观测、插件供应商与 RPC 钩子及 kv/secret/http/log 宿主能力；控制台启停、配置编辑、沙箱 iframe 插件 UI 与卸载 |
| 运行控制台 | 管理员初始化与登录、多用户角色（admin/editor/viewer）与 Passkey 通行密钥、客户端密钥登录（用调用接口的客户端密钥登录，只查看该密钥自己的用量与限额）、供应商/路由/密钥/插件配置、模型广场、请求日志、Token/费用分析与运行参数设置；中文、English、日本語；主题分 Sepia 与 Octopus 两套，各自可选深色、浅色或跟随浏览器，请求日志在模型旁显示客户端请求的思考等级，请求详情页也列出思考等级；设置 → 外观可选择请求日志样式（选择主题时切到该主题的样式，Sepia 表格或 Octopus 详细卡片，可再单独调整）与导航样式（Sepia 分组侧栏或 Octopus 浮动导航：窄屏图标底栏、宽屏文字侧栏），隐藏与排序偏好保留。设置含常规、网关、路由、AI、代理、外观、安全、隐私、导航、数据库与主站/副站标签页 |
| 应用内更新 | 「系统」页检查 GitHub Release，在后台下载当前平台发布包并显示进度，校验 SHA256 后暂存到数据目录并自动重启；容器内更新同样生效且随数据卷保留，镜像升级到更新版本后自动清理旧暂存 |
| 安全与持久化 | SQLite / PostgreSQL / MySQL 存储配置与观测数据，上游密钥与插件 secret 加密，管理员 HttpOnly 会话 Cookie，上游重定向不转发凭据 |

在供应商表单选择 **OpenAI 兼容** 后，可选择跟随客户端、Chat 优先、Responses 优先、仅 Chat Completions 或仅 Responses。前三种模式可在同一供应商内回退到另一端点。已有 `openai` 和 `openai-responses` 渠道分别对应跟随客户端和 Responses 优先。

密钥、供应商与智能路由列表将启用项排在前面、禁用项放在后面。创建或编辑路由时，只有已启用供应商可加入候选；已有路由中指向停用供应商的候选仍保留在其已选配置中。供应商列表的移除按钮会先要求确认，再永久删除该供应商、上游凭证、模型目录与异步任务绑定；相关路由候选一并移除，仅删除因此失去全部候选的路由。请求、尝试与已记录正文保留。仅想临时停用时请使用启停开关；永久删除不可撤销。

当前不支持多候选输出、公共插件市场/插件自动更新或任意供应商内置工具的通用转换；插件策略钩子仍在内置策略之前重排/排除候选。网关本体的应用内更新已支持（见「应用内更新」）。

<a id="protocols"></a>

### 协议与端点

| 接口 | 常用端点 |
| --- | --- |
| OpenAI Chat / Responses | `POST /v1/chat/completions`、`POST /v1/responses`（含后台响应读取、输入项目列表与取消） |
| Anthropic Messages | `POST /v1/messages`（要求 `anthropic-version: 2023-06-01`） |
| Gemini | `POST /v1/models/{model}:generateContent`、`:streamGenerateContent`（`/v1` 与 `/v1beta` 均可） |
| 模型列表 | `GET /v1/models`（按凭据选择格式：Bearer → OpenAI，`x-api-key` → Anthropic，`x-goog-api-key` → Gemini） |
| 图像 / 音频 | `POST /v1/images/generations`、`/v1/images/edits`、`/v1/audio/speech`、`/v1/audio/transcriptions`、`/v1/audio/translations` |
| Embeddings / rerank / 审核 | `POST /v1/embeddings`、`/v1/rerank`、`/v1/moderations` |
| 视频 / 搜索 / Suno | `POST /v1/videos`、`/v1/video/generations` 及 `GET` 轮询；`POST /v1/search`（含 `alpha/search`、`tools/search`、`tools/fetch` 别名）；`/suno/submit/:action`、`/suno/fetch` |
| MCP 管理面 | `POST /mcp`（Streamable HTTP；`GET` 恢复事件流、`DELETE` 结束会话），Bearer 客户端密钥 + 独立 MCP 授权，非推理端点 |

可用特性取决于上游供应商、模型与转换路径；协议专属工具与字段不一定能精确映射。本 README 描述当前源码树，部署版本请以对应 Release 说明为准。

---

<a id="quick-start"></a>

## 快速开始

### 使用 Docker 本地试用

镜像支持 `linux/amd64` 与 `linux/arm64`，同时发布到 GHCR 和 Docker Hub。使用仓库中的 `compose.yaml`，先生成一次主密钥并写入权限受限、不进入 Git 的 `.env`：

```sh
umask 077
printf 'SEPIA_MASTER_KEY=%s\n' "$(openssl rand -base64 32)" > .env
docker compose --env-file .env up -d
curl http://127.0.0.1:5000/api/v1/auth/status
```

打开 [http://127.0.0.1:5000](http://127.0.0.1:5000)，按页面显示的初始化令牌设置至少 8 位的管理员密码并完成登录。命名卷 `sepia-data` 在容器替换后保留数据库与初始化状态。

也可以直接运行镜像（版本标签示例：`ghcr.io/lingyuins/sepia:v0.3.12`、`lingyuins/sepia:0.3.12`）：

```sh
docker pull ghcr.io/lingyuins/sepia:latest
docker pull lingyuins/sepia:latest
```

### 发出第一个请求

1. 在控制台添加供应商：填写上游地址与 API 密钥，用「获取模型」批量检测并勾选可用模型，保存；已保存供应商可另用「推理测试」验证真实推理链路。上游地址可直接填原始域名（如 `https://api.example.com`），也可填带版本号的地址（如 `https://api.example.com/v1`）——网关会自动补全各协议的路径（Gemini 亦接受 `…/v1beta`）。
2. 创建路由：按顺序选择候选模型，启用路由；可用路由测试逐候选验证连通性。
3. 创建客户端密钥：授权对应路由或模型，按需设置额度与限速。可填完整自定义密钥；留空自动生成。新密钥复制默认要求管理员验证器的 6 位动态码；管理员可在「设置 → 安全」关闭此复制验证要求，关闭后仍须管理员会话。该选项不改变密钥创建或登录验证。
4. 将客户端基础地址指向 `http://127.0.0.1:5000/v1`，使用 **Sepia 签发的客户端密钥**（不是上游密钥）。

在 shell 中设置 `SEPIA_CLIENT_KEY` 后，先列出该密钥可用的模型：

```sh
curl --fail-with-body http://127.0.0.1:5000/v1/models \
  -H "Authorization: Bearer ${SEPIA_CLIENT_KEY}"
```

再发起一次对话，将 `your-route` 替换为已启用的路由或模型：

```sh
curl --fail-with-body http://127.0.0.1:5000/v1/chat/completions \
  -H "Authorization: Bearer ${SEPIA_CLIENT_KEY}" \
  -H "Content-Type: application/json" \
  -d '{"model":"your-route","messages":[{"role":"user","content":"Hello"}]}'
```

---

<a id="deployment"></a>

## 部署

### 桌面发布包

GitHub Release 为 Windows x64、Linux x64 和 Linux ARM64 提供 `.tar.gz` 及对应 `.sha256`（macOS 安装包暂时停发）。下载并校验后解压，从包根目录启动；数据库迁移已编译进二进制，无需另附 SQL 文件：

```sh
# Linux / macOS
./bin/sepia-gateway

# Windows（PowerShell）
.\bin\sepia-gateway.exe
```

包内包含 `README.md`、`LICENSE`、`bin/sepia-gateway[.exe]` 和 `frontend/dist/`。可从任意工作目录运行，运行数据默认保存在用户数据目录，也可用 `SEPIA_DATA_DIR` 指定。桌面包默认使用操作系统 Keyring；设置 `SEPIA_MASTER_KEY` 时会优先使用该显式主密钥。macOS 包未签名或公证，首次运行可能出现 Gatekeeper 提示，请在 macOS 隐私与安全性设置中确认是否允许运行。

### Docker 存储与安全

Compose 将端口仅绑定到本机回环地址，并要求在 `.env` 中提供 `SEPIA_MASTER_KEY`（密钥与数据分离，推荐）。直接 `docker run` 可以不传该变量：容器内没有持久 OS Keyring，网关会自动生成主密钥并持久化到数据卷内的 `master-key` 文件（0600 权限），重启后继续使用，不会丢失。此时密钥与加密数据同在一个卷中，请保护并备份整个 `sepia-data` 卷；显式设置 `SEPIA_MASTER_KEY` 则密钥与数据分离，更安全，但必须与卷一起备份且不能轮换——丢失或更换主密钥会使已有上游凭据无法解密。已有桌面条目和 OS Keyring 密钥不会自动迁入容器。

远程或局域网部署必须使用 HTTPS 反向代理，设置 `SEPIA_TRUSTED_PROXY=true`，并在容器环境中移除 `SEPIA_HTTP_LOOPBACK_COOKIE`，使管理员 Cookie 保持 `Secure`。不要把未启用 HTTPS 的网关端口直接暴露到不受信网络。镜像不内置主密钥、管理员密码、初始化令牌或供应商凭据。

开启 `SEPIA_TRUSTED_PROXY=true` 后，网关按 `X-Forwarded-For`（取最左侧合法地址，缺失时回退 `X-Real-IP`）识别真实客户端 IP，请求记录的 `client_ip` 与客户端密钥的 IP 白名单都按它判定；关闭时忽略这些请求头，只使用 TCP 直连地址。仅在网关前确有受信代理时开启，直接暴露端口时开启会允许客户端伪造来源 IP。Docker 自身的 `-p` 端口映射不会附加转发头，记录的仍是桥接网关地址；需要真实 IP 时请在容器前部署 nginx / Caddy 等转发 `X-Forwarded-For` 的代理。**代理必须覆写（而非追加）转发头**：网关取最左侧地址，若代理把客户端自带的 `X-Forwarded-For` 原样保留在左侧（如 nginx 默认的 `$proxy_add_x_forwarded_for` 追加语义），客户端即可伪造来源 IP 绕过密钥 IP 白名单。nginx 应使用 `proxy_set_header X-Forwarded-For $remote_addr;`（Caddy 的 `reverse_proxy` 默认覆写，无需额外配置）。

### 出站代理池与隧道节点

在「设置 → 代理」开启代理池，创建池并添加普通代理节点、订阅地址或粘贴节点分享链接，再在供应商编辑器选择该池。订阅支持 raw URI、V2Ray、Clash 与 SIP008 格式；无法支持的协议或传输会跳过并统计，拉取失败或没有可用节点时保留原节点。

vmess/vless/trojan/ss 节点由本机 sing-box 子进程提供回环 SOCKS5H 入口，目标域名交给隧道出口解析。首次启用隧道节点时自动下载并校验官方二进制，也可在该页的 `sing_box_path` 设置本地可执行文件；状态卡显示运行状态、就绪节点数、版本和路径。节点凭据加密保存，启动时的临时明文配置在入口就绪后删除。

代理覆盖绑定供应商的推理、模型发现与探针，以及使用默认池的插件宿主 HTTP 和应用内更新；模型元数据同步与 AI 服务池保持直连。总开关关闭、未绑定池、池停用或无健康节点时均回退直连；**需要禁止直连时，应另用网络策略约束出口**。

### 主站与副站

一个网关要么是主站（配置的来源），要么是同步某个主站的副站。初始化向导里选择站点角色；之后在「设置 → 主站/副站」里也可以转换：主站可以转为副站（首次同步会用主站配置覆盖本站的渠道、路由、客户端密钥和同步设置，主站渠道数量远少于本站时会先提示确认），副站可以解除配对转回主站。

配对流程：在主站的「设置 → 主站/副站」创建配对并复制令牌（只显示一次），然后在另一台网关填写主站地址与令牌。副站每 15 秒检查一次主站的配置版本，版本或表行数变化时下载完整配置并按主键合并：主站新增或修改的行被写入，主站删除的行被移除，副站自己的请求记录、额度用量、对话与控制台账号不受影响。两站各自保留自己的主密钥，密钥在配对令牌鉴权的连接内传输并在副站重新加密，配对不需要重启。

副站上的渠道、路由、密钥、分组、代理池、插件、AI 服务池与同步的设置只读，管理写入会被拒绝（HTTP 409，错误码 `replica_readonly`），MCP 写入工具同样被拒绝；副站仍可管理自己的控制台账号、工作区名称与网关地址，以及备份、恢复、升级与数据库切换。主站撤销配对后，副站保留上次同步的配置并停止更新。要求副站能够访问主站地址，且两站都升级到支持该功能的版本。

主站不可用时，客户端可以改用副站地址继续请求：副站使用同步过来的客户端密钥、路由和模型处理请求，并自行记录。副站处理完的请求会随每个同步周期回传给主站（请求记录与每次尝试记录，不含对话正文），主站故障期间积压的记录在恢复后自动补齐；回传的请求在主站的请求记录里带有「副站 · 配对名称」标记，这些请求消耗的 Token 与费用也会累加到主站对应客户端密钥的额度里（副站故障期间用量很大时，主站恢复后该密钥可能立即触发限额）。配对之前副站已有的记录不会回传，副站自己的记录始终保留。切换到副站地址这一步由客户端完成：客户端自身支持多个地址、手动修改地址，或通过 DNS/负载均衡切流。

### 环境变量

| 变量 | 用途 |
| --- | --- |
| `SEPIA_DATA_DIR` | 默认 SQLite 数据库、初始化令牌、主密钥文件、更新暂存与 sing-box 资源所在目录 |
| `SEPIA_DATABASE_URL` | 首次数据库 URL：`sqlite://…`、`postgres://…` / `postgresql://…`、`mysql://…`（MySQL 8）；缺省使用 `SEPIA_DATA_DIR/sepia.db`。设置页保存的连接优先，`--reset-database-config` 后重新使用此变量或默认 SQLite |
| `SEPIA_REDIS_URL` | 可选 `redis://` 连接，仅用于跨实例控制台变更提示的尽力 Pub/Sub 转发；不可达只记录日志并继续，不是持久存储，也不参与启动、推理、配额或结算 |
| `SEPIA_LISTEN` | 网关监听地址，默认 `127.0.0.1:5000` |
| `SEPIA_MAX_BODY_MIB` | HTTP 请求体上限，默认 32 MiB，范围 1–512；反向代理的请求体限制仍需单独配置 |
| `SEPIA_BOOTSTRAP_TOKEN` | 为自动化部署显式指定一次性初始化令牌 |
| `SEPIA_MASTER_KEY` | Base64 编码 32 字节生产主密钥；优先于 OS Keyring 与数据目录密钥文件，不能轮换；容器可选（缺省时自动生成并持久化到数据目录 `master-key`） |
| `SEPIA_FRONTEND_DIR` | 可选的控制台构建目录绝对路径；容器已设置 |
| `SEPIA_HTTP_LOOPBACK_COOKIE=true` | 允许监听在 `0.0.0.0` 任意端口的本机/受信局域网 HTTP 容器映射省略 `Secure`；远程部署必须移除 |
| `SEPIA_TRUSTED_PROXY=true` | 非回环监听所必需；由受信代理终止 TLS，并按 `X-Forwarded-For` / `X-Real-IP` 识别真实客户端 IP |
| `SEPIA_DEV_INSECURE_KEYSTORE=1` | 仅 debug 构建使用文件测试密钥；禁止用于生产 |
| `SEPIA_GATEWAY_URL` | Vite 开发代理目标，不是浏览器管理 API 的跨域地址 |
| `SEPIA_METADATA_SOURCE` | 模型广场元数据主源，默认 `https://models.dev/api.json`（models.dev 目录）；也接受 OpenAI 风格 `{data: […]}` 模型列表地址 |
| `SEPIA_FINGERPRINT_SOURCE` | 模型指纹参考库源：单个以 `/` 结尾的镜像基础 URL，或包含 `unified_bank.json` 与 `shared_detector.bin` 的本地目录（离线/内网网关）；缺省依次尝试 `https://lm.ikale.io/data/` 与 JSDMirror。下载缓存保存在 `SEPIA_DATA_DIR/fingerprint/data.bin`，容器重启后保留；下载遵循标准 `HTTPS_PROXY`/`HTTP_PROXY`/`ALL_PROXY` 环境变量（不走网关代理池），首次成功加载后源固定到进程重启 |
| `SEPIA_OPENROUTER_SOURCE` | OpenRouter 实时元数据覆盖层（OpenAI 风格模型列表），默认 `https://openrouter.ai/api/v1/models`；设为空字符串可禁用 |
| `SEPIA_LITELLM_SOURCE` | LiteLLM 价格校准表，默认 `https://raw.githubusercontent.com/BerriAI/litellm/main/model_prices_and_context_window.json`；只填充其他源缺失的价格/上下文，不覆盖已有值（无前缀键的厂商官方价优先于 azure/ 等前缀条目）；设为空字符串可禁用 |
| `SEPIA_UPDATE_SOURCE` | 应用内更新的 Release 检查源（GitHub `releases/latest` API 地址），默认 `https://api.github.com/repos/lingyuins/Sepia/releases/latest` |
| `SEPIA_GITHUB_TOKEN` | 可选的 GitHub 令牌，提高更新检查的 API 速率限制；仅用于读取 Release 信息 |

### 数据库后端、Redis 与数据迁移

默认使用 SQLite，数据库文件为 `<SEPIA_DATA_DIR>/sepia.db`，不需要额外数据库服务。首次可用 `SEPIA_DATABASE_URL` 指定外部后端；管理员也可在「设置 → 数据库」中测试并切换连接。控制台保存的连接优先于环境变量，重启与容器重建后继续生效；`SEPIA_DATA_DIR` 必须持久化且可写，它还保存主密钥、切换状态、更新暂存与 sing-box 等资源：

| 后端 | URL 示例 | 说明 |
| --- | --- | --- |
| SQLite（默认） | `sqlite:///var/lib/sepia/sepia.db?mode=rwc` | 绝对路径使用三个斜杠；`mode=rwc` 允许创建缺失文件；不设置变量时使用数据目录默认文件 |
| PostgreSQL | `postgres://sepia:<密码>@db.example.com:5432/sepia` | 同时接受 `postgresql://` |
| MySQL 8 | `mysql://sepia:<密码>@db.example.com:3306/sepia` | 按 MySQL 8 连接语法配置 |

- 首次启动会自动执行编译进二进制的版本化迁移；数据库账号需要在该库建表、建索引和读写数据的权限。离线导入要求目标 PostgreSQL 库没有业务数据。
- URL 中的用户名和密码必须按 URL 规则做百分号编码：`@` 写成 `%40`，`:` 写成 `%3A`，`/` 写成 `%2F`，`?` 写成 `%3F`，`#` 写成 `%23`，`%` 写成 `%25`。把完整 URL 保存在权限 `0600`、不进入 Git 的环境文件中，不要写进 shell 历史或命令行参数；容器部署时应使用文件或密钥注入，不要提交 `.env`。
- TLS/SSL 参数按驱动与数据库的官方语法追加在 URL 查询串中（例如 PostgreSQL 的 `sslmode`）。生产环境应要求 TLS 并限制数据库只接受来自网关的地址。
- 数据库**失败关闭**：启动时 URL 无法解析、scheme 不受支持或连接失败，网关在开始监听前退出；不会回退 SQLite，也没有内存或临时文件兜底。运行中数据库不可用时，鉴权、请求接纳、配额预留与结算等依赖持久化的事实返回错误而不是继续放行。

**同一数据库只允许一个活动网关。** 启动先以原始连接取得远端数据库咨询锁并校验已有主密钥标记，再执行版本迁移、加载配置与恢复孤儿请求；锁连接丢失时停止网关。不要用多个网关副本共享同一数据库做水平扩展或负载均衡——配额预留、在途请求、SSE、登录限流、路由统计与 tunnel 监管都保存在单个进程内，第二个实例会破坏请求账务并读到过期快照。SQLite 文件同样只应由一个网关进程使用。

**Redis 是可选的尽力通知通道，不是数据库。** 设置 `SEPIA_REDIS_URL=redis://127.0.0.1:6379/0` 只会让控制台变更提示通过 Pub/Sub 转发给其他实例；这不改变「同一数据库只允许一个活动网关」的约束，也不构成集群或水平扩展支持。它不保存凭据、配额、配置、推理数据或请求记录，也不能用于备份。Pub/Sub 最多投递一次，断线期间的通知会丢失，订阅端会重新读取 SQL 数据库并每 30 秒重新对齐配置快照。Redis 不可达或地址无效时只记录日志（不打印可能含密码的地址）并继续本地模式，不影响启动、推理、配额和结算，请求路径也不会等待 Redis。单网关部署无需 Redis。

**在设置中切换。** 「设置 → 数据库」仅管理员可用，支持 SQLite、PostgreSQL 和 MySQL 8：

1. 选择后端并输入连接 URL；SQLite 只接受数据目录内的文件名。先测试连接：预检只读取 schema、迁移记录、主密钥标记和权限，不创建目标文件、不执行迁移、不写业务数据。
2. 选择「仅连接」或「迁移数据」。仅连接不复制任何数据，已有库必须能由当前主密钥解密；空库会展示一次性初始化令牌，保存并确认后才能切换。自动迁移仅支持 SQLite → 空 PostgreSQL，包含历史、正文、凭据、插件及其他全部业务表；MySQL 只支持直接连接，不支持自动导入。
3. 确认后网关暂停新请求与后台写入，最多等待在途请求 60 秒；未排空则取消切换并继续服务旧库。迁移过程显示阶段和逐表进度，不删除旧库，也不自动清理迁移失败的目标 schema。
4. 网关自动重启当前版本，浏览器跟踪脱敏状态并自动重连。新库启动验证失败时自动恢复之前的连接并重启一次；旧库也无法启动时停止重试，需按下方方式恢复。连接新库后按该库的账号登录；空库使用之前保存的令牌初始化管理员。

连接 URL 不会由 API 回显，也不保存在浏览器；本机配置与切换文件受 Unix `0600` / Windows 当前用户 ACL 保护。备份数据目录时同样按密钥文件保护。切换配置与应用更新互斥；数据目录只读时不能从控制台切换。

**Docker 与 systemd 恢复。** 容器无需修改环境变量即可通过设置切换；目标数据库必须能从容器网络访问（容器里的 `localhost` 不是宿主机），且 `/data` 持久卷和原主密钥不能更换。若切换与自动回退都失败，先停止网关，再运行 `--reset-database-config` 清除控制台连接并恢复环境变量/默认 SQLite，然后重新启动。该命令不删除数据库：

```sh
# Compose：用同一服务配置和数据卷执行恢复，然后启动服务
docker compose stop sepia
docker compose run --rm --no-deps sepia --reset-database-config
docker compose up -d sepia

# systemd：使用原环境与数据目录，以 sepia 用户执行同一参数
sudo systemctl stop sepia
sudo -u sepia env SEPIA_DATA_DIR=/var/lib/sepia /usr/local/bin/sepia-gateway --reset-database-config
sudo systemctl start sepia
```

使用独立 Compose 文件时，为以上各条命令加上原来的 `--env-file` / `-f` 参数。重置只恢复连接选择，不会把新库写入的数据复制回旧库；切回前必须备份并对账。

**离线迁移（仅 SQLite → PostgreSQL）。** 除设置页的停写迁移外，也可手动停机导入；不支持在线迁移、SQLite → MySQL 或 PostgreSQL/MySQL 反向迁移：

1. 停止旧网关（Docker 或 systemd），确认没有进程继续写库。
2. 备份源库。停止后复制 `sepia.db`、`sepia.db-wal` 与 `sepia.db-shm`，或执行 `sqlite3 /path/sepia.db ".backup '/backup/sepia.db'"`。只复制主文件会漏掉仍留在 WAL 中的已提交数据。
3. 准备**空** PostgreSQL 数据库，设置目标 `SEPIA_DATABASE_URL`，并授予建表与读写权限。
4. 保持原主密钥完全不变：使用同一个 `SEPIA_MASTER_KEY`，或同一个数据目录里的 `master-key` 文件。换钥会让导入后的加密凭据与插件密钥无法解密。
5. 执行迁移命令；目标 PostgreSQL 由 `SEPIA_DATABASE_URL` 指定：

   ```sh
   SEPIA_DATA_DIR=/path/to/old-data \
   SEPIA_DATABASE_URL='postgres://…' \
   sepia-gateway migrate-database --source /path/sepia.db
   ```

   未设置 `SEPIA_MASTER_KEY` 时命令读取已有的 `SEPIA_DATA_DIR/master-key`，或当前用户 OS Keyring 中的原密钥；缺失时拒绝，不生成新密钥。
6. 命令先验证原主密钥，再校验源库 `integrity_check`、外键与表结构，要求目标库无业务数据，在单个 PostgreSQL 事务中复制全部表并推进自增序列，并打印每张表的行数。把报告与源库逐表核对（至少 `requests`、`attempts`、`request_bodies`、配额与供应商相关表），不一致就不要切流。
7. 用同一主密钥启动新网关，验证控制台登录、供应商密钥可解密、配置可编辑、真实推理成功且请求日志写入新库。
8. 回滚只在切换前安全：新 PostgreSQL 尚未接收任何业务写入时，可以停新网关并改回旧 SQLite。一旦新库已产生请求或配置变更，旧 SQLite 已不是完整事实，直接切回会丢失这些数据；必须先把新库数据导出并对账，仓库不提供自动反向迁移。

**备份与恢复。** 可恢复的备份由三部分组成：数据库的 SQL 转储或一致性备份（SQLite `.backup`、`pg_dump`、`mysqldump`）、原始主密钥（`SEPIA_MASTER_KEY` 或数据目录中的 `master-key`，必须成对保存且不能更换）、以及数据目录中的非数据库资源（初始化令牌、更新暂存、sing-box 等；供应商、路由、密钥与插件数据都在数据库里）。转储中保留的是加密后的密文，没有主密钥无法恢复。恢复旧二进制前先核对它的迁移版本：新版迁移过的数据库可能无法被旧版启动或读取，应使用与备份同期的发布版本，或先在数据库副本上验证。

**内置加密备份（设置 → 数据库）。** 仅限管理员可用，SQLite、PostgreSQL 和 MySQL 都能备份：归档内是可移植的数据库快照，三种数据库的备份可以互相恢复。先设置一个恢复口令：网关不保存该口令，每个备份都用由它派生的密钥做逐块认证加密，归档内同时带有数据库快照与主密钥，因此只凭口令即可解密出完整可恢复的数据。可立即备份或每日定时备份（按网关本地时间，错过会在当天补跑一次）；可选择是否包含请求正文，按每日/每周/每月保留策略与总容量上限清理，并始终保留最新两个。可配置 S3 兼容存储，每个新备份都会用 SigV4 签名上传一份副本（凭据加密保存在网关，保存时留空 Secret Key 表示沿用原值）。「校验归档」验证完整性与认证；「恢复检查」额外解密快照、运行 `integrity_check` 并确认其中的主密钥与数据库标记匹配。恢复在控制台内完成：对已有备份点「恢复备份」，或用「导入备份」上传另一台网关导出的 `.sepia` 文件（分片上传，最大 64 GB）。网关先排空进行中的请求，再在一个事务里把备份写入当前数据库，中途失败则原有数据保持不变；随后自动重启，用备份中的管理员账号登录。全新网关不必先创建管理员：在初始化页面选择「改为从备份恢复」，输入初始化令牌和备份的恢复口令即可。恢复口令、定时设置和远程副本配置随归档一起带过去。通过 `SEPIA_MASTER_KEY` 固定主密钥的部署，只能恢复用同一密钥创建的备份；忘记口令的归档无法解密，更换口令只影响之后创建的备份。

**部署示例。** 根目录 `compose.yaml` 是默认 SQLite 单容器，不启动任何外部服务。按需使用独立示例：

| 文件 | 用途 |
| --- | --- |
| `deploy/compose.postgres.yaml` | 网关 + PostgreSQL；数据库不发布主机端口，仅经 Compose 内部网络访问 |
| `deploy/compose.mysql.yaml` | 网关 + MySQL 8；同样不发布数据库端口 |
| `deploy/compose.redis.yaml` | 叠加到任一 Compose 示例，增加内部 Redis，不发布 6379，也不作为网关启动依赖 |
| `deploy/sepia.service`、`deploy/sepia.env.example` | systemd 运行示例，含最小权限、专用用户与 `0600` 环境文件 |

Compose 示例需要 `.env` 中的 `SEPIA_MASTER_KEY`、`SEPIA_DB_PASSWORD`（MySQL 另需 `SEPIA_DB_ROOT_PASSWORD`）和完整 `SEPIA_DATABASE_URL`（密码按 URL 编码）。例如：

```sh
docker compose --env-file .env -f deploy/compose.postgres.yaml up -d
docker compose --env-file .env -f deploy/compose.mysql.yaml up -d
docker compose --env-file .env -f deploy/compose.postgres.yaml -f deploy/compose.redis.yaml up -d
```

systemd 示例以 `sepia` 用户运行，数据目录为 `/var/lib/sepia`，监听 `127.0.0.1:5000`。数据库与 Redis 可指向本机或远程服务。环境文件权限为 `0600`，不要提交真实密钥。首次安装前，将 `PACKAGE_DIR` 设为解压后同时含 `bin` 和 `frontend` 的 Linux 发布包目录，在源码根目录执行以下命令。手动升级时同步替换二进制与控制台资源，保留现有环境文件，确认 `SEPIA_FRONTEND_DIR` 指向 `/usr/local/share/sepia`。

```sh
sudo install -m 0755 "${PACKAGE_DIR:?}/bin/sepia-gateway" /usr/local/bin/sepia-gateway
sudo install -d -m 0755 /usr/local/share/sepia
sudo cp -R "$PACKAGE_DIR/frontend/dist/." /usr/local/share/sepia/
sudo chmod -R a+rX /usr/local/share/sepia
sudo useradd --system --home /var/lib/sepia --shell /usr/sbin/nologin sepia
sudo install -m 0644 deploy/sepia.service /etc/systemd/system/sepia.service
sudo install -d -m 0750 /etc/sepia
sudo install -m 0600 deploy/sepia.env.example /etc/sepia/sepia.env
sudo systemctl daemon-reload
sudo systemctl enable --now sepia
```

Compose 中的 `postgres:16-alpine` 与 `mysql:8.0` 镜像标签仅作配置起点。真实服务回归通过 `SEPIA_TEST_POSTGRES_URL`、`SEPIA_TEST_MYSQL_URL` 和 `SEPIA_TEST_REDIS_URL` 显式启用；未配置时输出跳过原因，不能视作已验证相应服务。切换前仍应在目标环境演练备份恢复与真实推理。

### 生产模式（源码运行）

先构建控制台，再从仓库根目录启动网关：

```sh
npm run build --prefix frontend
cargo run --release --manifest-path backend/Cargo.toml
```

网关直接托管 `frontend/dist/`，控制台与管理 API、推理 API 保持同源。生产环境不要设置调试密钥文件开关。

控制台支持 PWA：通过 HTTPS（或 localhost）访问时，可在浏览器菜单中「安装 Sepia」作为独立窗口应用。Service Worker 只缓存静态界面外壳供离线打开；`/api` 与推理接口始终直连网关，数据与登录状态不会被缓存。离线时界面可打开，但网关功能需要网关在线。

### 应用内更新

控制台「系统」页显示网关当前版本，可检查 GitHub Release 中的最新版本并一键更新：点击后网关立即开始下载，下载在后台进行并显示进度，页面可以随时离开，回来后继续显示；网关校验随包发布的 `.sha256`，将新版二进制与前端暂存到数据目录（`<数据目录>/updates/<版本>/`），随后自动重启进入新版本，页面在网关恢复后自动刷新。重启失败或超时会显示原因，不会盲目刷新页面。

- 更新只接受 semver 更高的版本；下载、校验或解包失败不会改动现有安装，失败原因显示在页面上，可以直接重试。
- 下载连接中断，或连续 30 秒没有收到数据时，网关会自动重新下载，最多尝试 3 次。
- Docker 中同样可用：镜像内的二进制只读，但更新暂存在 `/data` 卷中，容器启动时入口二进制会自动交接到暂存的新版本，容器重启后更新依然生效。重建或升级到包含更新版本的镜像后，旧暂存会被自动清理。
- 更新需要管理员会话；检查与下载默认走 GitHub，可用 `SEPIA_UPDATE_SOURCE` 指向镜像源，用 `SEPIA_GITHUB_TOKEN` 提升速率限制。

---

<a id="client-usage"></a>

## 客户端接入

将客户端基础地址指向 Sepia，而不是上游供应商，并使用控制台创建的客户端密钥。

网关发往上游的请求默认携带 `User-Agent: Sepia/<版本号>`（如 `Sepia/0.3.12`）；出站请求已通过改写规则或插件设置 User-Agent 时使用该值。客户端原始 User-Agent 单独记录在请求日志中，不会因默认出站头而丢失。

### OpenAI Chat Completions

```sh
curl http://127.0.0.1:5000/v1/chat/completions \
  -H "Authorization: Bearer $SEPIA_CLIENT_KEY" \
  -H "Content-Type: application/json" \
  -d '{"model":"your-route","messages":[{"role":"user","content":"Hello"}]}'
```

### OpenAI Responses

```sh
curl http://127.0.0.1:5000/v1/responses \
  -H "Authorization: Bearer $SEPIA_CLIENT_KEY" \
  -H "Content-Type: application/json" \
  -d '{"model":"your-route","input":"Hello"}'
```

非后台 `store:false` 响应不能被后续读取；后台响应会保留轮询所需状态。响应 JSON 不包含 SDK 客户端便利属性 `output_text`。

`previous_response_id` 只接受已完成的响应。网关重启后会将中断的任务标为 `failed`，不会自动重发。分页读取 `input_items` 时，请将上一页的 `last_id` 原样作为 `after` 传回，即使原输入没有 ID 或 ID 重复也能继续翻页。

历史 `input` 数组中的 `type: "reasoning"` 项会按原顺序转发给 Responses 上游。DeepSeek 的明文思考在 Chat 的 `reasoning_content` 和 Responses 的 `reasoning_text` 之间转换，支持 JSON、流式增量和工具调用后的历史回传。推理摘要和 `encrypted_content` 作为 Responses 专用数据处理。参见 [DeepSeek 思考模式](https://api-docs.deepseek.com/zh-cn/guides/thinking_mode/)和 [Responses API](https://api-docs.deepseek.com/zh-cn/guides/responses_api/)。

使用支持 OpenAI 持续推理的上游时，将渠道设为 **仅 Responses**。向 `/v1/responses` 提交 `reasoning.experimental.persistent.deadline: "24h"` 和 `tools: [{"type":"clock"}]`，省略 `reasoning.effort`。长任务使用 `background: true`，保留 `store: true`，再用 Sepia 返回的响应 ID 查询或取消。持续推理使用非流式创建，后台轮询由运行中的 Sepia 实例管理。参见 [OpenAI 持续推理指南](https://developers.openai.com/api/docs/guides/persistent-reasoning)。

### Anthropic Messages

```sh
curl http://127.0.0.1:5000/v1/messages \
  -H "x-api-key: $SEPIA_CLIENT_KEY" \
  -H "anthropic-version: 2023-06-01" \
  -H "Content-Type: application/json" \
  -d '{"model":"your-route","max_tokens":128,"messages":[{"role":"user","content":"Hello"}]}'
```

`GET /v1/models` 使用 `x-api-key` 时可省略版本头；`POST /v1/messages` 仍要求 `2023-06-01`。

Anthropic `thinking` 与 `redacted_thinking` 内容块在请求历史和 JSON 响应中按原样保留给 Anthropic 客户端/上游；流式 thinking 与 signature delta 在块结束时重组为同一原生块。转发到 OpenAI、Responses 或 Gemini 时省略这些专有块，不将推理文本或签名泄漏为正文。

### Gemini

```sh
curl "http://127.0.0.1:5000/v1/models/your-route:generateContent" \
  -H "x-goog-api-key: $SEPIA_CLIENT_KEY" \
  -H "Content-Type: application/json" \
  -d '{"contents":[{"role":"user","parts":[{"text":"Hello"}]}]}'
```

同时支持 `/v1beta` 和 `:streamGenerateContent`。共用模型列表入口根据凭据选择格式：`x-goog-api-key` 返回 Gemini 格式，Bearer 返回 OpenAI 格式，`x-api-key` 返回 Anthropic 格式。

### 辅助端点（OpenAI 兼容透传）

以下端点将请求体原样转发到 OpenAI/OpenAI Responses 上游（Anthropic/Gemini 供应商不参与），复用客户端密钥鉴权、模型范围、路由匹配、配额与故障转移；上游终态错误按原状态码和正文返回，二进制响应保留上游 Content-Type：

- `POST /v1/embeddings`、`/v1/rerank`、`/v1/moderations`
- `POST /v1/images/generations`、`/v1/images/edits`（multipart）
- `POST /v1/audio/speech`、`/v1/audio/transcriptions`、`/v1/audio/translations`（后两者 multipart）
- `POST /v1/videos`、`/v1/video/generations`；轮询 `GET /v1/videos/:task_id`、`GET /v1/video/generations/:task_id`
- `POST /v1/search` 及别名 `/v1/alpha/search`、`/v1/tools/search`、`/v1/tools/fetch`
- Suno 风格代理：`POST /suno/submit/:action`、`POST /suno/fetch`、`GET /suno/fetch/:task_id`

```sh
curl http://127.0.0.1:5000/v1/embeddings \
  -H "Authorization: Bearer $SEPIA_CLIENT_KEY" \
  -H "Content-Type: application/json" \
  -d '{"model":"your-embedding-model","input":"Hello"}'
```

异步提交返回网关全局唯一的任务 ID，后续视频轮询与 Suno fetch（含批量）须使用该 ID；网关映射回原始上游任务 ID，并固定使用提交时的供应商、密钥与地址（后续编辑地址不改变已有任务）。任务按客户端密钥隔离，其他密钥不可见；Suno 批量仅接受同一提交渠道的任务，媒体 clip ID 不变。升级前已有任务仍可用原 ID 轮询。若上游已创建任务但绑定保存失败，提交返回明确错误，重试可能重复创建任务。

### MCP 服务器（AI 客户端管理网关）

网关内置 MCP（Model Context Protocol）服务器，端点为 `{网关地址}/mcp`（Streamable HTTP）。AI 客户端可凭 Sepia 签发的客户端密钥直接管理供应商与路由、查询 Token 用量：

```json
{
  "mcpServers": {
    "sepia": {
      "url": "http://127.0.0.1:5000/mcp",
      "headers": { "Authorization": "Bearer YOUR_CLIENT_KEY" }
    }
  }
}
```

- 授权独立于推理：在密钥编辑弹窗开启「允许访问 MCP 服务器」（读）与「允许通过 MCP 修改配置」（写，依赖读），两者默认关闭；推理侧的 `*` 模型授权不会隐式获得 MCP 访问。设置 → 安全另有管理员专属总开关（默认开启，关闭后端点返回 404）。
- 19 个读工具包括 `list_providers`、`list_routes`、`get_usage`、`get_analytics`、`get_usage_series`、`get_live_usage`、`get_live_routing`、`get_key_usage`、`list_client_keys`、`get_model_catalog`、`list_requests`、`list_channel_errors`、`get_request_attempts`、`get_request_bodies`、`list_groups`、`list_plugins`、`get_settings`、`list_proxy_pools`、`list_audit`。窗口类工具支持滑动/日历周期与 `custom` 自定义区间，并可按 `key_id` 过滤。
- 10 个写工具包括 `create_provider`、`update_provider`、`create_route`、`update_route`、`delete_route`、`set_provider_enabled`、`set_route_enabled`、`set_model_price`、`set_normalize_rules`、`test_route`。`set_normalize_rules` 整体替换模型名归一化规则（路由前缀/功能后缀/显式映射），写入前按控制台同一契约整套校验（保护 token、上下文尺寸、非法正则、不稳定/冲突映射一律拒绝）。正则用 Rust 引擎，不支持环视/反向引用。只读密钥的工具列表不含写工具，越权调用返回工具级错误而不断开会话。工具不提供上游密钥、客户端密钥明文、插件 secret 或订阅完整 URL。
- 每个 HTTP 请求都重新鉴权：密钥禁用、撤销 MCP 授权或关闭总开关立即生效，已有会话不会延长授权。
- MCP 读权限覆盖全网关，包括其他密钥的名称、IP、审计摘要和已记录的对话正文。只给信任的密钥开启。
- `list_client_keys` 只返回调用密钥自身的完整策略，其他密钥仅列出 ID、名称和启用状态。`list_proxy_pools` 只列池信息和隧道汇总状态。`list_plugins` 的 `config` 固定为 `{}`（`config_redacted: true`），请用 `config_present` 判断是否已保存非空配置。
- `get_settings` 不返回控制台专属设置、隐私白名单或自定义检测规则。服务商和路由列表用 `rewrite_redacted` 标出隐藏的非空参数默认值和替换规则，字段值为 `null`；更新时请省略要保留的规则，`[]` 表示清空。
- 每次调用写入审计，随请求历史保留期一起清理。参数摘要会遮蔽密钥类字段、隐私白名单、自定义检测规则、改写请求头的值、参数默认值与替换规则。读取旧审计时也会脱敏，但不会重写历史数据。
- 通过 MCP 创建的服务商不含上游密钥，需在控制台补录密钥后才能推理；统一多渠道地址的编辑仍留在控制台。
- MCP 写授权允许通过 `set_settings` 修改全网关的隐私保护、密钥登录失败次数限制、重试与超时、正文记录与保留期、在线监测、AI 服务池与代理池总开关、工作区名称和网关地址。MCP 服务器总开关、密钥复制动态验证要求、隧道内核路径仅可在控制台修改；归一化规则请用 `set_normalize_rules`。
- 写入工具若报告“配置已保存，但运行时快照刷新失败”，数据库修改已生效但推理可能仍用旧配置；不要直接重试创建操作，以免重复创建。先排查数据库读取错误，再刷新运行时配置或重启网关。

#### 用 MCP 排查渠道报错

1. 调用 `list_channel_errors`，传入 `{"provider":"渠道名称","http_status":429,"limit":10}` 查询最近 10 次匹配的上游尝试。可组合使用 `provider`（当前名称）、`provider_id`、`model`（上游模型）和 `http_status`。传 `{}` 查看全部渠道的最近报错。每页默认 20 条，可选 1–100 条。将 `next_before_id` 作为下一页的 `before_id`，保留相同筛选条件，直到返回 `null`。
2. 对照尝试的 `status` 和请求的 `request_status`。`retry` 后请求仍可能成功。超时等非 HTTP 错误的 `http_status` 为 `null`。查询覆盖保留期内仍关联渠道的报错，按尝试 ID 倒序排列，不受 `list_requests` 最近 200 条请求的限制。
3. 用返回的 `request_id` 调用 `get_request_attempts`，默认只查有序尝试链。传入 `{"request_id":"请求 ID","include_full_log":true}` 可同时查看请求摘要 `request` 和已记录的 `bodies`。未记录时 `bodies` 为 `null`，仍可查看尝试链。此参数不会开启正文记录或补录历史数据。正文沿用 `log_bodies`、保留期和每份 1 MiB 的记录上限。渠道错误信息沿用网关已保存的诊断，可能经过脱敏和截断。

---

### 插件示例与开发入口

示例源码单独维护在 [Sepia-plugin-examples](https://github.com/lingyuins/Sepia-plugin-examples)，不是主仓库的子模块。需要本地示例时，从主仓库根目录执行：

```sh
git clone https://github.com/lingyuins/Sepia-plugin-examples.git plugin-examples
cd plugin-examples
rustup target add wasm32-unknown-unknown
cargo build --locked --target wasm32-unknown-unknown --release
node package.mjs
```

已有 `plugin-examples/` 目录时直接进入，不要重复克隆。构建得到 `sepia-examples.zip`，在「插件」页以管理员身份安装。中英文示例文档说明十个事件、配置开关、RPC 与宿主能力边界；`provider.models` / `provider.fetch` 返回的是明确的合成演示数据，不是真实模型服务。SDK 位于 `backend/plugin-sdk/`，示例通过锁定的 Git 提交引用它；本地 SDK 覆盖仅用于开发，不应提交。

<a id="development"></a>

## 开发与验证

### 技术栈与环境要求

| 模块 | 实现 |
| --- | --- |
| 控制台 | React 18、TypeScript、Vite、Recharts、Headless UI、Lucide |
| 网关 | Rust stable、Axum、Tokio、Reqwest、wasmtime |
| 数据 | SQLite（默认）、PostgreSQL、MySQL 8、SQLx、版本化迁移 |
| 安全 | AES-GCM、Argon2、SHA-256、操作系统 Keyring、HttpOnly Cookie、WASM 沙箱 |

- Node.js 22.18+（推荐 Node.js 24）与 npm
- Rust stable 与 Cargo
- Windows 构建：Visual Studio C++ Build Tools，并在 MSVC Developer Command Prompt 中运行 Cargo
- 生产环境：操作系统 Keyring（Windows/macOS）、显式 `SEPIA_MASTER_KEY`，或数据目录内自动生成的 `master-key` 密钥文件（无持久 Keyring 的平台，如 Linux/容器）

### Windows 一键开发启动

在仓库根目录运行：

```bat
start.cmd
```

脚本会在缺少依赖时执行 `npm ci --prefix frontend`，并分别打开网关和前端窗口：

- 控制台：http://localhost:5173
- 网关：http://127.0.0.1:5000

首次启动时，网关窗口会显示一次性初始化令牌。打开控制台完成管理员初始化；已有管理员时直接登录。关闭两个服务窗口即可停止开发服务。

### 手动开发启动

在仓库根目录分别执行：

```sh
npm ci --prefix frontend
npm run dev --prefix frontend
cargo run --manifest-path backend/Cargo.toml
```

Vite 将 `/api` 和 `/v1` 代理到 `http://127.0.0.1:5000`。可通过 `SEPIA_GATEWAY_URL` 为 Vite 指定其他网关地址。

### 控制台数据与资源

- 金额预留和结算采用本次尝试准入时实际渠道与原始模型的价格。切换渠道会重新核算预留。后续调价、补价或删除模型不会改写历史费用和计价覆盖。新记录即使费用舍入为零也能记录计价状态。旧记录缺少该状态，仅将有正费用的成功记录计入已计价。
- 供应商健康按各次尝试的实际结果统计。在途和取消请求不计入失败。删除客户端密钥后，历史费用仍计入账单并单独汇总。同名密钥的趋势按 ID 区分。
- 供应商在线监测是独立于推理请求的周期性探测：只检查启用监测的供应商，按网关设置的间隔、超时与连续失败/恢复阈值更新在线状态；到达的 HTTP 状态码可按例外列表视为成功，但连接失败、超时和无可用密钥不会被例外状态码掩盖。趋势页每个供应商展示最近 24 次检查。它不代表每个模型都可用，也不生成推理请求记录。
- 在供应商页面分组筛选菜单底部或供应商编辑器的分组下拉菜单中打开「管理渠道分组」，可以新建、重命名和删除自定义渠道分组。仍有渠道归属于该分组，或客户端密钥策略引用了它时无法删除；删除分组不影响路由。获取模型与测试使用当前草稿的静态请求头。已保存供应商可开启每小时自动获取上游模型；所有启用密钥的目录并集是权威列表，成功同步时会删除上游已移除的模型及其该渠道路由候选，并按匹配模式补入新候选。任一密钥发现失败或全部返回空目录时，本轮不改目录，避免部分结果导致误删。AI 生成路由时会列出跳过的失效服务，其他可用服务继续工作。
- 路由的「匹配模式」留空时，只能手动添加候选。填写 `gpt-*` 等模式后，同步会补回所有匹配但缺失的候选，单独的 `*` 匹配全部模型。已有路由若只想保留手选模型，请清空匹配模式，移除多余候选后保存。上游已下架的模型仍会在同步时移除。
- 辅助请求遇到 429 时，在尝试预算内优先轮换同一地址的可用密钥。已绑定的异步任务仍使用原提交密钥。

- 手机上可在「设置 → 外观」选择 Sepia 侧边抽屉或 Octopus 图文底栏。左右滑动底栏可以查看其他页面。窄屏下，请求记录按字段分行显示，创建和调整路由时可在模型目录下方查看已选模型，用上下箭头调整顺序。
- 模型广场保留完整目录数据，网格每页显示 48 个模型家族、列表每页显示 60 个；搜索和筛选后再分页。加载失败提供重试，不会把失败响应显示为空目录。
- 升级后在模型广场点一次「同步模型数据」即可保存各源的独立记录。模型可按家族或厂商分组，支持供应商、分组、可用性与可路由状态筛选。在供应商页点击「查看模型」会清除其他筛选并打开该供应商的模型列表。
- 打开详情，选择原始模型变体、参考来源和目标渠道，点击「采用此来源价格」预填价格，确认保存后只更新该渠道的所选变体。缺项和缓存零价保留渠道当前值。仅有输入价时也可预填，若渠道尚无输出价，需补充正数才能保存。输入价或输出价明确为零时，草稿显示 `0`，需改为正价才能保存。来源切换或取消编辑不会写入价格。`$0` 表示来源明确报零价，`—` 表示缺少报价。
- 综合记录以 models.dev 为基础，OpenRouter 提供的正价格和上下文优先，LiteLLM 补缺。前两源都不可用时，LiteLLM 独立提供目录。同步按供应商和原始模型 ID 分别回填，先查精确名称，再查去前缀的名称和归一化名称。免费、批量和折扣标记只匹配精确 ID。输入输出两项都为空时才回填这对价格，缓存读写分别补空。已填价格会保留，归一化规则在下次同步或新增模型时用于价格匹配。
- 管理接口响应支持 gzip；大型模型目录不再以未压缩 JSON 穿过反向代理。若代理仍返回 502，请同时检查网关与代理日志，并确认代理没有剥离或改写 `Accept-Encoding` / `Content-Encoding`。
- 查看者可以查询记录，但不能编辑或启停供应商、路由，也不能安装插件。管理密钥和插件仍需要管理员权限。
- 在供应商的「连接方式」中可选择 HTTP 或声明了 `provider.fetch` 的已启用插件。没有 `provider.models` 时手动添加模型 ID。切换连接会沿用已有密钥，确认地址和绑定后先保存再测试。
- 反向连接插件需要 `session` 权限。安装可信插件后，在插件页面签发独立的连接令牌。本地连接器使用 `wss://网关域名/plugins/{插件ID}/connect` 主动接入，反向代理须保留路径、Authorization、WebSocket 升级和子协议头。不要将令牌放入 URL。供应商的绑定值按该插件的说明填写，本地模型服务密钥留在本机。
- 先用「获取模型」核对节点共享的模型，再执行「推理测试」。连接仅在当前网关进程内有效。并发已满或节点离线时会按路由策略尝试其他候选。轮换或撤销令牌、停用或卸载插件会中断对应连接及在途请求。已开始输出的流不会自动重放。
- 请求与审计页支持保留期内的服务端搜索、分页和本地时间范围筛选，概览密钥额度随请求事件更新。CSV/JSON 导出与清空全部历史位于「设置 → 常规」。导出仅含最近 200 条，清空会删除网关全部历史（包括尝试与正文），两者范围不同。
- 全局与逐路由的 `max_attempts` 均接受整数 0–64。全局默认 3，1–64 表示包括首次调用在内的尝试上限；路由更新时省略该字段保留原值，传 `null` 恢复继承。
- 文本推理在向客户端打开流之前遇到上游 HTTP 错误，会在剩余尝试预算内继续其他端点与候选；预算按实际上游尝试计数，不是模型数，双端点和密钥轮换也会消耗次数。预算耗尽会记录明确原因，未尝试的候选不代表失效；已打开的流不会中途切换模型。0 表示对可恢复失败继续轮询，全部为终止类错误时仍会结束。
- 请求详情在宽屏分三栏：左侧按顺序显示尝试记录和错误，中间显示请求信息、Token 用量和最终状态，右侧显示已保存正文；窄屏按摘要、尝试、正文纵向排列。正文默认折叠，展开才读取；大正文只渲染有限预览，复制和下载保留完整已记录内容（不恢复服务端已截断的部分）。
- 请求卡片只显示状态，不重复展开错误。启用「记录请求与响应正文」后，新请求的尝试记录会在 HTTP 状态和端点下显示可提取的上游错误消息（限长，遮盖本次使用的 API 密钥）。没有上游消息或未开启记录时，仍显示网关诊断；历史记录不会补录。
- 变更操作按受影响的数据域刷新，图表按需加载，界面字体随构建产物自托管，不依赖 Google Fonts CDN。
- 流式资源上限：单个上游 SSE 帧最多 1 MiB（与网络分块大小无关），超限会终止为失败并返回流错误。关闭正文日志的普通流不保留完整回复；开启时只采集最多 1 MiB 正文前缀并显式标记截断。Responses 为完整输出、编码器状态与事件重放共用 16 MiB 保留预算，按文本/参数体积、重放副本和节点开销计费，不是固定 Token 上限或 16 MiB 纯文本额度。超限以 `failed` 结束，读取和重放都保留有界的已接收输出前缀，输出项标记为 `incomplete`，不会报告完整成功。

### 目录结构

| 位置 | 职责 |
| --- | --- |
| `frontend/` | React 控制台、样式、测试与 Vite 配置 |
| `backend/` | Rust 网关与集成测试 |
| `backend/migrations/` | SQLite、PostgreSQL、MySQL 版本化迁移（编译进发布二进制） |
| `backend/plugin-sdk/` | no_std WASM 插件 SDK（wasm32-unknown-unknown） |
| `plugin-examples/` | 示例插件源码（独立仓库；本地检出目录不纳入本仓库跟踪） |
| `sepia-octopus-receive/` | Octopus 备份导入插件源码（独立仓库；本地检出目录不纳入本仓库跟踪） |
| `Dockerfile` | 双架构、非 root 容器构建 |
| `compose.yaml` | 本机回环端口与命名卷部署（默认 SQLite） |
| `deploy/` | PostgreSQL、MySQL、Redis 独立 Compose 示例与 systemd 服务单元 |
| `scripts/release-version.mjs` | 发布版本元数据同步与检查 |
| `scripts/` | 原生包打包与解压启动检查 |
| `.github/workflows/` | 验证（`tests.yml`）、正式发布（`release.yml`）与测试版本（`prerelease.yml`）三个 workflow |
| `start.cmd` | Windows 开发启动脚本 |
| `temp/` | 本地临时文件，内容不进入 Git |

### 验证命令

正式发布的默认路径是 **GitHub Actions 远程验证**，不要求本地运行完整 Cargo、Clippy、前端测试或构建。这样可以避免在本机生成大量 Cargo target、增量缓存和 Windows PDB 调试符号。

本地发布前只做轻量检查：

```sh
node scripts/release-version.mjs --check X.Y.Z
git diff --check
git status --short
```

`release-version.mjs` 检查 Cargo 包版本、前端包及 lockfile、Cargo lockfile 和 README 版本示例是否一致；它不编译或安装依赖。确认差异后提交版本文件，先推送 `main`，再推送 `vX.Y.Z` 注解 Tag。Release workflow 会在 GitHub runner 上执行全部前端和 Rust 检查、三个原生平台打包及 smoke test、双架构 Docker 构建和容器检查，只有全部通过后才发布 GitHub Release 和镜像。

仓库有三个 workflow：

- **Tests**（`tests.yml`）：推送到 `main`、提交 Pull Request 或手动触发时运行全部检查，不打包、不发布。Release 和 Prerelease 把它作为验证作业调用，三处共用同一套检查。
- **Release**（`release.yml`）：由 `vX.Y.Z` Tag 触发（`v*-test.*` 除外），也可以手动触发做一次远程预检——预检会完成验证和构建，但不创建 Release、不推送镜像。
- **Prerelease**（`prerelease.yml`）：由 `vX.Y.Z-test.N` 形式的 Tag 触发，其中 `X.Y.Z` 必须等于当前 Cargo 包版本。它会构建同样的原生安装包和双架构镜像，发布为 GitHub 预发布版本，镜像只打 `vX.Y.Z-test.N`、`X.Y.Z-test.N` 和 `test` 标签，不会更新 `latest`，也不会被应用内更新读取。用于在正式发版前测试某个提交。

只验证不需要发布时，也可手动触发 Tests：

```sh
gh workflow run tests.yml --repo lingyuins/Sepia --ref main
```

下面的命令仅用于**有明确需要的本地开发调试**，不是发布前置条件：

```sh
npm run typecheck --prefix frontend
npm test --prefix frontend
npm run build --prefix frontend
cargo fmt --manifest-path backend/Cargo.toml --check
cargo clippy --manifest-path backend/Cargo.toml --all-targets -- -D warnings
cargo test --manifest-path backend/Cargo.toml
```

浏览器冒烟测试：将 `SEPIA_SMOKE_GATEWAY` 设为与源码匹配的网关可执行文件绝对路径，运行 `npm run smoke --prefix frontend`。默认使用已安装的 Chrome，也可用 `SEPIA_SMOKE_BROWSER` 指定 Chromium 可执行文件。脚本启动临时 SQLite 网关、Vite 和本地上游，不编译 Rust，不使用现有网关数据。

Release 的 `verify` 任务还会运行浏览器冒烟测试、真实 sing-box 隧道测试和进程重启验证。本地复现隧道测试时，将 `SEPIA_TEST_SING_BOX` 指向本机可执行文件，再运行 `cargo test --manifest-path backend/Cargo.toml --lib tunnel::tests`。未设置时，依赖真实进程的用例会跳过。

已有调试版网关和 `frontend/dist` 时，在仓库根目录运行 `node scripts/verify-lifecycle.mjs`。脚本使用临时 SQLite 数据库和本地发布源，验证切库后旧会话失效，再编译一个临时版本，验证应用内更新后会话、数据和新版控制台可用。若使用了自定义 `CARGO_TARGET_DIR`，运行脚本时请保持相同设置。

本地调试确实需要编译时，优先使用可删除的专用 target 目录，并关闭增量缓存和调试符号：

```sh
CARGO_TARGET_DIR=/path/to/disposable/sepia-target CARGO_INCREMENTAL=0 RUSTFLAGS='-C debuginfo=0' cargo test --manifest-path backend/Cargo.toml
```

不要把 `cargo clean` 当作发布步骤；它可能清理其他任务共享的 target。后端测试覆盖原生/跨协议 JSON 与 SSE、工具与多模态、Responses 状态、辅助端点、故障转移、配额、凭据、管理 API、模型元数据、WASM 插件运行时、应用内更新（Release 解析、SHA256 校验、暂存与交接选择）与 MCP 管理面（逐请求鉴权、授权裁剪、工具副作用与审计），使用本地可控 HTTP 上游。它们不替代使用真实供应商账户的兼容性验证。

---

## 安全说明

- 客户端密钥仍用哈希鉴权；新密钥另以网关主密钥加密保存，创建及列表 API 不返回明文。复制新密钥默认要求管理员验证器的一次性 6 位动态码；管理员可在「设置 → 安全」关闭复制时的动态码要求，但仍须管理员会话。此设置不改变登录流程。升级前的密钥继续有效，但只有哈希，不能从列表复制。请分别保护数据库与主密钥，并妥善备份验证器；不要将密钥写入前端存储、日志或提交。
- 管理员密码使用 Argon2 哈希，会话通过 HttpOnly Cookie 保存。
- 密码登录限制每分钟同一 IP/用户名最多 10 次、同一 IP 最多 30 次凭据错误；在途验证临时预留额度，成功或取消会释放。全局最多接纳 36 个登录请求，密码验证最多并行 4 个，其余排队；失败额度或接纳容量耗尽时返回 HTTP 429。
- 上游密钥使用 AES-GCM 加密；桌面条目的生产主密钥默认由操作系统 Keyring（Windows 凭据管理器 / macOS 钥匙串）保护。没有持久 Keyring 且未设置 `SEPIA_MASTER_KEY` 时（如 Linux/容器），主密钥自动生成并持久化到数据目录的 `master-key` 文件（Unix 0600），重启不丢；密钥与数据同目录，需整体保护。显式 `SEPIA_MASTER_KEY` 优先且不能轮换。数据库中的加密校验标记会在监听前拒绝更换后的主密钥。
- 网关不跟随上游重定向，避免凭据被转发到其他主机。
- WASM 插件在 wasmtime 沙箱内执行：无 WASI，出站 HTTP 仅允许 manifest 声明的 origin，敏感请求头对插件隐藏且不可写；插件 secret 与上游密钥同样加密存储。
- MCP 管理面以客户端密钥 Bearer 鉴权，读/写授权默认关闭且逐请求复核；调用审计的参数摘要对密钥类字段脱敏，并随请求保留期清理。
- 非回环部署应置于启用 TLS 的受信反向代理之后，并显式设置 `SEPIA_TRUSTED_PROXY=true`。该开关让网关信任 `X-Forwarded-For`（最左侧地址）/`X-Real-IP` 以还原真实客户端 IP，请求记录与客户端密钥 IP 白名单都据此判定；仅在网关前确有受信代理时开启，直接暴露端口时开启会允许伪造来源 IP。

## 文档与反馈

| 资源 | 链接 |
| --- | --- |
| 版本发布 | [GitHub Releases](https://github.com/lingyuins/Sepia/releases) |
| 问题与功能请求 | [GitHub Issues](https://github.com/lingyuins/Sepia/issues) |
| 容器镜像 | [GHCR](https://github.com/lingyuins/Sepia/pkgs/container/sepia) · [Docker Hub](https://hub.docker.com/r/lingyuins/sepia) |

提交问题时请附上版本、部署方式、复现步骤与脱敏日志。

数据库切换、备份、恢复与单实例约束见「部署 → 数据库后端、Redis 与数据迁移」。供应商在线监测参数位于「设置 → 网关」，最近检测趋势位于趋势页；代理池与模型目录同步分别位于「设置 → 代理」和模型广场。

## 📜 许可证

Sepia 依据 [GNU General Public License v3.0](./LICENSE) 发布。完整许可证文本保留在 `LICENSE` 文件中。

概览仪表盘移植自 [Oh-My-CPA](https://github.com/WizisCool/Oh-My-CPA)（MIT 许可），其版权与许可声明保留在 [`frontend/THIRD_PARTY_NOTICES.md`](./frontend/THIRD_PARTY_NOTICES.md)。内置隐私检测规则移植自 [AstrLink](https://github.com/Calcium-Ion/AstrLink)（Apache-2.0 许可），其许可声明同样保留在该文件中。

---

<a id="sepia-english"></a>

<div align="center">

# Sepia (English)

**A multi-provider AI gateway and operations console for individuals and small teams**

<p align="center">
  <a href="#sepia">简体中文</a> |
  <strong>English</strong>
</p>

<p align="center">
  <a href="#capabilities-en">Capabilities</a> •
  <a href="#protocols-en">Protocols</a> •
  <a href="#quick-start-en">Quick start</a> •
  <a href="#deployment-en">Deployment</a> •
  <a href="#client-usage-en">Client usage</a> •
  <a href="#development-en">Development</a>
</p>

</div>

## 📝 Project description

Sepia is a self-hosted multi-provider AI gateway. Connect upstream model services, expose consistent OpenAI, Anthropic, and Gemini interfaces to your clients, and manage routing, access control, quotas, request observability, and cost analytics in one place.

Use it to share authorized model access across a small team, switch providers without configuring every client again, or operate a private multi-model service with a web console. Upstreams include OpenAI, Anthropic, Google Gemini, and other compatible services.

The repository contains a working React 18 + TypeScript console, a Rust/Axum gateway, SQLite by default (PostgreSQL or MySQL 8 through `SEPIA_DATABASE_URL`), and protocol integration tests. It does not seed providers, demo requests, or fabricated monitoring data. A local WASM plugin runtime is implemented (wasmtime sandbox); plugins install from local `.zip` packages. There is no public plugin marketplace or plugin auto-update; the gateway itself supports in-app self-update. A built-in MCP server (Streamable HTTP) lets AI clients manage providers and routes and query token usage with Sepia-issued client keys.

> [!IMPORTANT]
> Obtain upstream API keys, accounts, and model-service permissions lawfully, and comply with upstream terms of service and the laws of your jurisdiction. When operating this project as a public generative AI service, you are responsible for any required filing, licensing, content-safety, and log-retention obligations.

---

<a id="capabilities-en"></a>

## Capabilities

| Area | What you can do |
| --- | --- |
| Providers and models | Manage OpenAI-, Anthropic-, and Gemini-compatible upstreams with multiple upstream keys, per-key model scopes, model discovery, unified multi-address channels with address failover, enablement, and groups; built-in request rewriting (static headers, regex parameter replacement, parameter defaults, system-prompt replacement) |
| Provider availability monitoring | Configure interval, timeout, consecutive failure/recovery thresholds, and HTTP status exemptions under Settings → Gateway; enabled providers are probed periodically and Trends shows the latest 24 checks. Exemptions apply only after an HTTP response is received; transport failures, timeouts, and unavailable keys remain failures. |
| Routing | Match routes by model or pattern; eleven built-in strategies (conversation-sticky, priority, weighted, round-robin, random, P2C, least-used, cost-optimized, latency, context-fit, sticky) with failover. New routes default to conversation-sticky. Global and per-route attempt budgets are 0–64, with a global default of 3 and inheritance by default. A value of 0 retries recoverable failures without a cap. Multi-key rotation, cooldowns, final upstream-model recording, and real per-candidate inference probes are supported.
| Unified protocols | Native and cross-protocol JSON/SSE conversion for text, function tools, tool calls/results, and explicit image, audio, and file mappings |
| OpenAI Responses | Function tools, multimodal input, `previous_response_id`, conversations, input-item pagination, background polling/cancellation, and stream-event replay |
| Auxiliary endpoints | Embeddings, rerank, moderations, image generation/edits, speech/transcription/translation, video generation with polling, search, and a Suno-style proxy pass bodies through verbatim to OpenAI upstreams, reusing auth, routing, quotas, and failover |
| Model Plaza | Groups models by family and shows channel availability, input, output and cache prices. Compare the merged reference with models.dev, OpenRouter and LiteLLM for each variant. Sync and newly added models use exact and normalized names to fill unset channel prices. |
| Client keys | Custom or generated; copy new keys after authenticator verification; scope keys by model/route, amount/token budgets, RPM/TPM, IP/CIDR, groups, excluded providers, and expiration; keys are editable, toggleable, and deletable; new routes auto-extend keys that already selected every route; separate opt-in MCP read/write grants |
| Request observation and costs | In-flight requests with generated character counts, time-to-first-byte and elapsed time; terminal logs retain client IP/User-Agent, cache-read/write and reasoning tokens; separate cache prices fall back to input pricing when unset; optional body capture (off by default, 1 MiB cap); retention 0 = forever, otherwise requests, attempts, bodies and per-minute quota details are pruned in batches (a quota minute folds into its day, so enforced token limits keep their all-time totals); startup cancels orphaned requests and refunds unsettled reservations |
| Overview and analytics | Arrangeable dashboard with sliding/calendar/custom windows, key filters, requested/upstream-model or client rankings, live attempt chains, token activity, key quotas and receipts; separate Insights, Trends, Ranking and MCP Audit pages |
| Outbound proxy pools | Settings → Proxy manages HTTP/HTTPS/SOCKS5/SOCKS5H nodes, subscriptions and pasted links; vmess/vless/trojan/ss run through a local sing-box sidecar; provider bindings, round-robin selection and passive health cooldowns; unavailable pools fall back to direct access, not fail-closed routing |
| Local privacy protection | Settings → Privacy switch (off by default). Chat requests are checked on the gateway for email addresses, phone numbers, mainland China mobile and ID numbers, accounts, payment cards, IP addresses, URLs, API keys/secrets and login credentials written in English or Chinese (such as `password: …` or 密码是 …, in any format from six characters), then redacted (placeholders are restored in JSON and streamed replies), blocked or warned per policy; per-category switches, an allowlist, custom regex rules and a dry run. Only text, tool arguments and tool results are inspected; signatures and encrypted continuation data pass untouched. Placeholders derive from the gateway master key, and matched values never reach request records |
| MCP server | Built-in `/mcp` Streamable HTTP endpoint with 44 management tools (23 read + 21 write). Read providers, routes, keys, model catalog, groups, plugins, settings, proxy pools, usage, analytics, series, live routing, in-flight requests, provider monitor history, channel errors, request logs, audit entries and update checks. Writes cover provider creation and editing (protocol, proxy pool, request rewriting, availability monitor, automatic model sync), route management, enablement, pricing, gateway settings, channel and model groups, model metadata sync, provider model sync, catalog tests, inference probes, model-name normalization rules and real route probes. Each request rechecks client-key grants, which default off. Audit retention follows request retention. |
| AI-assisted management | Optional OpenAI-compatible AI service pool (off by default); family-atomic batched route proposals reviewed and applied through the normal route API; model-name normalization rule editor with an offline AI workflow |
| Plugin system | Local `.zip` install with manifest-validated permissions, SHA256 recording, and semver downgrade rejection; wasmtime sandboxed execution (fuel/epoch timeouts, memory caps, no WASI); relay/route/response rewrite, observation, plugin-backed provider, and RPC hooks plus kv/secret/http/log host capabilities; console enable/disable, config editing, sandboxed iframe plugin UI, and uninstall |
| Operations console | Administrator bootstrap/login, multi-user roles (admin/editor/viewer), passkeys and key login (sign in with the client key used for inference to see only that key's usage and limits), provider/route/key/plugin management, Model Plaza, request logs, token/cost analytics, and runtime settings, with Chinese, English, Japanese; two themes, Sepia and Octopus, each in dark, light or follow-browser mode; request logs show the thinking level the client asked for beside the model and list it on the request details page; Settings → Appearance selects the request-log style (choosing a theme selects that theme's style, a Sepia table or Octopus detail cards, which can then be changed on its own) and the navigation style (Sepia grouped sidebar or Octopus floating navigation: bottom icons on narrow screens, a text rail on wide screens), preserving hidden destinations and ordering. Settings contains nine tabs, including database management. |
| In-app updates | The System page checks GitHub Releases, downloads the platform archive in the background with live progress, verifies its SHA256, stages it in the data directory, and restarts into the new version; container updates persist in the data volume, and stale staging is cleaned once the image ships a newer version |
| Security and persistence | SQLite configuration and observability, encrypted upstream keys and plugin secrets, HttpOnly administrator sessions, and no credential forwarding through upstream redirects |

Client keys, providers and smart routes list enabled rows first and disabled rows last. When creating or editing a route, only enabled providers can be added as candidates; existing candidates from disabled providers stay in the saved configuration. The provider list offers a confirmed permanent removal: it deletes the provider, upstream credentials, model catalog and async task bindings, removes its route candidates, and deletes only routes left empty by that removal. Requests, attempts and captured bodies are retained. Use the enable/disable switch for a temporary pause; permanent removal cannot be undone.

Select **OpenAI Compatible** in the provider form, then choose Match client, Chat first, Responses first, Chat Completions only, or Responses only. The first three policies can fall back to the other endpoint on the same provider. Existing `openai` and `openai-responses` channels map to Match client and Responses first, respectively.

Multiple candidate outputs, a public plugin marketplace/plugin auto-update, and generic conversion of arbitrary provider-specific built-in tools are not supported. Plugin strategy hooks still reorder or exclude candidates before the built-in ordering. In-app self-update of the gateway itself is supported (see "In-app updates").

<a id="protocols-en"></a>

### Protocols and endpoints

| Interface | Common endpoints |
| --- | --- |
| OpenAI Chat / Responses | `POST /v1/chat/completions`, `POST /v1/responses` (plus background-response retrieval, input-item listing, and cancellation) |
| Anthropic Messages | `POST /v1/messages` (requires `anthropic-version: 2023-06-01`) |
| Gemini | `POST /v1/models/{model}:generateContent`, `:streamGenerateContent` (both `/v1` and `/v1beta`) |
| Model list | `GET /v1/models` (format selected by credential: Bearer → OpenAI, `x-api-key` → Anthropic, `x-goog-api-key` → Gemini) |
| Images / audio | `POST /v1/images/generations`, `/v1/images/edits`, `/v1/audio/speech`, `/v1/audio/transcriptions`, `/v1/audio/translations` |
| Embeddings / rerank / moderation | `POST /v1/embeddings`, `/v1/rerank`, `/v1/moderations` |
| Video / search / Suno | `POST /v1/videos`, `/v1/video/generations` with `GET` polling; `POST /v1/search` (plus `alpha/search`, `tools/search`, `tools/fetch` aliases); `/suno/submit/:action`, `/suno/fetch` |
| MCP management | `POST /mcp` (Streamable HTTP; `GET` resumes the event stream, `DELETE` ends the session); Bearer client key plus a separate MCP grant; not an inference endpoint |

Available features depend on the upstream provider, model, and conversion path; protocol-specific tools and fields may not map exactly. This README describes the current source tree; check the release notes for the version you deploy.

---

<a id="quick-start-en"></a>

## Quick start

### Try locally with Docker

Images support `linux/amd64` and `linux/arm64` and are published to both GHCR and Docker Hub. Using the repository's `compose.yaml`, generate the master key once and store it in a permission-restricted `.env` excluded from Git:

```sh
umask 077
printf 'SEPIA_MASTER_KEY=%s\n' "$(openssl rand -base64 32)" > .env
docker compose --env-file .env up -d
curl http://127.0.0.1:5000/api/v1/auth/status
```

Open [http://127.0.0.1:5000](http://127.0.0.1:5000), use the bootstrap token shown on the page to choose an administrator password of at least 8 characters, and sign in. The `sepia-data` named volume persists the database and initialization state across container replacements.

You can also pull the image directly (version examples: `ghcr.io/lingyuins/sepia:v0.3.12`, `lingyuins/sepia:0.3.12`):

```sh
docker pull ghcr.io/lingyuins/sepia:latest
docker pull lingyuins/sepia:latest
```

### Make your first request

1. Add a provider in the console: enter the upstream endpoint and API key, use "Fetch models" to detect every key's catalog and check the models to add, then save; saved providers also offer an "Inference test" that probes real inference independently of catalog discovery. The endpoint accepts the raw host (`https://api.example.com`) or the versioned base (`https://api.example.com/v1`) — the gateway completes each protocol's path automatically (Gemini also accepts `…/v1beta`).
2. Create a route: select ordered candidate models and enable it; the route test verifies each candidate with a real probe.
3. Create a client key authorized for that route or its models, with optional budgets and rate limits. Leave the secret blank to generate one, or enter a custom value. Copying a new key requires an administrator authenticator's six-digit code by default. An administrator can disable this copy-time check in Settings → Security; an administrator session is still required, and login/key creation behavior is unchanged.
4. Point your client's base URL at `http://127.0.0.1:5000/v1` and use the **Sepia-issued client key** (not the upstream key).

Set `SEPIA_CLIENT_KEY` in your shell, then list the models accessible to it:

```sh
curl --fail-with-body http://127.0.0.1:5000/v1/models \
  -H "Authorization: Bearer ${SEPIA_CLIENT_KEY}"
```

Then make a chat call, replacing `your-route` with an enabled route or model:

```sh
curl --fail-with-body http://127.0.0.1:5000/v1/chat/completions \
  -H "Authorization: Bearer ${SEPIA_CLIENT_KEY}" \
  -H "Content-Type: application/json" \
  -d '{"model":"your-route","messages":[{"role":"user","content":"Hello"}]}'
```

---

<a id="deployment-en"></a>

## Deployment

### Desktop release packages

GitHub Releases provide `.tar.gz` archives and `.sha256` checksums for Windows x64, Linux x64, and Linux ARM64 (macOS packages are paused for now). Download, verify, and extract the matching archive, then run from its package root. Database migrations are embedded in the binary; separate SQL files are not required:

```sh
# Linux / macOS
./bin/sepia-gateway

# Windows (PowerShell)
.\bin\sepia-gateway.exe
```

Each package contains `README.md`, `LICENSE`, `bin/sepia-gateway[.exe]`, and `frontend/dist/`. It can be launched from any working directory. Runtime data uses the user data directory by default, or `SEPIA_DATA_DIR` when set. Desktop packages use the OS keyring by default; an explicit `SEPIA_MASTER_KEY` takes precedence. macOS archives are unsigned and not notarized, so Gatekeeper may prompt on first launch; use macOS Privacy & Security settings to decide whether to allow it.

### Docker storage and security

Compose binds the port only to the local loopback address and requires `SEPIA_MASTER_KEY` in `.env` (key kept separate from data, recommended). Plain `docker run` may omit it: containers have no persistent OS keyring, so the gateway generates a master key and persists it to the `master-key` file inside the data volume (mode 0600), reusing it across restarts. The key then lives beside the encrypted data — protect and back up the whole `sepia-data` volume. An explicit `SEPIA_MASTER_KEY` keeps key and data separate (more secure) but must be backed up with the volume and cannot be rotated: losing or changing the key makes existing upstream credentials undecryptable. Existing desktop data and OS-keyring keys are not imported automatically.

For remote or LAN deployment, use an HTTPS reverse proxy, set `SEPIA_TRUSTED_PROXY=true`, and remove `SEPIA_HTTP_LOOPBACK_COOKIE` from the container environment so administrator cookies remain `Secure`. Do not expose an unencrypted gateway port directly to untrusted networks. Images contain no master key, administrator password, bootstrap token, or provider credentials.

With `SEPIA_TRUSTED_PROXY=true` the gateway resolves the real client IP from `X-Forwarded-For` (leftmost valid address, falling back to `X-Real-IP`); the recorded `client_ip` and client-key IP whitelists both use it. When disabled these headers are ignored and the TCP peer stands. Enable it only when a trusted proxy really fronts the gateway — on a directly exposed port it lets clients spoof their source address. Docker's own `-p` publishing adds no forwarding headers, so the recorded IP stays the bridge gateway address; run nginx/Caddy (or another proxy that sets `X-Forwarded-For`) in front of the container to see real addresses. **The proxy must overwrite (not append) the forwarding header**: the gateway reads the leftmost address, so a proxy that keeps a client-supplied `X-Forwarded-For` on the left (e.g. nginx's default `$proxy_add_x_forwarded_for` append semantics) lets clients spoof their source IP and bypass key IP whitelists. Use `proxy_set_header X-Forwarded-For $remote_addr;` in nginx (Caddy's `reverse_proxy` overwrites by default).

### Outbound proxy pools and tunnel nodes

Enable pools in Settings → Proxy, create a pool, add plain proxy nodes, subscriptions or pasted share links, then bind the pool in the provider editor. Subscriptions support raw URI, V2Ray, Clash and SIP008 formats. Unsupported protocols/transports are skipped and counted; failed or unusable feeds preserve existing nodes.

vmess/vless/trojan/ss nodes use a local sing-box child process with loopback SOCKS5H inlets, resolving destination hostnames at the tunnel exit. The first enabled tunnel downloads and verifies the official binary, or you can set a local executable through `sing_box_path` on the same page. The status card shows state, ready nodes, version and path. Node credentials are encrypted; temporary plaintext startup configuration is removed once the inlets are ready.

Pools cover bound-provider inference, discovery and probes, plus default-pool plugin host HTTP and in-app updates. Metadata sync and the AI service pool stay direct. A disabled master switch, missing binding, disabled pool or lack of healthy nodes falls back to direct access. **Enforce an outbound network policy separately if direct access must be forbidden.**

### Environment variables

| Variable | Purpose |
| --- | --- |
| `SEPIA_DATA_DIR` | Directory for the default SQLite database, bootstrap token, master-key file, staged updates, and sing-box resources |
| `SEPIA_DATABASE_URL` | Optional database URL: `sqlite://…`, `postgres://…` / `postgresql://…`, or `mysql://…` (MySQL 8); unset uses `SEPIA_DATA_DIR/sepia.db`; an unparseable URL, unsupported scheme, or failed connection aborts startup without falling back to SQLite |
| `SEPIA_REDIS_URL` | Optional `redis://` connection used only for best-effort cross-instance console hints; unreachable Redis logs and continues, and is not durable storage or part of startup, inference, quotas, or settlement |
| `SEPIA_LISTEN` | Listen address; defaults to `127.0.0.1:5000` |
| `SEPIA_MAX_BODY_MIB` | HTTP request-body cap in MiB; defaults to 32, clamped to 1–512; configure reverse-proxy limits separately |
| `SEPIA_BOOTSTRAP_TOKEN` | Explicit one-time bootstrap token for automation |
| `SEPIA_MASTER_KEY` | Base64-encoded 32-byte production master key; takes precedence over the OS keyring and the data-directory key file and cannot be rotated; optional in containers (auto-generated and persisted to `master-key` in the data directory when unset) |
| `SEPIA_FRONTEND_DIR` | Optional absolute path to the built console; set in the container image |
| `SEPIA_HTTP_LOOPBACK_COOKIE=true` | Omits `Secure` for local/trusted-LAN HTTP container mappings on any `0.0.0.0` port; must be removed for remote deployments |
| `SEPIA_TRUSTED_PROXY=true` | Required for non-loopback listening; TLS terminates at a trusted proxy, whose `X-Forwarded-For` / `X-Real-IP` supply the client IP |
| `SEPIA_DEV_INSECURE_KEYSTORE=1` | Debug builds only; uses a file test key and must never protect production secrets |
| `SEPIA_GATEWAY_URL` | Vite development proxy target, not a cross-origin browser management API setting |
| `SEPIA_METADATA_SOURCE` | Model Plaza primary metadata source; defaults to `https://models.dev/api.json` (the models.dev catalog); an OpenAI-style `{data: […]}` model-list URL is also accepted |
| `SEPIA_FINGERPRINT_SOURCE` | Model-fingerprint reference-bank source: one mirror base URL ending in `/`, or a local directory holding `unified_bank.json` and `shared_detector.bin` (offline/intranet gateways); defaults to `https://lm.ikale.io/data/` then JSDMirror. The download cache lives at `SEPIA_DATA_DIR/fingerprint/data.bin` and survives container restarts; downloads honor the standard `HTTPS_PROXY`/`HTTP_PROXY`/`ALL_PROXY` environment variables (not the gateway proxy pool), and the first successful load fixes the source until restart |
| `SEPIA_OPENROUTER_SOURCE` | OpenRouter live metadata overlay (OpenAI-style model list); defaults to `https://openrouter.ai/api/v1/models`; set to an empty string to disable |
| `SEPIA_LITELLM_SOURCE` | LiteLLM price-calibration table; defaults to `https://raw.githubusercontent.com/BerriAI/litellm/main/model_prices_and_context_window.json`; fills only prices/contexts missing from other sources and never overwrites them (unprefixed vendor-official keys win over azure/-style prefixed duplicates); set to an empty string to disable |
| `SEPIA_UPDATE_SOURCE` | In-app update release-check source (GitHub `releases/latest` API URL); defaults to `https://api.github.com/repos/lingyuins/Sepia/releases/latest` |
| `SEPIA_GITHUB_TOKEN` | Optional GitHub token to raise the update-check API rate limit; only used to read release information |

### Database backends, Redis, and data migration

SQLite is the default: the database lives at `<SEPIA_DATA_DIR>/sepia.db` and needs no server. Set `SEPIA_DATABASE_URL` to use an external database; the URL scheme selects the driver, while `SEPIA_DATA_DIR` still holds the master key, staged updates, sing-box, and other non-database resources:

| Backend | URL example | Notes |
| --- | --- | --- |
| SQLite (default) | `sqlite:///var/lib/sepia/sepia.db?mode=rwc` | Absolute paths use three slashes; `mode=rwc` creates a missing file; leaving the variable unset uses the data-directory file |
| PostgreSQL | `postgres://sepia:<database secret>@db.example.com:5432/sepia` | `postgresql://` is also accepted |
| MySQL 8 | `mysql://sepia:<database secret>@db.example.com:3306/sepia` | Configure the connection string for MySQL 8 |

- The gateway runs the embedded versioned migrations on first startup; the database account needs permission to create tables and indexes and to read and write data in that database. An offline import target must contain no application rows.
- Percent-encode the username and database secret in the URL: `@` as `%40`, `:` as `%3A`, `/` as `%2F`, `?` as `%3F`, `#` as `%23`, and `%` as `%25`. Keep the complete URL in a mode-`0600` environment file that is excluded from Git; never put it in shell history or command-line arguments. Container deployments should inject it from a file or secret store rather than committing `.env`.
- Add TLS settings using the driver's and database's own URL syntax (for example PostgreSQL `sslmode`). Production deployments should require TLS and restrict database access to the gateway.
- The database **fails closed**. At startup, an unparseable URL, unsupported scheme, or failed connection exits before the gateway listens; there is no SQLite fallback and no in-memory or temporary-file substitute. If the database fails at runtime, authentication, request admission, quota reservation, and settlement return errors instead of proceeding without persistence.

**Exactly one active gateway per database.** Startup connects and migrates the database, verifies the master-key marker, takes a database-level advisory lock, and only then recovers orphaned requests. The lock ensures a single active instance per SQL database. Do not run multiple gateway replicas against one database for horizontal scaling or load balancing: quota reservations, in-flight requests, SSE, login throttling, routing statistics, and the tunnel supervisor live in one process, and a second instance would corrupt request accounting and operate on stale snapshots. A SQLite database file must likewise be used by only one gateway process.

**Redis is an optional best-effort notification channel, never a database.** Setting `SEPIA_REDIS_URL=redis://127.0.0.1:6379/0` forwards console change hints to other instances over Pub/Sub. This does not change the one-active-gateway-per-database rule and is not cluster or horizontal-scaling support. It stores no credentials, quotas, configuration, inference data, or request records, and cannot serve as a backup. Pub/Sub is at most once, so notifications during an outage are lost; subscribers re-read the SQL database and re-align configuration snapshots every 30 seconds. An unreachable or invalid Redis URL is logged (without printing the URL, which may contain the database secret) and the gateway continues in local-only mode. Redis never affects startup, inference, quotas, or settlement, and request paths never wait on it. A single-gateway deployment does not need Redis.

**Offline migration is supported only from SQLite to PostgreSQL.** Online migration is not supported, and PostgreSQL or MySQL cannot be migrated back to SQLite. The only supported switch is a stop-the-world import:

1. Stop the old gateway (Docker or systemd) and confirm no process is writing the database.
2. Back up the source. After stopping, copy `sepia.db`, `sepia.db-wal`, and `sepia.db-shm`, or run `sqlite3 /path/sepia.db ".backup '/backup/sepia.db'"`. Copying only the main file loses committed pages still in the WAL.
3. Prepare an **empty** PostgreSQL database, set the target `SEPIA_DATABASE_URL`, and grant schema and data permissions.
4. Keep the master key exactly the same: reuse the same `SEPIA_MASTER_KEY`, or the `master-key` file in the same data directory. Changing the key makes imported encrypted credentials and plugin secrets undecryptable.
5. Run the migration command; the target PostgreSQL database comes from `SEPIA_DATABASE_URL`:

   ```sh
   SEPIA_DATA_DIR=/path/to/old-data \
   SEPIA_DATABASE_URL='postgres://…' \
   sepia-gateway migrate-database --source /path/sepia.db
   ```

   Without `SEPIA_MASTER_KEY`, the command reads the existing `SEPIA_DATA_DIR/master-key` or the current user's original OS-keyring entry. A missing key is rejected, never replaced.
6. The command verifies the original master key, validates the source `integrity_check`, foreign keys, and schema, requires an empty destination, copies every table and advances identity sequences inside one PostgreSQL transaction, and prints each table's row count. Compare that report with the source database table by table (at least `requests`, `attempts`, `request_bodies`, quota tables, and provider tables); do not cut over if they differ.
7. Start the new gateway with the same master key and verify console sign-in, decryptable provider keys, editable configuration, real inference, and request logging into the new database.
8. Rollback is safe only before cutover. If the new PostgreSQL database has received no traffic or configuration writes, stop the new gateway and switch back to the old SQLite file. Once the new database has accepted requests or configuration changes, the old SQLite file is no longer complete; switching back loses those writes. Reconcile or export the new data first — there is no automatic reverse migration.

**Backups and restores.** A recoverable backup has three parts: a SQL dump or consistent database backup (SQLite `.backup`, `pg_dump`, or `mysqldump`), the original master key (`SEPIA_MASTER_KEY` or the data-directory `master-key`, kept as a pair and never rotated), and non-database resources in the data directory (bootstrap token, staged updates, sing-box, and similar). Providers, routes, keys, and plugin data live in the database. Dumps retain ciphertext only; without the original master key they cannot be restored. Before restoring an older binary, check its migration version: a database migrated by a newer version may not start on or be readable by the older binary. Use the release matching the backup, or test the restore against a database copy first.

**Built-in encrypted backups (Settings → Database).** Administrator-only, and available for SQLite, PostgreSQL and MySQL alike: the archive holds a portable database snapshot, so a backup taken on any of them restores into any other. Set a recovery phrase first: the gateway never stores it, every backup is chunk-by-chunk authenticated and encrypted with a key derived from it, and the archive carries both the database snapshot and the master key, so the phrase alone is enough to decrypt a complete, recoverable copy. Back up immediately or daily (gateway local time; a missed time runs once later that day), optionally excluding request bodies, with daily/weekly/monthly retention and a total size cap that always keeps the newest two. An S3-compatible destination can be configured so that every new backup is also uploaded as a SigV4-signed copy (credentials are encrypted on the gateway; leave Secret Key blank when saving to keep the stored one). Verify archive checks integrity and authentication; Restore check additionally decrypts the snapshot, runs `integrity_check` and confirms the embedded master key matches the database marker. Restoring happens in the console: open a listed backup and restore it, or choose Import backup to upload a `.sepia` file exported by another gateway (uploaded in chunks, up to 64 GB). The gateway drains in-flight requests, writes the backup into the active database in one transaction — a failure leaves the previous data untouched — restarts, and you sign in with the administrator account stored in the backup. A brand-new gateway needs no administrator first: on the setup page choose Restore from a backup instead and enter the bootstrap token together with the backup's recovery phrase. The recovery phrase, schedule and remote-copy settings travel inside the archive. A deployment that pins its master key with `SEPIA_MASTER_KEY` can only restore backups made with that same key; an archive whose phrase is lost cannot be decrypted, and replacing the phrase only affects backups created afterwards.

**Deployment examples.** The root `compose.yaml` is the default SQLite single-container deployment and starts no external services. Use the standalone examples as needed:

| File | Purpose |
| --- | --- |
| `deploy/compose.postgres.yaml` | Gateway plus PostgreSQL; the database publishes no host port and is reachable only on the Compose network |
| `deploy/compose.mysql.yaml` | Gateway plus MySQL 8; likewise exposes no database port |
| `deploy/compose.redis.yaml` | Overlay for any Compose example; adds an internal Redis with no published 6379 and no gateway startup dependency |
| `deploy/sepia.service`, `deploy/sepia.env.example` | systemd example with least privilege, a dedicated user, and a `0600` environment file |

The Compose examples read `SEPIA_MASTER_KEY`, `SEPIA_DB_PASSWORD` (MySQL also needs `SEPIA_DB_ROOT_PASSWORD`), and a complete `SEPIA_DATABASE_URL` (with the database secret percent-encoded) from `.env`. For example:

```sh
docker compose --env-file .env -f deploy/compose.postgres.yaml up -d
docker compose --env-file .env -f deploy/compose.mysql.yaml up -d
docker compose --env-file .env -f deploy/compose.postgres.yaml -f deploy/compose.redis.yaml up -d
```

The systemd example runs as user `sepia` with data in `/var/lib/sepia`, listens on `127.0.0.1:5000`, and supports local or remote database and Redis servers. Keep the environment file at `0600` and never commit real secrets. For a first install, set `PACKAGE_DIR` to the extracted Linux release directory containing both `bin` and `frontend`. Run these commands from the source checkout. On manual upgrades replace both the binary and console files, preserve the environment file and check that `SEPIA_FRONTEND_DIR` points to `/usr/local/share/sepia`.

```sh
sudo install -m 0755 "${PACKAGE_DIR:?}/bin/sepia-gateway" /usr/local/bin/sepia-gateway
sudo install -d -m 0755 /usr/local/share/sepia
sudo cp -R "$PACKAGE_DIR/frontend/dist/." /usr/local/share/sepia/
sudo chmod -R a+rX /usr/local/share/sepia
sudo useradd --system --home /var/lib/sepia --shell /usr/sbin/nologin sepia
sudo install -m 0644 deploy/sepia.service /etc/systemd/system/sepia.service
sudo install -d -m 0750 /etc/sepia
sudo install -m 0600 deploy/sepia.env.example /etc/sepia/sepia.env
sudo systemctl daemon-reload
sudo systemctl enable --now sepia
```

The `postgres:16-alpine` and `mysql:8.0` image tags are configuration starting points only. Real-service tests require `SEPIA_TEST_POSTGRES_URL`, `SEPIA_TEST_MYSQL_URL`, and `SEPIA_TEST_REDIS_URL`; missing settings print explicit skip notices, not evidence of service verification. Rehearse backup/restore and real inference in the target environment before switching.

### Production from source

Build the console, then start the gateway from the repository root:

```sh
npm run build --prefix frontend
cargo run --release --manifest-path backend/Cargo.toml
```

The gateway serves `frontend/dist/`, keeping the console, management API, and inference API same-origin. Never enable the debug file keystore in production.

The console is a PWA: when served over HTTPS (or localhost), browsers offer "Install Sepia" as a standalone app window. The service worker caches only the static app shell for offline launch; `/api` and inference endpoints always reach the gateway directly, so data and sessions are never cached. Offline, the UI opens but gateway features require the gateway to be reachable.

### In-app updates

The console's System page shows the running gateway version, checks the latest GitHub Release, and applies updates in one click: the gateway starts the download at once and finishes it in the background while the page shows its progress, so the page can be left and picked up again later. The gateway verifies the published `.sha256`, stages the new binary and frontend under the data directory (`<data dir>/updates/<version>/`), then restarts into the new version. The page reloads once the gateway is back; a failed or timed-out restart shows the reason instead of blindly reloading.

- Only semver-newer releases are accepted; a failed download, checksum, or extraction never touches the existing installation, the reason is shown on the page, and the update can be retried at once.
- A dropped connection or 30 seconds without data makes the gateway download the archive again, up to 3 attempts in total.
- Works inside Docker: the image binary is read-only, but updates stage into the `/data` volume. On startup the entrypoint binary hands off to the staged version, so updates survive container restarts. Rebuilding or upgrading to an image that already ships a newer version cleans the stale staging automatically.
- Updating requires an administrator session. Checks and downloads use GitHub by default; point `SEPIA_UPDATE_SOURCE` at a mirror and set `SEPIA_GITHUB_TOKEN` to raise rate limits.

---

<a id="client-usage-en"></a>

## Client usage

Point clients at Sepia instead of the upstream provider and use a client key created in the console.

Outbound upstream requests carry a default `User-Agent: Sepia/<version>` (e.g. `Sepia/0.3.12`). An outbound User-Agent set by rewrite rules or plugins takes precedence; the client's original User-Agent is recorded separately in request logs.

### OpenAI Chat Completions

```sh
curl http://127.0.0.1:5000/v1/chat/completions \
  -H "Authorization: Bearer $SEPIA_CLIENT_KEY" \
  -H "Content-Type: application/json" \
  -d '{"model":"your-route","messages":[{"role":"user","content":"Hello"}]}'
```

### OpenAI Responses

```sh
curl http://127.0.0.1:5000/v1/responses \
  -H "Authorization: Bearer $SEPIA_CLIENT_KEY" \
  -H "Content-Type: application/json" \
  -d '{"model":"your-route","input":"Hello"}'
```

A non-background `store:false` response cannot be retrieved later. Background responses retain the state required for polling. Response JSON does not include the SDK convenience property `output_text`.

Only completed responses can be used as `previous_response_id`. On restart Sepia marks interrupted work as `failed` without resubmitting it. When paging through `input_items`, pass the previous page’s `last_id` unchanged as `after`, including for inputs with missing or repeated IDs.

Native Responses upstreams receive historical `type: "reasoning"` items in their original order. Sepia maps DeepSeek's plaintext reasoning between Chat `reasoning_content` and Responses `reasoning_text` in JSON, streaming deltas, and tool-call history. Summaries and `encrypted_content` are specific to Responses. See [DeepSeek Thinking Mode](https://api-docs.deepseek.com/guides/thinking_mode/) and [Responses API](https://api-docs.deepseek.com/guides/responses_api/).

For an upstream that supports OpenAI persistent reasoning, set the channel to **Responses only**. Send `reasoning.experimental.persistent.deadline: "24h"` and `tools: [{"type":"clock"}]` to `/v1/responses` with `reasoning.effort` omitted. For long tasks, set `background: true`, keep `store: true`, and use Sepia's response ID to retrieve or cancel the task. Persistent reasoning uses non-streaming creation, and the running Sepia instance manages background polling. See the [OpenAI persistent reasoning guide](https://developers.openai.com/api/docs/guides/persistent-reasoning).

### Anthropic Messages

```sh
curl http://127.0.0.1:5000/v1/messages \
  -H "x-api-key: $SEPIA_CLIENT_KEY" \
  -H "anthropic-version: 2023-06-01" \
  -H "Content-Type: application/json" \
  -d '{"model":"your-route","max_tokens":128,"messages":[{"role":"user","content":"Hello"}]}'
```

`GET /v1/models` with `x-api-key` may omit the version header. `POST /v1/messages` requires `2023-06-01`.

Anthropic `thinking` and `redacted_thinking` blocks are preserved verbatim in Anthropic request history and JSON responses. Streaming thinking/signature deltas are reassembled into the native block at block end. OpenAI, Responses, and Gemini conversions omit these Anthropic-only blocks instead of exposing reasoning text or signatures as ordinary content.

### Gemini

```sh
curl "http://127.0.0.1:5000/v1/models/your-route:generateContent" \
  -H "x-goog-api-key: $SEPIA_CLIENT_KEY" \
  -H "Content-Type: application/json" \
  -d '{"contents":[{"role":"user","parts":[{"text":"Hello"}]}]}'
```

`/v1beta` and `:streamGenerateContent` are also supported. The shared model-list endpoint selects its format from credentials: `x-goog-api-key` returns Gemini, Bearer returns OpenAI, and `x-api-key` returns Anthropic.

### Auxiliary endpoints (OpenAI-compatible passthrough)

These endpoints forward request bodies verbatim to OpenAI/OpenAI Responses upstreams (Anthropic/Gemini providers are skipped), reusing client-key auth, model scopes, route matching, quotas, and failover. Terminal upstream errors are returned with the upstream status and body; binary responses keep their upstream Content-Type:

- `POST /v1/embeddings`, `/v1/rerank`, `/v1/moderations`
- `POST /v1/images/generations`, `/v1/images/edits` (multipart)
- `POST /v1/audio/speech`, `/v1/audio/transcriptions`, `/v1/audio/translations` (the latter two multipart)
- `POST /v1/videos`, `/v1/video/generations`; polling via `GET /v1/videos/:task_id`, `GET /v1/video/generations/:task_id`
- `POST /v1/search` plus aliases `/v1/alpha/search`, `/v1/tools/search`, `/v1/tools/fetch`
- Suno-style proxy: `POST /suno/submit/:action`, `POST /suno/fetch`, `GET /suno/fetch/:task_id`

```sh
curl http://127.0.0.1:5000/v1/embeddings \
  -H "Authorization: Bearer $SEPIA_CLIENT_KEY" \
  -H "Content-Type: application/json" \
  -d '{"model":"your-embedding-model","input":"Hello"}'
```

Async submissions return gateway-global task IDs. Use them for video polls and Suno fetches, including batches; the gateway maps them to upstream IDs and pins the submitting provider, key and endpoint snapshot even after address edits. Tasks are scoped to the submitting client key; Suno batches require one submitting channel, and media clip IDs stay unchanged. Pre-upgrade task IDs remain pollable. If binding persistence fails after the upstream creates a task, the submission returns an error and retrying may duplicate that external action.

### MCP server (AI clients managing the gateway)

The gateway embeds an MCP (Model Context Protocol) server at `{gateway origin}/mcp` (Streamable HTTP). AI clients manage providers and routes and query token usage with a Sepia-issued client key:

```json
{
  "mcpServers": {
    "sepia": {
      "url": "http://127.0.0.1:5000/mcp",
      "headers": { "Authorization": "Bearer YOUR_CLIENT_KEY" }
    }
  }
}
```

- Grants are separate from inference: enable "Allow MCP server access" (read) and "Allow MCP configuration changes" (write, requires read) in the key editor; both default off. An inference `*` model scope never grants MCP access implicitly. Settings → Security has an admin-only master switch (on by default; the endpoint answers 404 when off).
- The 19 read tools are `list_providers`, `list_routes`, `get_usage`, `get_analytics`, `get_usage_series`, `get_live_usage`, `get_live_routing`, `get_key_usage`, `list_client_keys`, `get_model_catalog`, `list_requests`, `list_channel_errors`, `get_request_attempts`, `get_request_bodies`, `list_groups`, `list_plugins`, `get_settings`, `list_proxy_pools` and `list_audit`. Window-scoped tools accept sliding or calendar periods plus `custom` bounds and an optional `key_id` filter.
- The 10 write tools are `create_provider`, `update_provider`, `create_route`, `update_route`, `delete_route`, `set_provider_enabled`, `set_route_enabled`, `set_model_price`, `set_normalize_rules` and `test_route`. `set_normalize_rules` replaces the model-name normalization rules (router prefixes, functional suffixes and explicit mappings) and validates the whole set against the console's contract before any write. It rejects protected tokens, context sizes, invalid regex, unstable mappings and conflicts. Rust regexes exclude lookaround and backreferences. Read-only keys never see write tools in `tools/list`. Unauthorized calls return tool-level errors without ending the session. Tools do not provide upstream keys, client-key plaintexts, plugin secrets or full subscription URLs.
- Every HTTP request re-authenticates: disabling the key, revoking its MCP grant, or flipping the master switch takes effect immediately — existing sessions never extend authorization.
- Read access covers the entire gateway, including other keys' names, IPs, audit summaries and saved conversations. Grant access only to trusted keys.
- `list_client_keys` shows full policy only for the calling key. Other keys expose only ID, name and enabled state. `list_proxy_pools` returns pool metadata and aggregate tunnel status. In `list_plugins`, `config` is always `{}` (`config_redacted: true`); use `config_present` to check for a non-empty stored configuration.
- `get_settings` omits console-only settings, the privacy allowlist and custom detection rules. Provider and route lists name hidden non-empty defaults and replacement lists in `rewrite_redacted` and return `null` for those fields. Omit lists you wish to keep when updating; `[]` clears them.
- Every call is audited and pruned with request history. Summaries mask secret-like fields, the privacy allowlist, custom detection rules, rewrite header values, parameter defaults and replacement rules. Older audit rows are masked on read, not rewritten in storage.
- Providers created over MCP carry no upstream keys — add keys in the console before inference; unified multi-address editing stays console-only.
- The MCP write grant allows `set_settings` to change gateway-wide privacy protection, the key sign-in failure limit, retry and timeout budgets, body logging and retention, provider monitor defaults, the AI pool and proxy pool master switches, the workspace name and the gateway address. The MCP server switch, key-copy TOTP requirement and sidecar executable path are console-only. Use `set_normalize_rules` for model-name normalization rules.
- If a write tool reports that configuration was saved but runtime snapshot refresh failed, the database change is committed while inference may still use the old configuration. Do not blindly retry creates; resolve the database read failure, then refresh the runtime configuration or restart the gateway.

#### Troubleshoot channel errors with MCP

1. Call `list_channel_errors` with `{"provider":"channel name","http_status":429,"limit":10}` to find the last 10 matching attempts. Combine any of `provider` (current name), `provider_id`, `model` (upstream model) and `http_status`. Use `{}` for recent errors across all channels. Pages default to 20 attempts and accept 1–100. Pass `next_before_id` as `before_id` with the same filters until the cursor is `null`.
2. Compare the attempt `status` with `request_status`. A `retry` may belong to a successful request. Non-HTTP errors such as timeouts have a null `http_status`. The search covers retained errors still linked to a channel, newest attempt ID first, including errors outside the latest 200 requests shown by `list_requests`.
3. Call `get_request_attempts` with the returned `request_id` for the ordered attempt chain. Pass `{"request_id":"request ID","include_full_log":true}` to add the `request` summary and saved `bodies`. Missing bodies return `null` alongside the chain. This option leaves logging settings unchanged and cannot recover unrecorded content. Existing `log_bodies`, retention and 1 MiB per-body limits apply. Error messages come from saved diagnostics and may be redacted or truncated.

---

### Plugin examples and development entry point

The reference plugin lives in the separate [Sepia-plugin-examples](https://github.com/lingyuins/Sepia-plugin-examples) repository, not a submodule of this checkout. From the Sepia root:

```sh
git clone https://github.com/lingyuins/Sepia-plugin-examples.git plugin-examples
cd plugin-examples
rustup target add wasm32-unknown-unknown
cargo build --locked --target wasm32-unknown-unknown --release
node package.mjs
```

If `plugin-examples/` already exists, enter it instead of cloning again. Install the resulting `sepia-examples.zip` as an administrator on the Plugins page. Its Chinese and English READMEs cover ten events, configuration flags, RPC and host-capability boundaries. `provider.models` / `provider.fetch` deliberately return synthetic demonstration data, not a real model service. The SDK lives at `backend/plugin-sdk/`; the example pins a Git revision, and local SDK overrides are development-only files that must not be committed.

<a id="development-en"></a>

## Development and verification

### Stack and requirements

| Component | Implementation |
| --- | --- |
| Console | React 18, TypeScript, Vite, Recharts, Headless UI, Lucide |
| Gateway | Rust stable, Axum, Tokio, Reqwest, wasmtime |
| Data | SQLite (default), PostgreSQL, MySQL 8, SQLx, versioned migrations |
| Security | AES-GCM, Argon2, SHA-256, OS keyring, HttpOnly cookies, WASM sandbox |

- Node.js 22.18+ (Node.js 24 recommended) and npm
- Rust stable and Cargo
- Windows builds: Visual Studio C++ Build Tools and an MSVC Developer Command Prompt
- Production: an operating-system keyring (Windows/macOS), an explicit `SEPIA_MASTER_KEY`, or the auto-generated `master-key` file in the data directory (platforms without a persistent keyring, e.g. Linux/containers)

### Windows development launcher

From the repository root:

```bat
start.cmd
```

The script installs frontend dependencies if missing, then opens separate gateway and frontend terminals:

- Console: http://localhost:5173
- Gateway: http://127.0.0.1:5000

On first startup, the gateway terminal prints a one-time bootstrap token. Open the console and complete administrator initialization; once initialized, subsequent visits use administrator login. Close both service terminals to stop development.

### Manual development

Run from the repository root in separate terminals:

```sh
npm ci --prefix frontend
npm run dev --prefix frontend
cargo run --manifest-path backend/Cargo.toml
```

Vite proxies `/api` and `/v1` to `http://127.0.0.1:5000`. Set `SEPIA_GATEWAY_URL` to use another gateway for the Vite proxy.

### Console data and assets

- Amount reservations and settlement use the selected provider and original model prices captured at admission. Switching channels adjusts the reservation. Later price changes or model removal leave historical charges and coverage intact. New records retain pricing status even when the cost rounds to zero. For older records without this flag, only positive charges on successful requests count as priced.
- Provider health reflects each attempt’s own outcome. Failure counts exclude active and cancelled requests. Bills retain a separate subtotal for deleted keys. Trends distinguish identically named keys by ID.
- Provider availability monitoring is separate from inference traffic. It periodically probes providers with monitoring enabled and updates online state using gateway-wide interval, timeout, and consecutive failure/recovery thresholds. Reached HTTP statuses can be exempted, but exemptions do not hide connection failures, timeouts, or missing eligible keys. Trends show the latest 24 checks per provider. This does not prove that every model works and does not create inference request records.
- Open Manage channel groups from the bottom of the group filter on the Providers page or from the group dropdown in the provider editor to create, rename, and delete custom channel groups. A group cannot be deleted while channels still belong to it or a client key policy references it; routes are not affected. Discovery and tests use the current draft headers. Saved providers can sync the upstream catalog hourly. The union from all enabled keys on the first address is authoritative: removed models and their channel candidates are deleted, and new matching candidates are added automatically. If any key discovery fails or every key returns an empty catalog, the current catalog is left unchanged to avoid destructive partial results. AI route generation reports skipped services and continues with available ones.
- Leave a route’s **Match patterns** empty to add candidates manually. Sync restores any missing matches for patterns such as `gpt-*`. A single `*` matches every model. To keep only handpicked models on an existing route, clear the patterns, remove unwanted candidates and save. Sync still removes models withdrawn upstream.
- Auxiliary requests try another eligible key at the same address after a 429 within the attempt budget. Bound async tasks keep their original key.

- On phones, choose the Sepia drawer or the Octopus bottom bar in Settings → Appearance. Swipe the bar horizontally to reach more pages. On narrow screens, request records show labeled fields on separate lines. When creating or editing a route, use the arrows below the model catalog to reorder selected models.
- Model Plaza keeps the complete catalog and paginates after filtering: 48 model families per grid page or 60 per list page. Load failures offer retry instead of presenting an empty catalog.
- After upgrading, run **Sync model data** once to save individual source records. Group by family or vendor and filter by provider, group, availability and routability. On the Providers tab, **View models** clears other filters and opens the selected provider’s model list.
- In model details, select the original variant, source and target channel. **Use source prices** prefills the editor. Missing fields and zero cache rates keep the channel’s existing values. You can use an input-only quote and add a positive output price if the channel has none. Explicit zero input or output prices appear as `0` in the draft and require positive values before saving. Saving updates only the selected variant on the target channel. Switching sources and cancelling do not write. `$0` means an explicit zero quote and `—` means a missing quote.
- The merged catalog starts with models.dev. Positive prices and context windows from OpenRouter take priority. LiteLLM fills gaps and supplies the catalog if both other feeds fail. Sync fills each provider and original model ID independently, checking the exact ID before the prefix-stripped and normalized names. Free, batch and discounted variants require exact IDs. Input and output fill only when both are unset. Cache read and write fill independently. Updated normalization rules apply on the next sync or model addition.
- Management responses support gzip, including large model catalogs. If a reverse proxy still returns 502, inspect both gateway and proxy logs and ensure the proxy does not strip or rewrite `Accept-Encoding` / `Content-Encoding`.
- Viewers can inspect records but cannot edit or toggle providers and routes or install plugins. Key and plugin management still require an administrator.
- Under Connection type, choose HTTP or an enabled plugin declaring `provider.fetch`. Enter model IDs manually if it lacks `provider.models`. Changing the connection reuses configured keys; confirm the address and binding, then save before testing.
- Reverse connections require the `session` permission. Install a trusted plugin and issue a dedicated token in its UI. The local connector dials `wss://your-gateway/plugins/{plugin-id}/connect`. Forward the path, Authorization, WebSocket upgrade and subprotocol headers through your reverse proxy. Keep tokens out of URLs and model service credentials on the local machine. Follow the plugin's instructions for the provider binding.
- Fetch models to check the shared catalog, then run an inference test. Connections belong to one gateway process. Offline and busy nodes allow fallback to other route candidates. Token rotation, revocation, disabling or uninstalling a plugin interrupts the corresponding connections and in-flight requests. Streams that already emitted output are never replayed automatically.
- Requests and Audit search and paginate retained records on the server, with local date/time filters. Overview key quotas refresh on request events. CSV/JSON export and clear-all history live in Settings → General. Exports contain only the latest 200 records; clear-all removes every retained request with its attempts and bodies, so these actions have different scopes.
- Global and per-route `max_attempts` accept integers 0–64. The global default is 3. A limit of 1–64 includes the first call. On route updates, omit the field to preserve its value or send `null` to inherit the global setting.
- Before opening the downstream stream, text inference continues through other endpoints and candidates after upstream HTTP errors while the attempt budget remains. The budget counts upstream attempts, not models: alternate endpoints and key rotation consume it too. Exhaustion is recorded explicitly; untried candidates are not failed candidates. An open stream never switches models midway. Zero repeats recoverable failures, but an all-terminal-error round still ends.
- Request details on wide screens use three columns: ordered attempts and their errors on the left, request summary and final status in the middle, and saved bodies on the right. Narrow dialogs stack summary, attempts, then bodies. Recorded request/response bodies start collapsed and load only when expanded. Large bodies render a bounded preview; copying and downloading retain the full recorded content, not any portion already truncated by the server.
- Request cards show status without repeating error details. With request and response body logging enabled, new attempts show a bounded upstream error message below the HTTP status and endpoint when one can be extracted, with the API keys used for the attempt masked. Gateway diagnostics remain visible without a captured message; past requests are not backfilled.
- Mutations refresh only affected data domains, charts load on demand, and interface fonts are bundled locally without a Google Fonts CDN dependency.
- Streaming limits: each upstream SSE frame is limited to 1 MiB, independently of network chunk size; exceeding it fails the stream with an explicit error. Ordinary streams retain no full reply when body logging is off; logging captures only a bounded 1 MiB prefix with an explicit truncation marker. Responses shares a 16 MiB retention budget across output, encoder state and replay, accounting for text/argument bytes, replay copies and node overhead—not a fixed token cap or a 16 MiB plain-text allowance. Exhaustion terminates as `failed`; retrieval and replay preserve the bounded received output prefix with output items marked `incomplete`, never a complete success.

### Project layout

| Location | Responsibility |
| --- | --- |
| `frontend/` | React console, styles, tests, and Vite configuration |
| `backend/` | Rust gateway and integration tests |
| `backend/migrations/` | Versioned SQLite, PostgreSQL, and MySQL migrations embedded in release binaries |
| `backend/plugin-sdk/` | no_std WASM plugin SDK (wasm32-unknown-unknown) |
| `plugin-examples/` | Example plugin sources (separate repository; a local checkout is not tracked here) |
| `sepia-octopus-receive/` | Octopus backup-import plugin sources (separate repository; a local checkout is not tracked here) |
| `Dockerfile` | Multi-architecture non-root container build |
| `compose.yaml` | Loopback-only, named-volume deployment (SQLite by default) |
| `deploy/` | Standalone PostgreSQL, MySQL, and Redis Compose examples plus a systemd unit |
| `scripts/release-version.mjs` | Release metadata synchronization and checks |
| `scripts/` | Native archive packaging and extracted-startup checks |
| `.github/workflows/` | Three workflows: verification (`tests.yml`), formal release (`release.yml`) and test builds (`prerelease.yml`) |
| `start.cmd` | Windows development launcher |
| `temp/` | Local scratch files; contents are excluded from Git |

### Verification commands

The default path for a formal release is **remote verification in GitHub Actions**. A local full Cargo, Clippy, frontend test, or build run is not required. This avoids accumulating Cargo targets, incremental caches, and Windows PDB debug symbols on the development machine.

Before a release, run only these lightweight local checks:

```sh
node scripts/release-version.mjs --check X.Y.Z
git diff --check
git status --short
```

`release-version.mjs` checks the Cargo package version, frontend package and lockfile versions, Cargo lockfile, and README version examples without compiling or installing dependencies. After reviewing the diff, commit the version files, push `main`, then push the annotated `vX.Y.Z` tag. The Release workflow runs all frontend and Rust checks, native packaging and smoke tests for Windows x64, Linux x64, and Linux ARM64, dual-architecture Docker builds, and container checks on GitHub runners. It publishes the GitHub Release and images only after all required jobs pass.

The repository has three workflows:

- **Tests** (`tests.yml`): runs every check on pushes to `main`, pull requests and manual dispatch; it does not package or publish. Release and Prerelease call it as their verification job, so all three share one set of checks.
- **Release** (`release.yml`): triggered by a `vX.Y.Z` tag (excluding `v*-test.*`), or by manual dispatch as a remote preflight that verifies and builds without creating a Release or publishing images.
- **Prerelease** (`prerelease.yml`): triggered by a tag of the form `vX.Y.Z-test.N`, where `X.Y.Z` must equal the current Cargo package version. It builds the same native archives and dual-architecture images and publishes them as a GitHub pre-release; images are tagged `vX.Y.Z-test.N`, `X.Y.Z-test.N` and `test` only, `latest` is never moved, and the in-app updater never sees them. Use it to try a commit before a formal release.

To run the checks without publishing, dispatch Tests directly:

```sh
gh workflow run tests.yml --repo lingyuins/Sepia --ref main
```

The following commands are for **explicit local development debugging**, not release prerequisites:

```sh
npm run typecheck --prefix frontend
npm test --prefix frontend
npm run build --prefix frontend
cargo fmt --manifest-path backend/Cargo.toml --check
cargo clippy --manifest-path backend/Cargo.toml --all-targets -- -D warnings
cargo test --manifest-path backend/Cargo.toml
```

Browser smoke test: point `SEPIA_SMOKE_GATEWAY` at the absolute path of a matching gateway binary and run `npm run smoke --prefix frontend`. It uses installed Chrome or the Chromium executable specified by `SEPIA_SMOKE_BROWSER`. The test starts an isolated SQLite gateway, Vite and a local upstream without compiling Rust or using existing gateway data.

The Release `verify` job also runs the browser smoke test, real sing-box tunnel tests and process restart checks. To run the tunnel tests locally, point `SEPIA_TEST_SING_BOX` at a native executable and run `cargo test --manifest-path backend/Cargo.toml --lib tunnel::tests`. Without it, cases that require the real process skip.

With a debug gateway and `frontend/dist` already built, run `node scripts/verify-lifecycle.mjs` from the repository root. It uses disposable SQLite databases and a loopback release source to check that switching databases invalidates the old session. It then builds a temporary version and checks the session, data and updated console after an in-app update. Keep the same `CARGO_TARGET_DIR` if you used a custom build directory.

When local compilation is necessary, prefer a disposable target directory and disable incremental caches and debug symbols:

```sh
CARGO_TARGET_DIR=/path/to/disposable/sepia-target CARGO_INCREMENTAL=0 RUSTFLAGS='-C debuginfo=0' cargo test --manifest-path backend/Cargo.toml
```

Do not use `cargo clean` as a release step; it may remove targets shared by other work. Backend tests cover native/cross-protocol JSON and SSE, tools and multimodal content, Responses state, auxiliary endpoints, failover, quotas, credentials, management APIs, model metadata, the WASM plugin runtime, in-app self-update (release parsing, SHA256 verification, staging, and handoff selection), and the MCP management surface (per-request auth, grant-based tool trimming, tool side effects, and audit) using controllable local HTTP upstreams. They do not replace compatibility testing with real provider accounts.

---

## Security notes

- Client keys still authenticate by hash. New keys may be custom or generated, and are also encrypted with the gateway master key. Create and list responses never contain plaintext. Copying a new key requires an administrator authenticator's fresh six-digit code by default. An administrator can disable this copy-time check in Settings → Security; an administrator session remains required, and login behavior is unchanged. Pre-upgrade keys remain valid but cannot be recovered. Protect the database and master key separately, back up the authenticator, and never write keys to frontend storage, logs, or commits.
- Administrator passwords use Argon2 hashes; sessions use HttpOnly cookies.
- Password login allows up to 10 invalid-credential attempts per IP/username and 30 per IP per minute. In-flight verification reserves allowance temporarily; success or cancellation releases it. At most 36 login requests are admitted globally, with four password verifications running and the rest queued. Exhausted failure allowance or admission capacity returns HTTP 429.
- Upstream keys use AES-GCM encryption. Desktop production master keys use the OS keyring (Windows Credential Manager / macOS Keychain) by default. Without a persistent keyring and without `SEPIA_MASTER_KEY` (e.g. Linux/containers), the master key is generated once and persisted to the `master-key` file in the data directory (0600 on Unix) so restarts keep working; key and data share one trust boundary and must be protected together. An explicit `SEPIA_MASTER_KEY` takes precedence and cannot be rotated. An encrypted database marker rejects a changed master key before the gateway starts listening.
- Upstream redirects are not followed, preventing credential forwarding to another host.
- WASM plugins run in a wasmtime sandbox: no WASI, outbound HTTP restricted to manifest-declared origins, sensitive request headers hidden and unwritable; plugin secrets are encrypted like upstream keys.
- The MCP management surface authenticates client-key Bearer tokens with read/write grants off by default and re-checked on every request; audit argument summaries redact secret-like fields and follow request-history retention.
- Deploy non-loopback instances behind a TLS-enabled trusted reverse proxy and explicitly set `SEPIA_TRUSTED_PROXY=true`. That switch trusts `X-Forwarded-For` (leftmost address) / `X-Real-IP` to restore the real client IP, and both request records and client-key IP whitelists use it; enable it only when a trusted proxy really fronts the gateway, since on a directly exposed port it allows spoofing the source address. The proxy must overwrite `X-Forwarded-For` with the direct peer (`proxy_set_header X-Forwarded-For $remote_addr;` in nginx), never append to a client-supplied value.

## Documentation and feedback

| Resource | Link |
| --- | --- |
| Releases | [GitHub Releases](https://github.com/lingyuins/Sepia/releases) |
| Bugs and feature requests | [GitHub Issues](https://github.com/lingyuins/Sepia/issues) |
| Container images | [GHCR](https://github.com/lingyuins/Sepia/pkgs/container/sepia) · [Docker Hub](https://hub.docker.com/r/lingyuins/sepia) |

For bug reports, include the version, deployment method, reproduction steps, and redacted logs.

Database switching, backup/restore, and the single-instance constraint are documented under “Deployment → Database backends, Redis, and data migration.” Provider-monitor settings are under Settings → Gateway, with recent check history on Trends. Proxy pools and model-catalog sync are under Settings → Proxy and Model Plaza, respectively.

## 📜 License

Sepia is released under the [GNU General Public License v3.0](./LICENSE). The complete license text is preserved in `LICENSE`.

The Overview dashboard is ported from [Oh-My-CPA](https://github.com/WizisCool/Oh-My-CPA) (MIT licensed); its copyright and permission notice is kept in [`frontend/THIRD_PARTY_NOTICES.md`](./frontend/THIRD_PARTY_NOTICES.md). The built-in privacy detection rules are ported from [AstrLink](https://github.com/Calcium-Ion/AstrLink) (Apache-2.0 licensed); its license notice is kept in the same file.
