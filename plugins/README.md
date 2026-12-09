# 插件开发约定

`upx` 的插件在编译期随二进制一起发布，运行时通过安装/启用状态热插拔。本目录存放插件清单与静态资源，Rust 实现位于 `src/plugins/`。

```text
plugins/
├── README.md
├── status-page/
│   ├── plugin.toml       # 清单
│   └── index.html        # 页面资源，编译期嵌入
└── traffic-api/
    └── plugin.toml
```

## 运行模型

- **安装（install）**：把插件 ID 写入 `config.toml` 的 `[plugins].installed`，插件代码仍在，但不会挂载任何路由。
- **启用（enable）**：把 ID 写入 `[plugins].enabled`，宿主构建新的路由表并通过 ArcSwap 原子替换。下一个请求立即生效，无需重启。
- **停用（disable）/卸载（uninstall）**：立即从路由表移除；卸载同时从安装集合移除。
- 插件路由在代理目标解析之前匹配。命中插件的请求不经过白名单/SSRF，也不计入代理流量；未命中时把请求原样交还给代理 fallback。
- 宿主捕获插件处理函数的 panic 并返回 `500`，单个插件故障不会带走网关。
- 插件请求支持 `GET`/`HEAD`，可选支持 `OPTIONS`。其他 Method 由插件自行返回 `405`。

## 清单格式

```toml
id = "status-page"          # 必填；小写字母、数字、-、_，全局唯一
name = "Public Status Page" # 必填；展示名称
version = "1.0.0"           # 必填；插件自身版本
description = "..."         # 必填；`upx plugin list` 中展示
mount = "/_upx/status"      # 必填；公网路径前缀，必须位于 /_upx/ 下
```

约束：

- `id` 与 `mount` 均不得与已有插件重复；
- `mount` 必须以 `/_upx/` 开头，不能以 `/` 结尾，不能包含空白、`?`、`#`、`..`；
- `/_upx/` 前缀保留给插件；未挂载的 `/_upx/*` 请求会得到 `404`，不会进入代理逻辑。

## 实现一个插件

1. 在本目录创建 `plugins/<id>/plugin.toml`，把静态资源放在同一目录。
2. 在 `src/plugins/` 新建模块：

```rust
use anyhow::Result;

use super::public;
use super::{Plugin, PluginContext, PluginFuture, PluginManifest};

const MANIFEST: &str = include_str!("../../plugins/example/plugin.toml");

pub struct ExamplePlugin {
    manifest: PluginManifest,
}

impl ExamplePlugin {
    pub fn load() -> Result<Self> {
        let manifest = super::load_manifest(MANIFEST, "plugins/example/plugin.toml")?;
        Ok(Self { manifest })
    }
}

impl Plugin for ExamplePlugin {
    fn manifest(&self) -> &PluginManifest {
        &self.manifest
    }

    fn handle(&self, ctx: PluginContext, req: axum::http::Request<axum::body::Body>) -> PluginFuture {
        let mount = self.manifest.mount.clone();
        Box::pin(async move {
            let method = req.method().clone();
            let path = req.uri().path().to_string();
            let response = match path.strip_prefix(&mount).unwrap_or("") {
                "" | "/" => public::text(
                    axum::http::StatusCode::OK,
                    public::TEXT_CONTENT_TYPE,
                    "hello from a plugin",
                ),
                _ => public::json_error(axum::http::StatusCode::NOT_FOUND, "not found"),
            };
            public::finish_read_request(&method, response)
        })
    }
}
```

3. 在 `src/plugins/mod.rs` 的 `build_catalog()` 注册：

```rust
let plugins: Vec<Arc<dyn Plugin>> = vec![
    Arc::new(status_page::StatusPagePlugin::load()?),
    Arc::new(traffic_api::TrafficApiPlugin::load()?),
    Arc::new(example::ExamplePlugin::load()?),
];
```

4. 在 `tests/plugins.rs`（或新测试文件）覆盖：安装、启用、公网路径返回、停用后 404、配置持久化。

## 响应约定

`src/plugins/public.rs` 提供了一组辅助函数，建议复用：

| 函数 | 用途 |
| --- | --- |
| `public::json` / `json_status` / `json_error` | JSON 响应，自动带 `no-store`、`nosniff`、`Content-Length` |
| `public::html` | HTML 响应，附带严格 CSP、`no-referrer` |
| `public::text` | 文本响应 |
| `public::method_not_allowed` | `405` + `Allow` |
| `public::finish_read_request` | HEAD 时保留头部、清空 Body |
| `public::with_cors` | 添加 `Access-Control-Allow-*`（公开 API 插件使用） |
| `public::query_param` | 从 URI 读取并百分号解码查询参数 |
| `public::parse_limit` | 解析 `limit` 并限制在安全范围内 |
| `public::LivePayload::collect` | 实时状态载荷 |
| `public::collect_traffic` | 历史流量载荷，自动处理持久化关闭与错误 |
| `public::public_base_url` | 由配置推导公开 Origin，用于 CLI 展示 |

安全建议：

- 公开插件默认对互联网可见，不要输出请求体、响应体、Header、API Key 或客户端 IP；
- 输出目标域名前先确认业务上允许公开；
- 插件路径必须与代理目标路径（`/http://...`、`/https://...`、`/ws://...`）明确区分；
- 不要在插件中做无上限的数据库查询；使用 `limit` 截断并优先复用 `collect_traffic`。

## 当前内置插件

| ID | mount | 实现 |
| --- | --- | --- |
| `status-page` | `/_upx/status` | `src/plugins/status_page.rs`，单文件 HTML + `/api/live`、`/api/traffic` |
| `traffic-api` | `/_upx/traffic` | `src/plugins/traffic_api.rs`，`/live`、`/report`，带 CORS |
