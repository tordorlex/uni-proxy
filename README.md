# Universal Proxy (`upx`)

一个基于 Rust 的通用代理网关：通过在请求路径前追加目标 URL 来代理 HTTP/HTTPS、SSE、文件流和 WebSocket，业务代码只需要修改 Base URL，无需配置系统代理。

仓库只包含一个可执行文件 `upx`：

- `upx init`：写入一个 `config.toml`。普通用户默认 `~/.config/universal-proxy/config.toml`，root 默认 `/etc/universal-proxy/config.toml`。
- `upx serve`：前台运行网关服务端，负责协议转发、白名单/SSRF 安全控制、流量统计。
- `upx start|stop|restart`：由 CLI 自己维护后台网关进程（不经 systemd），pid 与日志写入数据目录。
- `upx status|reload|whitelist|traffic|plugin|config`：本地管理 CLI，通过 Unix Domain Socket 调用网关管理接口。

日常只需要两条命令：

```bash
upx init     # 只做一次，写一个配置文件
upx start    # 之后随时 upx status / upx stop
```

配置、管理 Socket、流量数据库都在当前用户可写的位置，因此**不需要 sudo，也不需要每次传 `--config`**。配置唯一持久化在 `config.toml`，不依赖外部数据库或缓存服务。

## 功能概览

| 能力 | 实现 |
| --- | --- |
| HTTP / HTTPS 上游 | Hyper + hyper-util 连接池，支持任意常见 Method、Path/Query 原样透传、Header 透传 |
| HTTP/1.1 / HTTP/2 | 客户端侧支持 h2c 与 TLS ALPN；上游 HTTPS 支持 ALPN 协商 HTTP/2 |
| SSE / NDJSON / 大文件 | 全链路流式 Body，不缓冲完整请求/响应 |
| WebSocket / WSS | HTTP/1.1 Upgrade 后 `copy_bidirectional` 原始字节隧道，不解析 Frame |
| 目标白名单 | 精确域名、`*.` 子域通配、`host:port`、IPv4/IPv6；支持 CLI 热更新 |
| SSRF 防护 | 拒绝内网/回环/链路本地/保留地址；DNS 解析后校验；连接使用校验后的 IP；TLS SNI 保留原域名 |
| 流量统计 | 原子计数器 + 分钟聚合 + 后台批量写入 SQLite（WAL） |
| 插件系统 | 编译期插件目录 + ArcSwap 热插拔；内置公开状态页（HTML）与流量 JSON API |
| 管理接口 | Unix Domain Socket 上的 HTTP JSON API，文件权限 `0600` |
| 配置热更新 | TOML 原子写入 + ArcSwap；白名单/安全策略立即生效 |
| 日志 | tracing，text/json 两种格式，默认不记录请求体、响应体和 API Key |

## 一键安装

发布产物由 GitHub Actions 构建并托管在 GitHub Releases。安装脚本直接使用 `releases/latest/download` 与 `releases/download/<tag>` 固定地址，**不调用 GitHub API，也不需要 Token**。

默认按当前用户安装：二进制在 `~/.local/bin/upx`，配置在 `~/.config/universal-proxy/`，数据在 `~/.local/share/universal-proxy/`，**全程不需要 sudo**。以 root 执行时才会装成系统级（`/usr/local/bin`、`/etc/universal-proxy`、`/var/lib/universal-proxy`）。

### 安装最新版本

```bash
curl -fsSL https://raw.githubusercontent.com/tordorlex/uni-proxy/main/install.sh | bash
```

### 安装指定版本

```bash
curl -fsSL https://raw.githubusercontent.com/tordorlex/uni-proxy/main/install.sh \
  | bash -s -- --version v1.0.0
```

### 启动后台网关

安装脚本只负责文件落地，不注册任何系统服务；网关进程由 CLI 自己管理：

```bash
upx start     # 拉起后台进程，pid/日志写入数据目录
upx status    # 自动找到刚安装的 config.toml
upx stop
```

`upx start` 用 `setsid` 分离一个 `upx serve` 子进程，把 pid 写入 `<data-dir>/upx.pid`，日志追加到 `<data-dir>/upx.log`，并轮询管理 Socket 直到网关就绪。

### 安装参数

| 参数 | 默认值 | 说明 |
| --- | --- | --- |
| `--version` | `latest` | 指定 Release Tag，接受 `v1.2.3` 或 `1.2.3` |
| `--install-dir` | root: `/usr/local/bin`；普通用户: `~/.local/bin` | 二进制目录 |
| `--config-dir` | root: `/etc/universal-proxy`；普通用户: `~/.config/universal-proxy` | 配置目录 |
| `--data-dir` | root: `/var/lib/universal-proxy`；普通用户: `~/.local/share/universal-proxy` | 数据与备份目录 |
| `--force` | `false` | 已安装相同版本时仍重新安装 |
| `--base-url` | GitHub Releases | 镜像/私有分发源地址，也可设置 `UPX_RELEASES_URL` |
| `--dry-run` | `false` | 只打印解析后的平台、版本、目录与下载地址 |

安装脚本会依次完成：

1. 检测 Linux/macOS 与 CPU 架构，映射到固定产物名（如 `upx-linux-amd64.tar.gz`）。
2. 下载 `checksums.txt`，从中取出该产物的 SHA256；下载后强制校验。
3. 解压到临时目录，执行 `upx --version` 验证产物可运行、版本与 Tag 一致。
4. 备份旧二进制到 `<data-dir>/backups/`，再以同目录临时文件 + `rename` 原子替换。
5. 仅在配置不存在时写入默认 `config.toml`；已有配置、流量数据库和历史备份永不覆盖。
6. 不注册任何系统服务；安装结束后用 `upx start` 启动由程序自己维护的后台进程。

非 root 安装会把管理 Socket 放到数据目录（默认 `~/.local/share/universal-proxy/admin.sock`），因此不需要 root 权限，也不依赖 systemd。

安装完成后：

```bash
upx start
upx status
tail -f ~/.local/share/universal-proxy/upx.log   # 系统级安装为 /var/lib/universal-proxy/upx.log
```

如果 `~/.local/bin` 不在 `PATH` 中，安装脚本会提示；把它加入 shell profile 即可。

### 升级、回退与卸载

```bash
# 检查是否有新版本（不下载二进制）
upx update --check

# 升级到最新版本；后台网关运行时自动停启并做健康检查
upx update

# 安装/降级到指定版本
upx update --version v1.2.3

# 查看与回退到本地备份
upx rollback --list
upx rollback

# 卸载二进制（先停掉后台网关），保留配置和数据
upx uninstall

# 同时删除配置、数据和备份
upx uninstall --purge
```

系统级安装时，替换二进制需要写 `/usr/local/bin`，这几条命令才需要 sudo；配置目录里的 `install.toml` 会告诉 CLI 各目录的实际位置。

`upx update` 的流程是：下载并校验 → 备份当前版本 → 原子替换 → 重启后台网关 → 轮询 `/status` 校验新版本号。健康检查失败会自动恢复备份；备份最多保留 3 份，回退会消费最新的一份备份。

### 后台进程管理命令

```bash
upx start      # 启动；已在运行或 Socket 无响应时直接报错
upx status     # 通过管理 Socket 查询
upx restart    # 先 stop 再 start
upx stop       # 发送 SIGTERM 并等待进程退出
```

这些命令都用自动发现的配置，不需要 `--config`。前台调试直接 `upx serve` 即可。后台进程的 pid 和日志都在数据目录：`<data-dir>/upx.pid`、`<data-dir>/upx.log`，不再依赖 systemd 或 journald。

### 独立卸载脚本

二进制损坏或已丢失时，可以直接使用仓库中的卸载脚本：

```bash
curl -fsSL https://raw.githubusercontent.com/tordorlex/uni-proxy/main/scripts/uninstall.sh | bash
curl -fsSL .../scripts/uninstall.sh | bash -s -- --purge --yes
```

和 `install.sh` 一样按当前用户/root 自动选择目录；系统级安装才需要 sudo。

## 快速开始

### 1. 构建

```bash
cargo build --release
# 产物：target/release/upx
```

### 2. 初始化并启动

```bash
./target/release/upx init      # 写 ~/.config/universal-proxy/config.toml
./target/release/upx start     # 后台启动，不需要 sudo
./target/release/upx status
```

`upx init` 会把管理 Socket 和流量数据库写进当前用户的数据目录（`~/.local/share/universal-proxy/`），所以默认配置开箱即用，不需要手工改路径。想验证配置：

```bash
./target/release/upx config validate   # 会打印实际使用的配置文件和 Socket
```

要放行本地测试目标，编辑 `~/.config/universal-proxy/config.toml` 后执行 `upx reload`（或 `upx restart`）：

```toml
[security]
allow_private_network = true
allowed_ports = [80, 443, 8080]

[security.whitelist]
enabled = true
targets = ["127.0.0.1:8080"]
```

### 3. 前台调试

```bash
./target/release/upx serve     # 前台运行；会自动找到 upx init 写的那份配置
```

### 4. 发起代理请求

```bash
# HTTP
curl http://127.0.0.1:18080/http://httpbin.org/get

# HTTPS（网关侧是否使用 TLS 取决于配置）
curl http://127.0.0.1:18080/https://api.openai.com/v1/models \
  -H "Authorization: Bearer $OPENAI_API_KEY"

# WebSocket 客户端连接
# ws://127.0.0.1:18080/ws://echo.websocket.events/ws
```

OpenAI SDK：

```python
from openai import OpenAI

client = OpenAI(
    api_key="sk-xxx",
    base_url="http://127.0.0.1:18080/https://api.openai.com/v1",
)
```

如果网关启用了原生 TLS：

```python
client = OpenAI(
    api_key="sk-xxx",
    base_url="https://proxy.example.com/https://api.openai.com/v1",
)
```

### 5. 启用公开状态页（插件）

```bash
./target/release/upx plugin enable status-page   # 一条命令：安装 + 启用
# 打开 http://127.0.0.1:18080/_upx/status
```

`enable` 会在需要时自动安装，并对下一个请求立即生效，不需要重启网关。完整的插件说明、公开 API 与二次开发方式见 [插件与公开状态页](#插件与公开状态页)。

## 网关侧 TLS（可选）

设计稿的示例使用 `https://proxy.example.com`，但原始配置没有证书字段。本实现增加了可选的 `[server.tls]`：

```toml
[server]
host = "0.0.0.0"
port = 8443
public_base_url = "https://proxy.example.com"

[server.tls]
cert = "/etc/universal-proxy/fullchain.pem"
key = "/etc/universal-proxy/privkey.pem"
```

启用后网关直接终止客户端 TLS，并按 `proxy.http2` 配置 ALPN 协商 `h2`/`http/1.1`；WSS 也可以直接连接。

不配置 `[server.tls]` 时，网关只监听明文 HTTP，预期由 Nginx/Caddy/云负载均衡终止 TLS。此时务必设置 `server.public_base_url`，否则重定向 `Location` 重写只能根据 `Host` 和 `X-Forwarded-Proto` 推导。

## 路径规则

| 客户端协议 | 目标路径前缀 | 示例 |
| --- | --- | --- |
| HTTP | `/http://` | `http://proxy/http://api.example.com/v1` |
| HTTPS | `/https://` | `https://proxy/https://api.example.com/v1` |
| SSE | `/https://` | `https://proxy/https://api.example.com/events` |
| WS | `/ws://` | `ws://proxy/ws://api.example.com/ws` |
| WSS | `/wss://` 或 TLS 下的 `/ws://` | `wss://proxy/ws://api.example.com/ws` |

- Path、Query String、URL 百分号编码原样透传。
- 目标 URL 中的 `#fragment` 不会发送到服务端，因此不接受。
- 网关不解析业务 Body，也不为不同 API 厂商开发适配器。
- 默认不自动跟随上游重定向；`redirect_policy = "rewrite"` 时会重写 `Location`，让客户端下一次请求继续经过网关。
- 重定向目标不会在网关内被跟随，客户端重新请求时会再次经过白名单和 SSRF 校验。

## 安全模型

### 白名单

```toml
[security.whitelist]
enabled = true
targets = [
    "api.openai.com",            # 精确域名，任意 allowed_ports 端口
    "*.example.com",             # 子域名，不包含 example.com 本身
    "example.com:8443",          # 精确域名 + 端口
    "203.0.113.10",              # 精确 IP
    "[2001:4860:4860::8888]:443" # IPv6 + 端口
]
```

- 默认白名单模式，未匹配目标一律 `403 Forbidden`。
- 主机名大小写不敏感，末尾 `.` 会被归一化。
- `*.example.com` 匹配 `a.example.com`、`a.b.example.com`，不匹配根域名。
- 目标端口必须同时在 `security.allowed_ports` 中。
- `upx whitelist check` 只检查白名单和端口；真正发起请求时还会执行 DNS 解析后的 SSRF 检查。
- 白名单不是客户端鉴权。公网部署建议在网关前增加客户端 IP ACL 或 Token 校验；本期未内置客户端 Token。

### SSRF 与 DNS Rebinding

默认 `allow_private_network = false`，以下地址会被拒绝：

- IPv4：回环、RFC1918、链路本地、CGNAT、组播、保留段、文档段、受限广播等。
- IPv6：回环、未指定、链路本地、ULA、组播、文档段，以及 NAT64/6to4/Teredo 等可嵌入 IPv4 的过渡机制。

连接流程：

1. 白名单与端口校验。
2. 使用 Hickory Resolver 解析域名。
3. 对每个解析结果做 IP 策略校验。
4. 只连接通过校验的 IP（连接目标为 `SocketAddr`，不会再次解析域名），防止 DNS Rebinding。
5. TLS 握手使用原始域名作为 SNI 和证书校验名，而不是解析后的 IP。

`allow_private_network = true` 仅建议用于受信任的内网部署，它会显式放开私网/回环等限制。

### 其它

- 不记录 API Key、请求体、响应体；访问日志只记录 Method、目标 Host、状态码和耗时。
- 清理逐跳 Header（`Connection`、`Keep-Alive`、`Transfer-Encoding`、`TE`、`Trailer`、`Upgrade` 等）以及 `Proxy-Connection`、`Proxy-Authorization`。
- `Authorization`、`Cookie`、`Range` 等业务 Header 原样转发。
- 管理接口只绑定 Unix Domain Socket，不对公网监听；Socket 文件权限为 `0600`。

## 配置参考

完整示例见 [`config.example.toml`](config.example.toml)。

| 配置项 | 默认值 | 说明 |
| --- | --- | --- |
| `server.host` | `0.0.0.0` | 监听地址 |
| `server.port` | `18080` | 监听端口 |
| `server.workers` | `2` | Tokio worker 数；`0` 使用运行时默认 |
| `server.public_base_url` | 无 | 重写重定向时使用的公网 Origin |
| `server.tls.cert/key` | 无 | 可选原生 TLS 证书/私钥 |
| `management.socket` | 模板为 `/run/universal-proxy/admin.sock`；`upx init` 对普通用户写 `<data-dir>/admin.sock` | 管理 Socket |
| `proxy.http2` | `true` | 上游 TLS 是否协商 h2；也控制原生 TLS 的 ALPN |
| `proxy.websocket` | `true` | 是否允许 WebSocket |
| `proxy.max_connections` | `10000` | 客户端 TCP 连接上限 |
| `proxy.redirect_policy` | `rewrite` | `rewrite` 或 `none` |
| `security.allow_private_network` | `false` | SSRF 私网开关 |
| `security.verify_upstream_tls` | `true` | 是否校验证书上链与主机名 |
| `security.allowed_ports` | `[80, 443]` | 允许连接的目标端口 |
| `security.whitelist.enabled` | `true` | 是否启用白名单 |
| `timeouts.connect_secs` | `10` | DNS + TCP + TLS 总超时 |
| `timeouts.response_header_secs` | `120` | 等待上游响应头超时 |
| `timeouts.body_idle_secs` | `120` | 普通响应 Body 帧间空闲超时 |
| `timeouts.sse_idle_secs` | `300` | SSE 响应帧间空闲超时 |
| `timeouts.websocket_idle_secs` | `3600` | WS 双向空闲超时 |
| `connection_pool.max_idle_per_host` | `0`（自动） | 每个上游主机的空闲连接上限；`0` 按机器内存和 `proxy.max_connections` 自动推导，正数为固定上限 |
| `connection_pool.idle_timeout_secs` | `90` | 空闲连接回收时间 |
| `connection_pool.max_upstream_hosts` | `1024` | 兼容字段；hyper-util 连接池暂不强制该全局上限 |
| `traffic.enabled` | `true` | 是否持久化流量 |
| `traffic.database` | `upx init` 写 `<data-dir>/traffic.db` | SQLite 文件 |
| `traffic.flush_interval_secs` | `5` | 内存计数批量落盘周期 |
| `traffic.retention_days` | `90` | 数据保留天数 |
| `plugins.installed` | `[]` | 已安装的内置插件 ID（`upx plugin enable` 会按需安装） |
| `plugins.enabled` | `[]` | 已启用的插件 ID，必须同时出现在 `installed` 中；启用后立即挂载公网路由 |
| `logging.level` | `info` | `trace/debug/info/warn/error/off`；可被 `RUST_LOG` 覆盖 |
| `logging.format` | `text` | `text` 或 `json` |

`connection_pool.max_idle_per_host` 限制的是**空闲**连接数，不是活跃连接数。默认值 `0` 表示自动模式：按机器物理内存（Linux 上同时考虑 cgroup 内存限额）的 1/8、保守的 64 KiB/连接估算，并受 `proxy.max_connections` 限制；1 GiB 主机上通常得到 2048。它只是上限，实际保留数量仍由访问量决定，空闲连接会按 `idle_timeout_secs` 回收，因此不需要在运行中反复重建连接池。显式设置正整数时使用固定上限；如果固定值小于单上游主机的峰值并发，超出的已归还连接会被关闭，下一次请求再重新建连，在大量并发和 QPS 下会放大 TCP 握手、TIME_WAIT 和本地临时端口消耗。已有 `config.toml` 中显式写的 32/256 仍会被当成固定值，需要改为 0 才会启用自动模式；`connection_pool` 参数需要重启网关才能生效。`upx config validate` 会打印当前解析出的连接池上限以及它是 `auto` 还是 `fixed`。自动上限按单个上游主机计算；如果长期同时访问大量不同上游主机，空闲连接总量会按主机数叠加，可结合内存与 fd 限额调整 `idle_timeout_secs` 或使用固定上限。

相对路径（`traffic.database`、`management.socket`、TLS 证书）都相对于 **配置文件所在目录** 解析。

普通用户的数据目录默认是 `$XDG_DATA_HOME/universal-proxy`（通常 `~/.local/share/universal-proxy`），root 是 `/var/lib/universal-proxy`；`install.sh` 的 `install.toml` 可以覆盖它。

## CLI

```bash
upx init [--force]                        # 默认 ~/.config/universal-proxy/config.toml（root: /etc/...）
                                           # 换位置：upx init -c /path/config.toml
upx serve [--config config.toml]          # 前台运行
upx start | stop | restart                # 自管后台进程
upx status
upx reload
upx config validate                       # 打印实际使用的配置、Socket 与数据库

upx whitelist list
upx whitelist add api.openai.com
upx whitelist add "*.example.com"
upx whitelist remove api.openai.com
upx whitelist check api.openai.com [--port 443]

upx traffic --period today --group-by target
upx traffic --period 1h
upx traffic --period 7d
upx traffic --period month --group-by protocol
upx traffic --period all --target api.openai.com
upx traffic --format json
upx traffic --watch

upx plugin list [--format table|json]
upx plugin enable status-page             # 安装 + 启用，一条命令
upx plugin disable status-page
upx plugin uninstall status-page

upx version
upx update [--version v1.2.3] [--check] [--force] [--base-url URL]
upx rollback [--list] [--yes]
upx uninstall [--purge] [--yes]
```

只有 `--config` 一个全局参数，且可以省略：未指定时依次查找 `./config.toml`、`~/.config/universal-proxy/config.toml`、`/etc/universal-proxy/config.toml`，最后回退到 `upx init` 的默认路径。管理 Socket 永远以配置文件里的 `management.socket` 为准，没有单独的 `--socket` 覆盖参数。

`update` / `rollback` / `uninstall` 会读取安装脚本写入的 `<config-dir>/install.toml` 来定位二进制、配置、数据目录；没有该文件时按当前可执行文件所在目录和当前用户推断。升级与回退通过 `<data-dir>/upx.pid` 和管理 Socket 控制后台进程，Linux 与 macOS 行为一致。

### 流量查询

```text
TOTAL TRAFFIC   2.48 GB
REQUESTS        12,846
UPLOAD          256 MB
DOWNLOAD        2.23 GB

┌───────────────────┬────────┬─────────┬───────┐
│ TARGET            ┆ UP     ┆ DOWN    ┆ REQ   │
╞═══════════════════╪════════╪═════════╪═══════╡
│ api.openai.com    ┆ 128 MB ┆ 1.52 GB ┆ 8,420 │
└───────────────────┴────────┴─────────┴───────┘

Period: today
```

`--watch` 每秒刷新上传/下载速率、活跃连接数、HTTP/SSE/WebSocket 连接数、每秒请求数和今日累计流量，按 `Ctrl+C` 退出。

## 管理 API

Socket 位置由 `management.socket` 决定，以 `upx config validate` 的输出为准：

```text
普通用户：~/.local/share/universal-proxy/admin.sock
系统安装：/run/universal-proxy/admin.sock
```

| Method | Endpoint | 功能 |
| --- | --- | --- |
| `GET` | `/status` | 运行状态、连接数、白名单数量 |
| `POST` | `/reload` | 重新读取配置文件 |
| `GET` | `/whitelist` | 白名单列表 |
| `POST` | `/whitelist` | 添加白名单，Body `{"target":"..."}` |
| `DELETE` | `/whitelist` | 删除白名单，Body `{"target":"..."}` |
| `POST` | `/whitelist/check` | 检查目标，Body `{"target":"...","port":443}` |
| `GET` | `/traffic` | 历史聚合，查询参数 `period`、`group_by`、`target` |
| `GET` | `/traffic/live` | 实时计数与连接 gauge |
| `GET` | `/plugins` | 内置插件列表、安装/启用状态与公网 URL |
| `POST` | `/plugins/install` | 安装插件，Body `{"id":"status-page"}` |
| `POST` | `/plugins/enable` | 启用插件并立即挂载路由（未安装时自动安装），Body `{"id":"status-page"}` |
| `POST` | `/plugins/disable` | 热下线插件，Body `{"id":"status-page"}` |
| `POST` | `/plugins/uninstall` | 关闭并卸载插件，Body `{"id":"status-page"}` |

可直接用 `curl --unix-socket` 调试：

```bash
SOCK=~/.local/share/universal-proxy/admin.sock
curl --unix-socket "$SOCK" http://localhost/status
curl --unix-socket "$SOCK" \
  -X POST http://localhost/whitelist \
  -H 'Content-Type: application/json' \
  -d '{"target":"api.openai.com"}'
```

CLI 不直接修改数据库或运行中的配置，所有修改都通过管理接口完成，避免并发写冲突。

## 配置热更新

- `upx whitelist add/remove`：读取磁盘配置 → 校验 → 临时文件 + `fsync` + 原子 `rename` → ArcSwap 更新内存策略。新请求立即生效。
- `upx reload`：手动修改 `config.toml` 后重新加载。
- 白名单删除不会强制断开已经建立的长连接；新请求立即拒绝。
- 配置写入使用临时文件加原子重命名，避免写一半损坏文件。
- 通过 CLI 修改会重新序列化 TOML，**原有注释和排版会丢失**；需要保留注释时请手工编辑后执行 `upx reload`。

即时生效：白名单、`allowed_ports`、`allow_private_network`、`verify_upstream_tls`、请求/空闲超时、重定向策略、`proxy.http2`（仅影响新上游 TLS 连接）、插件启用/停用（`upx plugin enable/disable` 或 `upx reload`）。

需要重启：监听地址/端口、原生 TLS 证书、worker 数、管理 Socket、`max_connections`、连接池参数、流量数据库路径和保留天数、日志级别/格式、`traffic.flush_interval_secs`。

## 流量统计

统计维度：

- Upload Bytes：客户端发往上游的应用层 Body 字节数。
- Download Bytes：上游发往客户端的应用层 Body 字节数。
- Total Bytes、Requests、活跃连接数、Target、Protocol、Timestamp。
- WebSocket 统计隧道中双向传输的原始字节数（含 Frame 头）。
- 不统计 TCP/TLS 协议开销，因此与云厂商计费流量可能不同。

机制：

- 请求路径上只做原子计数，不写数据库。
- 每 `flush_interval_secs` 秒批量 UPSERT 到 `traffic_usage`。
- 按分钟聚合，主键 `(bucket_start, target, protocol)`。
- SQLite 开启 WAL；正常退出时强制刷新。
- 异常退出最多丢失一个刷新周期。
- 查询前会主动 flush 未落盘计数。
- 默认保留 90 天，启动时和每 24 小时清理过期数据。

SSE 的协议归类：请求带 `Accept: text/event-stream` 时计入 `sse`，否则计入 `http`。WebSocket 固定计入 `websocket`。

## 插件与公开状态页

网关内置轻量插件系统：插件代码和静态资源随 `upx` 一起编译（源码在仓库 `plugins/` 目录），`config.toml` 只记录安装/启用状态。启用的插件集合保存在 ArcSwap 中，`upx plugin enable/disable` 对下一个请求立即生效，**不需要重启进程**。

![公开状态页](docs/status-page.png)

### 内置插件

| 插件 ID | 名称 | 公网路径 | 说明 |
| --- | --- | --- | --- |
| `status-page` | Public Status Page | `/_upx/status` | 公开只读状态页：实时连接、累计流量、请求速率，以及按目标聚合的历史流量 |
| `traffic-api` | Public Traffic API | `/_upx/traffic` | CORS 可用的 JSON API：`/live` 与 `/report`，适合脚本或外部监控轮询 |

### 安装、启用与热插拔

```bash
upx plugin list                       # 查看内置插件与状态
upx plugin enable status-page         # 安装 + 启用，立即挂载 /_upx/status，无需重启

# 打开状态页（以 `upx plugin list` 输出的 PUBLIC URL 为准）
# http://127.0.0.1:18080/_upx/status

# 可选：启用机器可读 API
upx plugin enable traffic-api

upx plugin disable status-page        # 热下线，路由立即消失（仍保留安装状态）
upx plugin uninstall status-page      # 关闭并移出已安装集合
upx plugin list --format json         # 供脚本消费的完整状态
```

`enable` 在插件尚未安装时会自动写入 `[plugins].installed`，因此常规用法只有这一步；`install` 仍保留给“先安装、稍后启用”的场景。

列表中的状态含义：

- `available`：未安装；
- `disabled`：已安装、未启用；
- `enabled`：已启用，正在提供公网路由。

安装/启用状态通过管理接口原子写回 `config.toml`，所以重启后仍然保留；正在处理中的请求会自然结束，新请求立即使用新的插件集合。

### 状态页包含什么

- 网关版本、运行时长、累计上传/下载/请求总数；
- 实时请求速率曲线（每 3 秒采样，保留最近 3 分钟）；
- 活跃连接数及 HTTP/SSE/WebSocket 分布；
- 今日、本月、24 小时、7 天、30 天、全部的历史流量；
- 按目标域名聚合的请求数、上传、下载、总流量和占比。

页面是完全自包含的单文件 HTML（无 CDN、无外部字体/脚本），直接由网关提供。公开 JSON 接口：

| Method | 路径 | 说明 |
| --- | --- | --- |
| `GET` | `/_upx/status` | HTML 状态页 |
| `GET` | `/_upx/status/api/live` | 实时计数、连接 gauge、启用插件列表 |
| `GET` | `/_upx/status/api/traffic?period=today&group_by=target&limit=50` | 历史聚合 |
| `GET` | `/_upx/traffic/live` | 等同 `/live`（需启用 `traffic-api`） |
| `GET` | `/_upx/traffic/report?period=7d&group_by=target` | 等同历史聚合（需启用 `traffic-api`） |

`traffic.enabled = false` 时状态页仍可使用，但只显示本次运行的实时数据，历史区域会提示未启用持久化。插件的请求本身不计入代理流量统计。

> 公开意味着任何能访问网关的人都能看到目标域名和流量统计。若上游域名属于敏感信息，请在前置反向代理增加 IP ACL / Basic Auth，或不要启用该插件。插件不暴露请求体、响应体、Header 或凭据。

### 插件状态与配置

```toml
[plugins]
# 已安装的插件 ID
installed = ["status-page"]
# 已启用的插件 ID，必须同时出现在 installed 中
enabled = ["status-page"]
```

- `enabled` 不是 `installed` 的子集时，`upx config validate` 和 `upx reload` 都会拒绝；
- 手工编辑 `config.toml` 后执行 `upx reload`，同样会热更新插件挂载；
- 插件随二进制发布，不联网下载、不加载动态库；升级 `upx` 后自动获得新版本插件。

### 开发新插件

目录约定：

```text
plugins/
└── status-page/
    ├── plugin.toml   # id / name / version / description / mount
    └── index.html    # 编译期通过 include_str! 嵌入二进制
```

```toml
id = "status-page"          # 小写字母、数字、-、_
name = "Public Status Page"
version = "1.0.0"
description = "Read-only public dashboard..."
mount = "/_upx/status"      # 公网路径前缀，必须位于 /_upx/ 下
```

实现步骤：

1. 在 `plugins/<id>/` 放置 `plugin.toml` 与静态资源；
2. 在 `src/plugins/` 新增模块，实现 `Plugin` trait（`manifest()` + `handle()`），用 `include_str!` 嵌入资源；
3. 在 `src/plugins/mod.rs` 的 `build_catalog()` 中注册；
4. 复用 `src/plugins/public.rs` 的 JSON/HTML/query 辅助函数，保持响应头、HEAD 语义和错误格式一致；
5. 增加集成测试：管理接口安装/启用、公网路径 200、关闭后 404。

插件路由在代理目标解析之前匹配，因此不经过白名单/SSRF 校验，也不进入流量统计。宿主会捕获插件 panic 并返回 500，单个插件故障不会带走整个网关。更多约定见 [`plugins/README.md`](plugins/README.md)。

## 部署示例（自管后台进程）

`upx start` 以 `setsid` 把 `upx serve` 分离出去，pid 与日志都落在数据目录。

用户级安装（默认）完全不需要 root，所有文件都在家目录：

```text
~/.config/universal-proxy/config.toml
~/.local/share/universal-proxy/admin.sock
~/.local/share/universal-proxy/traffic.db
~/.local/share/universal-proxy/upx.pid
~/.local/share/universal-proxy/upx.log
```

系统级安装（以 root 执行 install.sh）的布局：

```text
/var/lib/universal-proxy/upx.pid
/var/lib/universal-proxy/upx.log
```

系统级部署的运行用户需要：

- 读取 `/etc/universal-proxy/config.toml` 及 TLS 证书/私钥的权限。
- 可写 `/var/lib/universal-proxy/`（流量数据库、备份、pid 与日志）。
- 可写管理 Socket 所在目录（系统级安装默认 `/run/universal-proxy`；网关启动时会自行创建）。
- 可写 `/etc/universal-proxy/` 与 `config.toml`：白名单热更新由网关进程原子写回。

网关本身不需要 root：先 `chown -R <账号> /etc/universal-proxy /var/lib/universal-proxy`，再用该账号执行 `upx start`。以 root 启动虽然可行，但会让一个对公网监听的服务拥有 root 权限。

如果希望由外部守护器（systemd、launchd、supervisord 等）托管进程，可以直接用它调用 `upx serve --config /etc/universal-proxy/config.toml`，并用 `Restart=on-failure`、`LimitNOFILE=65535` 之类的常规参数；此时停止进程要使用守护器自己的命令，而不是 `upx stop`，避免两套机制争抢同一个 pid 与 Socket。`LimitNOFILE` 对 5000+ 并发长连接很重要。

## 发布流程（维护者）

### 支持平台

| 操作系统 | CPU | Rust Target | 产物 |
| --- | --- | --- | --- |
| Linux | AMD64 | `x86_64-unknown-linux-musl` | `upx-linux-amd64.tar.gz` |
| Linux | ARM64 | `aarch64-unknown-linux-musl` | `upx-linux-arm64.tar.gz` |
| macOS | AMD64 | `x86_64-apple-darwin` | `upx-darwin-amd64.tar.gz` |
| macOS | ARM64 | `aarch64-apple-darwin` | `upx-darwin-arm64.tar.gz` |

Linux 使用 musl 静态链接，产物不依赖目标发行版的 glibc。当前**不发布 Windows 产物**：管理面完全基于 Unix Domain Socket，而现有实现尚未提供 Windows 命名管道/TCP 管理通道，直接编译会在 Unix Socket 代码处失败。在补齐 Windows 管理通道之前，不提供“能下载但不可管理”的半成品。

### 触发发布

1. 修改 `Cargo.toml` 的 `version`，提交并推送。
2. 打 Tag 并推送：

```bash
git tag v1.0.0
git push origin v1.0.0
```

Tag 必须是 `vMAJOR.MINOR.PATCH`（可带 `-beta.1` 等预发布后缀），且与 `Cargo.toml` 版本一致；否则 `preflight` 直接失败。

### Actions 流程

[`.github/workflows/release.yml`](.github/workflows/release.yml) 按以下顺序执行：

1. `preflight`：校验 Tag 格式、Tag 与 crate 版本一致。
2. `test`：`cargo fmt --check`、`cargo clippy -D warnings`、`cargo test --all-targets --locked`。
3. `build`：四个目标并行构建；Linux ARM64 通过 `cross` 在容器内交叉编译，macOS 在 `macos-latest` 上交叉编译两个架构。任一目标失败则整个发布终止。
4. `package`：`scripts/package-release.sh` 生成固定名称的压缩包，内部结构为：

```text
upx/
├── upx
├── config.toml
└── LICENSE
```

5. `publish`：先创建 **draft** Release，上传全部产物与 `checksums.txt`，确认 4 个平台产物都存在且压缩包内含 `upx/upx` 后，才把 draft 发布为正式版本。这一步保证不会出现“Release 已可见但缺少部分平台”的状态。

Release 地址：

```text
https://github.com/tordorlex/uni-proxy/releases/latest/download/upx-linux-amd64.tar.gz
https://github.com/tordorlex/uni-proxy/releases/download/v1.0.0/upx-linux-amd64.tar.gz
https://github.com/tordorlex/uni-proxy/releases/download/v1.0.0/checksums.txt
```

### 本地打包

```bash
cargo build --release --target aarch64-apple-darwin
./scripts/package-release.sh aarch64-apple-darwin \
  target/aarch64-apple-darwin/release/upx dist
```

### 完整性与可信性

- `checksums.txt` 使用 `sha256sum` 生成，格式为 `<sha256>  <文件名>`；安装脚本只接受该文件中与产物名精确匹配的条目。
- SHA256 只能证明文件与清单一致，不能抵御仓库或发布账号被入侵。安全要求高的项目应额外启用 GitHub Artifact Attestations 或对 `checksums.txt` 做独立签名，并在安装脚本中校验签名。
- Release 工作流默认 `contents: read`，只有 `publish` job 拥有 `contents: write`；构建使用 `--locked`，避免依赖漂移。

## 测试

```bash
cargo test
cargo clippy --all-targets -- -D warnings
cargo fmt --all -- --check
shellcheck install.sh scripts/*.sh # 与 CI 的 Lint installers 一致
./scripts/test-install.sh          # 安装脚本端到端测试（本地 HTTP 分发源）
```

本地稳定性（浸泡）测试自带上游，不依赖外网：

```bash
cargo build --release
node stress/soak.mjs --duration 300
# 报告：stress/results/soak-<时间戳>/report.md
```

它会混合 HTTP keep-alive、连接 churn、HTTP/2 h2c、SSE 和 WebSocket 流量，周期采样 RSS/fd/CPU/活跃连接，并在负载期间热重载配置。它用于发现长时间运行下的失败和泄漏，也可用于单机容量粗测，但不是正式性能基准。完整参数和判定规则见 [stress/README.md](stress/README.md)，1 核 1 GB Linux 主机的容量估算见 [stress/capacity-1c1g.md](stress/capacity-1c1g.md)。

集成测试覆盖：

- HTTP Method/Path/Query/编码/Header/Body 透传、Host 重写、逐跳 Header 清理。
- 重定向 `Location` 重写。
- HTTP/2 h2c 入站请求。
- SSE 首帧在流结束前到达（证明未整体缓冲）。
- WebSocket 8192 字节任意二进制双向回显（证明不解析 Frame）。
- 上游 HTTPS（自签名证书校验失败/关闭校验成功）。
- 上游 TLS ALPN 协商 HTTP/2。
- 原生 TLS 监听、客户端 HTTP/2 ALPN、WSS 原始字节隧道。
- 白名单拒绝、端口限制、SSRF 私网拒绝。
- 白名单增删持久化与热更新、手工 `reload`。
- 流量统计、实时指标、关闭时落盘。
- 插件安装/启用/停用/卸载的完整热插拔流程、公开状态页与 JSON API、HEAD/CORS、`upx reload` 同步插件状态、插件配置校验。
- 安装脚本：平台/架构识别、SHA256 失败拒绝、原子替换、配置保留、dry-run。
- 生命周期命令：版本解析、Release URL、checksums 解析、备份列表、路径安全。
- 后台进程：`upx start` 拉起真实网关、`status` 可见、重复 start 报错、`stop`/`restart` 行为。

## 项目结构

```text
project/
├── .github/workflows/
│   ├── ci.yml              # push/PR 格式、Clippy、测试
│   └── release.yml         # Tag 触发的四平台构建与 Release
├── deploy/
│   └── config.toml         # 安装脚本使用的默认配置
├── scripts/
│   ├── package-release.sh  # 生成固定名称的发布压缩包
│   ├── test-install.sh     # 安装脚本端到端测试
│   └── uninstall.sh        # 独立卸载脚本
├── stress/
│   ├── soak.mjs            # 本地稳定性测试（自带 HTTP/SSE/WS 上游）
│   ├── proc_metrics.py     # macOS 进程 RSS/fd/CPU 采样辅助
│   ├── capacity-1c1g.md    # 1 核 1 GB 主机容量估算
│   └── README.md           # 稳定性测试说明
├── install.sh              # 一键安装入口
├── docs/
│   └── status-page.png     # 公开状态页截图
├── plugins/
│   ├── README.md           # 插件开发约定
│   ├── status-page/        # 公开状态页：plugin.toml + index.html
│   └── traffic-api/        # 公开 JSON 流量 API：plugin.toml
src/
├── main.rs                 # 单二进制入口：serve 与 CLI 分发
├── lib.rs
├── config.rs               # TOML 配置、校验、原子写入、ArcSwap
├── error.rs
├── gateway/
│   ├── server.rs           # TCP/TLS 监听、连接限制、优雅关闭
│   ├── http.rs             # HTTP/SSE 流式转发
│   ├── websocket.rs        # Upgrade + 双向字节隧道
│   ├── connector.rs        # DNS 校验、IP 固定、rustls 上游连接
│   ├── headers.rs          # 逐跳 Header、Host、Location
│   └── target.rs           # 路径前缀目标 URL 解析
├── security/
│   ├── whitelist.rs
│   └── ssrf.rs
├── traffic/
│   ├── counter.rs          # 原子计数、活跃 gauge
│   ├── stream.rs           # 计数 Body / IO、空闲超时
│   └── storage.rs          # SQLite 聚合
├── plugins/
│   ├── mod.rs              # 插件 trait、catalog、ArcSwap 热插拔宿主
│   ├── public.rs           # 公开响应的 JSON/HTML/query 辅助
│   ├── status_page.rs      # 公开状态页插件
│   └── traffic_api.rs      # 公开流量 JSON API 插件
├── management/
│   ├── mod.rs              # 管理 API
│   └── server.rs           # Unix Socket HTTP 服务
└── cli/
    ├── client.rs
    ├── daemon.rs           # start / stop / restart 后台进程
    ├── lifecycle.rs        # update / rollback / uninstall
    ├── plugin.rs           # plugin list / install / enable / disable
    ├── status.rs
    ├── whitelist.rs
    └── traffic.rs
```

## 实现说明

- 为满足「DNS 解析后校验、只用校验后的 IP 建连、TLS 仍使用原域名 SNI」这三个要求，上游连接没有直接使用 `hyper-rustls` 的默认 connector，而是实现了 `hyper-util` 自定义 connector + `tokio-rustls`；协议栈和连接池仍为 Hyper/hyper-util。
- 原生 TLS 监听是可选的，不配置时由反向代理终止 TLS；管理面始终只走 Unix Socket。
- 仓库已在 macOS arm64 上完成编译、Clippy、格式检查和完整测试；Release 工作流在 GitHub Actions 的 Ubuntu/macOS runner 上完成 Linux（musl）与 macOS 四目标构建。

## 已知限制

- 一期不实现 HTTP/3、gRPC、原生 TCP/UDP 隧道。
- 不内置客户端鉴权 Token；公网部署请配合前置 ACL/鉴权。
- WebSocket Upgrade 仅支持 HTTP/1.1（与设计稿一致），WSS 在原生 TLS 或反向代理后可用。
- `connection_pool.max_upstream_hosts` 是兼容字段，hyper-util 连接池未提供全局主机数上限，因此暂未强制。
- Body 空闲超时作用于响应流；请求上传未额外设置独立空闲计时。
- 活跃连接数指正在代理的请求/流数量：普通 HTTP 在响应完成后释放，SSE/WS 持续到流结束。
- `upx traffic --watch` 固定展示今日累计流量，忽略 `--period/--group-by/--target`。
- 插件在编译期集成，不支持运行时加载第三方 `.so`/`.dylib`；新增插件需要重新构建 `upx`。安装/启用只控制已编译插件的挂载状态。
- 内置公开状态页和流量 API 按“公开信息”设计，不内置鉴权；敏感部署请在前置代理增加 ACL/认证。
- 性能目标（30 MB 空闲内存、5000 长连接、P95 ≤ 2 ms）需要在实际 Linux 环境压测，本仓库尚未给出基准数据。
- Windows 暂不发布：管理面依赖 Unix Domain Socket，尚未实现 Windows 命名管道/TCP 管理通道；在补齐之前不会发布不可管理的 Windows 产物。

## License

MIT
