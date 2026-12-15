# 1 核 1 GB Linux 主机容量估算

> 结论先行：在 **1 vCPU / 1 GB RAM / 1 Gbps** 的 Linux 主机上，对于 **约 1 KB 的小 API 响应（HTTPS 上游、Keep-Alive、客户端侧明文）**，这款代理的持续处理能力大约在 **1 万 QPS** 这一量级；按 70% CPU 目标利用率外推约为 **9k–18k QPS**，保守容量规划建议按 **5k–10k QPS** 取值。
>
> 如果平均响应约 22 KB，1 Gbps 带宽会先把上限定在 **约 5k QPS**；如果都是 256 KB 下载，则约 **460 QPS / Gbps**。如果公网带宽只有 100 Mbps，以上带宽受限的数字再除以 10。
>
> 上述数字来自本机 CPU 成本外推，**不是 Linux 实测基准**。在正式容量决策前，应在目标规格的 Linux 主机上用独立压测机复核（见文末）。

## 测试环境与方法

- 时间：2026-12-15，Asia/Shanghai
- 机器：Apple M5，10 核，macOS 25.6 / arm64
- 被测程序：`target/release/upx`，upx 0.2.1，git `1ab993f`
- 压测客户端：Node.js 24.19.0，与上游、代理在同一台机器上
- 代理配置：`server.workers = 1`，`server.host = 127.0.0.1`，流量持久化开启，日志级别 `warn`
- 客户端到代理：明文 HTTP/1.1 Keep-Alive；上游：本地明文 HTTP 或自签名 HTTPS（`verify_upstream_tls = false`）

测量方式：

1. 通过 `stress/proc_metrics.py` 读取代理进程的 CPU 时间（macOS 的 `rusage_info` 需要按 `mach_timebase_info` 换算，不是直接按纳秒）；Linux 上直接读 `/proc/<pid>/stat`。
2. `CPU/请求 = 压测期间代理进程消耗的 CPU 秒数 ÷ 该期间通过的网关请求数`。
3. 由于本机代理只用了不到 1 个核就达到约 4 万 QPS，吞吐列往往受压测客户端或主机的限制；**外推容量使用 CPU/请求，而不是直接用本机 QPS**。

## 本机实测

| 负载 | 时长 | 成功请求/消息 | 代理平均占用 | 代理 CPU/请求 | 说明 |
| --- | ---: | ---: | ---: | ---: | --- |
| HTTP Keep-Alive 100 并发，2 B 响应，`max_idle_per_host=256` | 20 s | 821,643 | 0.759 核 | 0.0185 ms | 约 41k QPS，代理未跑满 |
| HTTP Keep-Alive 100 并发，1 KB 响应，明文上游，`max_idle_per_host=256` | 40 s | 1,639,039 | 0.768 核 | 0.0187 ms | 约 41k QPS，客户端受限 |
| HTTP Keep-Alive 100 并发，1 KB 响应，HTTPS 上游，`max_idle_per_host=256` | 40 s | 1,465,366 | 0.729 核 | 0.0199 ms | 约 36.6k QPS；TLS 上游约增加 6% CPU |
| 混合负载：50 Keep-Alive + 8 新建连接 + 8 HTTP/2 h2c + 8 SSE + 8 WebSocket；下载 256 KB、上传、慢响应混合 | 40 s | 233,718 | 0.216 核 | 0.0369 ms | 约 5.8k QPS、约 129 MB/s 下行；受客户端/本机循环带宽限制 |
| 500 条并发长连接（250 SSE + 250 WebSocket） | 20 s | 500 条连接 | — | — | RSS 48.9 MB（基线约 18 MB），fd 1018 |
| 1000 条并发长连接（500 SSE + 500 WebSocket） | 15 s | 1000 条连接 | — | — | RSS 79.4 MB（基线约 18 MB），fd 2016 |

补充：连接池旧默认值 `connection_pool.max_idle_per_host = 32`（本次测试复现时使用；仓库现在默认采用自动模式 `0`）在 **100 并发、极低延迟的小请求** 下会不断新建上游连接。同负载下：

| 配置 | 客户端失败 | 上游 TCP 连接数 | 结果 |
| --- | ---: | ---: | --- |
| `max_idle_per_host=32`（旧默认） | 25,563 / 585,513 | 16,187（约 35 请求/连接） | 本地临时端口耗尽，代理返回 502 |
| `max_idle_per_host=256` | 0 | 100（约 8,217 请求/连接） | PASS |

因此，1 vCPU 高 QPS 场景下，`max_idle_per_host` 应覆盖“单上游主机的峰值并发连接数”。仓库现在默认为 `0`（自动，按机器内存的 1/8 和 64 KiB/连接估算，受 `proxy.max_connections` 限制，1 GiB 主机约 2048）；已有 `config.toml` 如果仍写着 32/256，需要改为 0（或按峰值并发手工调大）并重启网关。自动上限是每主机的；大量不同上游主机并存时，空闲连接总量可能按主机数叠加。

## 容量计算

### 1. CPU 受限：小请求 QPS

公式：

```text
QPS_cpu ≈ 目标 CPU 利用率 × 1 / 每请求 CPU 时间
```

本机 M5 上 1 KB、HTTPS 上游的实测 CPU 成本是 **19.9 µs/请求**。常见云主机 1 vCPU 的单核性能通常明显低于这里使用的 Apple M5，按 **2–4 倍慢** 折算：

| 目标 1 vCPU 单核速度 | 每请求 CPU 时间 | 100% CPU | 70% CPU |
| --- | ---: | ---: | ---: |
| 与 M5 相当 | 19.9 µs | 50k QPS | 35k QPS |
| M5 的 1/2 | 39.8 µs | 25k QPS | 17.6k QPS |
| M5 的 1/3 | 59.7 µs | 16.7k QPS | 11.7k QPS |
| M5 的 1/4 | 79.6 µs | 12.6k QPS | 8.8k QPS |

所以，**约 1 KB、HTTPS 上游、Keep-Alive** 的场景，1 vCPU 按 70% 利用率估算约为 **9k–18k QPS**；对外容量规划建议保守取 **5k–10k QPS**，并把 TLS、上游 RTT、监控/突发流量考虑进去。2 B 或明文上游会略高一些，但不会改变数量级。

如果问的是“总请求数”：在满负荷持续运行的前提下，10k QPS ≈ 8.64 亿请求/天，5k QPS ≈ 4.32 亿/天，1k QPS ≈ 8640 万/天。实际业务通常不会 24 小时满负荷，应按峰值 QPS、平均响应大小和冗余倍数重新计算。

### 2. 带宽受限：大响应/大文件

粗略按 1 Gbps ≈ 118 MB/s 有效载荷、请求和响应分开计算：

```text
QPS_bandwidth ≈ 118,000 KB/s ÷ 平均响应大小(KB)
```

| 平均响应/单次下载大小 | 1 Gbps 下的 QPS 上限 | 100 Mbps 下的 QPS 上限 |
| ---: | ---: | ---: |
| 1 KB | 118,000 | 11,800 |
| 10 KB | 11,800 | 1,180 |
| 22 KB（与上面混合负载接近） | 约 5,400 | 约 540 |
| 256 KB | 约 460 | 约 46 |

因此：

- 小 API 请求通常是 **CPU 先成为瓶颈**（约 1 万 QPS 量级）。
- 平均响应超过约 10 KB 时，1 Gbps 网卡往往开始成为瓶颈；100 Mbps 时约 1 KB 以下才会明显受 CPU 限制。
- 如果公网出口只有 1–5 Mbps，带宽会比 CPU 更早成为瓶颈：5 Mbps 约 625 KB/s，按平均 22 KB 响应只有约 28 QPS。请先确认实例的实际带宽，再套用上面的带宽公式。

### 3. 并发/延迟约束

```text
需要的并发请求数 ≈ 目标 QPS × 上下游平均耗时（秒）
```

例如 10k QPS、上游平均 100 ms，就需要约 1000 个同时在途请求，也就是约 2000 个 TCP 连接（客户端 + 上游）以及约 1000 个上游连接槽位。代理默认 `proxy.max_connections=10000` 足够，但 Linux 的 `nofile` 默认通常只有 1024，必须调大。`connection_pool.max_idle_per_host` 也要覆盖单上游主机的并发量，否则会像上面的实测那样产生连接抖动和临时端口耗尽。

### 4. 内存与长连接

实测每增加一条 **活跃的 SSE/WebSocket 长连接**，代理约增加 **61–63 KB RSS** 和 **2 个 fd**（客户端 + 上游）；两个样本的线性度很好：

- 500 条：RSS 约 48.9 MB，fd 1018
- 1000 条：RSS 约 79.4 MB，fd 2016

1 GB 内存的主机上，操作系统和其他进程还会占用一部分内存，因此：

- 约 **5000 条**同时活跃长连接：代理约 0.3 GB 增量 + 基础内存，1 GB 通常可行；需要 `LimitNOFILE` 至少 20,000 以上（建议 65535）。
- 约 **10000 条**：代理约 0.6–0.7 GB，加上系统内存会非常紧张，不建议在 1 GB 主机上配置这个上限；如确有万级长连接需求，建议升级到 2 GB 或降低 `proxy.max_connections`。
- 普通短 HTTP Keep-Alive 连接的内存占用通常低于活跃 SSE/WS，但在高并发场景下仍应按合计 fd 和链路容量评估。

## 1 vCPU / 1 GB 配置建议

```toml
[server]
workers = 1          # 1 vCPU 上显式设为 1（或 0 使用默认）

[proxy]
max_connections = 5000   # 以长连接为主且只有 1 GB 内存时，建议从默认 10000 下调

[connection_pool]
max_idle_per_host = 0    # 自动；如用手工值，至少覆盖单上游主机的峰值并发
idle_timeout_secs = 30
```

- **文件描述符**：`LimitNOFILE` 默认 1024 太小。通过 systemd 托管时设置 `LimitNOFILE=65535`；通过 `upx start` 启动时需在当前 shell 先执行 `ulimit -n 65535`。每条在途代理请求通常占用客户端和上游各一个 socket，长连接也是每条 2 个 fd。
- **连接池**：不要把 `max_idle_per_host` 留在旧的 32。实测在 100 并发的小请求下，旧默认值会导致每秒数百条上游新建连接，最终耗尽本地临时端口；调到 256 后同一负载只剩 100 条上游连接且零失败。仓库现在默认使用自动模式（`0`）：按机器内存的 1/8、64 KiB/连接估算，并受 `proxy.max_connections` 限制，1 GiB 主机约 2048。如果你保留了旧的 `config.toml`，需要改为 0 并重启网关；Linux 上的临时端口范围/TIME_WAIT 与 macOS 不同，但连接抖动本身同样会浪费握手 CPU 和端口。
- **TLS 成本**：上游 HTTPS 在 Keep-Alive 下对 1 KB 请求约增加 6% CPU；新建 TLS 连接的成本远高于复用连接。尽量启用 Keep-Alive（必要时上游支持时使用 HTTP/2），并避免在代理侧做不必要的重连。
- **日志**：生产使用 `info`/`warn`，避免 `debug`/`trace` 为每个请求打日志；错误 502/超时会在 `warn` 级别输出，便于定位。
- **带宽/上游**：1 vCPU 的 CPU 不是唯一瓶颈。真实业务通常先被出口带宽、上游 RTT、上游限流或连接数限制卡住；容量规划时应取 CPU、带宽、上游三者的最小值。

## 如何复核

本机结果只能作为数量级参考。最可靠的结论需要在同规格 Linux 主机上，用独立压测机发流量、独立上游（或至少不要与代理争抢同一个 vCPU）验证。若要在目标机上粗测代理自身成本，可以用本仓库脚本观察 CPU/请求：

```bash
# 在目标机（Node.js >= 22）
node stress/soak.mjs --workers 1 --concurrency 100 \
  --small-only --ok-bytes 1024 --upstream-tls \
  --max-idle-per-host 256 --duration 300 --reload-every 0

# 读取 stress/results/soak-*/summary.json 中的
# process.cpu.msPerGatewayRequest（以及 process.cpu.averageCores）
```

注意：脚本会把压测客户端和上游也放在同一台机器上，因此 **1 vCPU 上同时运行它们会与代理争抢 CPU，QPS 会偏低**。更准确的做法是：用另一台机器上的 wrk/hey/k6 等工具并向独立的测试上游发请求，或后续给 `soak.mjs` 增加“远程被测代理/远程上游”模式。`stress/soak.mjs` 的 Linux CPU 采样目前读取 `/proc/<pid>/stat`，需要目标机有 Node.js ≥ 22 和可用的 `getconf`；`--upstream-tls` 还需要 `openssl`。
