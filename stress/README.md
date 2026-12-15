# 本地稳定性测试

`soak.mjs` 是一个可在本机重复运行的稳定性 / 浸泡测试脚本。它自带本地 HTTP、SSE、WebSocket 上游服务，启动被测 `upx serve`，持续施加混合流量，并观察进程内存、CPU、文件描述符、活跃连接、管理面可用性、配置热重载和优雅退出。

它也可以配合 `--small-only`、`--ok-bytes`、`--upstream-tls` 等选项做单机容量粗测，见 [capacity-1c1g.md](capacity-1c1g.md)。因为它把压测客户端和上游也放在同一台机器上，所以不是正式性能基准工具，吞吐数字不能直接当作目标主机的容量承诺。

## 依赖

- Rust 工具链：先构建被测二进制 `cargo build --release`（或通过 `--binary` / `UPX_BIN` 指定）。
- Node.js >= 22：使用内置的 `http`、`http2` 和全局 `WebSocket`。
- macOS 额外需要 `python3`（系统自带即可），用于读取被测进程的 RSS、fd 和 CPU 时间；Linux 直接读取 `/proc`。
- 使用 `--upstream-tls` 时需要 `openssl` 生成本地自签证书。

## 运行

```bash
cargo build --release
node stress/soak.mjs --duration 300 --concurrency 50 --churn 8 --h2 8 --sse 8 --ws 8
```

默认会运行 180 秒，把报告写入 `stress/results/soak-<时间戳>/`（该目录已在 `.gitignore` 中忽略）。退出码：

- `0`：PASS
- `1`：FAIL（存在请求失败、进程退出、活跃连接未归零、日志 panic 等）
- `2`：测试脚本自身执行出错

常用选项：

| 选项 | 默认 | 说明 |
| --- | --- | --- |
| `--duration <秒>` | 180 | 压测持续时间 |
| `--concurrency <N>` | 50 | 保持长连接的 HTTP worker 数 |
| `--churn <N>` | 4 | 每次请求新建 TCP 连接的 HTTP worker 数（测试连接回收） |
| `--h2 <N>` | 8 | HTTP/2 h2c 连接数 |
| `--sse <N>` | 6 | SSE 长连接 worker 数 |
| `--ws <N>` | 6 | WebSocket 长连接 worker 数 |
| `--sample-interval <秒>` | 5 | 采样间隔 |
| `--reload-every <秒>` | 30 | 负载期间通过管理 Socket 热重载配置的间隔，`0` 关闭 |
| `--download-bytes <字节>` | 262144 | 下载场景的响应大小 |
| `--ok-bytes <字节>` | 2 | 小响应场景的响应大小（配合 `--small-only` 做容量测试） |
| `--small-only` | 关闭 | 所有 HTTP keep-alive worker 只请求小响应 |
| `--upstream-tls` | 关闭 | 上游使用自签名 HTTPS/WSS（关闭上游证书校验），用于测试 TLS 成本 |
| `--sse-hold-ms <毫秒>` | 10000 | 每个 SSE 连接保持多久后主动断开重连 |
| `--max-idle-per-host <N>` | 0 | 上游连接池每主机空闲连接数；`0` 表示按机器内存和 `max_connections` 自动推导，正数为固定值 |
| `--ws-hold-ms <毫秒>` | 5000 | 每个 WebSocket 连接保持多久后主动断开重连 |
| `--binary <路径>` | `target/release/upx` | 被测二进制 |
| `--results-dir <目录>` | `stress/results/soak-<时间戳>` | 报告输出目录 |
| `--workers <N>` | 2 | 网关 Tokio worker 数 |
| `--keep-runtime` | 关闭 | 结束后保留临时运行目录（配置中的 Socket/数据库路径） |

完整选项见 `node stress/soak.mjs --help`。

## 测试内容

1. 启动本地上游，提供：小响应 GET、POST 上传回显、指定大小下载、慢响应、持续 SSE 事件流、真实 WebSocket 握手和帧回显。
2. 生成一份临时配置启动 `upx serve`：只放行当前上游端口，打开 `allow_private_network`，开启流量持久化（SQLite flush 间隔 1 秒），日志级别 `warn`。测试结束后配置随报告一起保留。
3. 混合流量：
   - HTTP/1.1 keep-alive：小响应、上传（1–8 KB）、256 KB 下载、100–200 ms 慢响应；
   - 新建 TCP 连接的连接 churn 请求；
   - HTTP/2 h2c 长连接；
   - SSE 连接周期性断开重连，检查首个事件在超时内到达；
   - WebSocket 连接周期性断开重连，检查文本/二进制 echo 一致；
   - 按 `--reload-every` 调用管理接口 `POST /reload`，验证热重载不影响流量。
4. 定时采集：`/status`、`/traffic/live`、被测进程 RSS、fd、CPU 时间和上游端活跃 SSE/WS；`summary.json` 同时记录上游接受的 TCP 连接数。
5. 负载结束后等待活跃连接和上游长连接归零，再检查管理面与流量查询接口。
6. 向被测进程发送 `SIGTERM`，检查正常退出、退出码和上游端剩余 TCP 连接。

失败判定包括：客户端请求失败、网关非预期退出、管理面不可用、热重载失败、活跃连接未归零、上游长连接残留、SIGTERM 退出异常或超时、日志出现 panic。负载后半段 RSS 持续增长、fd 增长、日志中的 ERROR/WARN、上游侧非预期错误会作为警告列出，便于进一步判断；SSE 流被取消时上游看到的连接重置会单独记录，不计为失败。

## 容量测试

用单上游、固定小响应的方式可以粗测代理 CPU 成本：

```bash
# 明文上游、1 KB 响应
node stress/soak.mjs --workers 1 --concurrency 100 --small-only --ok-bytes 1024 \
  --reload-every 0 --duration 120

# HTTPS 上游、1 KB 响应
node stress/soak.mjs --workers 1 --concurrency 100 --small-only --ok-bytes 1024 \
  --upstream-tls --reload-every 0 --duration 120
```

`summary.json` 中的 `process.cpu.msPerGatewayRequest` 是每个网关请求消耗的代理 CPU 时间，`process.cpu.averageCores` 是压测期间代理的平均核数占用。`stress/capacity-1c1g.md` 记录了在本机 Apple M5 上实测后外推到 1 vCPU / 1 GB Linux 主机的估算方法和注意事项。

## 输出

`report.md`（人读）、`summary.json`（结构化结果，含 CPU/连接数）、`samples.csv`（每次采样的 RSS/fd/CPU/活跃连接/请求计数）、`upx.log`、`config.toml`。

要让测试更接近长时间运行，可增大 `--duration`；要观察长连接泄漏，可增大 `--sse` / `--ws` 并让 `--sse-hold-ms` / `--ws-hold-ms` 接近整个测试时长。本机负载能力有限时，调大并发可能先压满客户端或本机 CPU，应结合 `samples.csv` 和延迟分位数一起判断。
