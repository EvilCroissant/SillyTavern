# SillyTavern Rust 迁移记录

`rebuild` 以 Rust 提供 HTTP 服务，使用 `develop` 的 `5ec19f42faafed4cb439d50d709625eeaa1e880c` 作为现行功能对照。工作区包含三类运行资源。

| 目录 | 职责 |
| --- | --- |
| `rust/src/` | 服务端、账号、聊天、角色、分词、模型、语音与图像、文件、扩展和插件管理 |
| `public/`、`default/`、`src/tokenizers/`、`rust/vendor/frontend/` | 浏览器界面、默认内容、分词模型和已构建的前端依赖 |
| `src/electron/`、`rust/desktop/` | Electron 桌面窗口和 Rust 启动器，服务端由 Rust 独立进程提供 |

## 部署变化

- Shell、Windows、容器和桌面入口均启动 Rust。程序版本来自 Cargo。独立服务使用 `config.yaml`，容器沿用 `/home/node/app/config/config.yaml`、原有数据卷和扩展挂载目录。`/app` 指向同一目录。旧 Compose 的 `node src/healthcheck.js` 命令由入口脚本转交 Rust 心跳检查。
- 安装包保留现行用户数据格式，包括角色卡 PNG、聊天 JSONL、账号、预设、世界书和向量索引。配置以 `default/config.yaml` 中的当前键为准。命令行采用 `--config-path`、`--data-root` 等 Rust 参数。IP 白名单使用 `config.yaml` 的 `whitelist`。已有部署的 `--configPath`、`--dataRoot` 等参数也可直接使用。加载已有 YAML 时仅在内存中补充缺省值。已支持 `whitelist.txt`、旧版环境变量及 50 条历史接口的 308 跳转。
- `plugins/` 沿用 JavaScript 入口、`info`、`init(router)`、`exit()` 和 `/api/plugins/<id>`。Rust 负责插件发现、更新、鉴权与转发，Deno 执行插件并提供 Express 路由。依赖 Node 专用原生模块或直接导入旧后端内部文件的插件仍需逐项验证。
- `package.json` 管理插件运行依赖和浏览器构建依赖，`webpack.config.js` 用于更新浏览器依赖包。应用构建和启动直接读取已构建的资源。可选的前端回归和历史版本对照使用独立的开发工具。
- GitHub Actions 对 `rebuild` 运行 Rust 检查。标签构建按 amd64 和 arm64 分别验证镜像，再发布版本标签与 `rebuild` 镜像标签。

## 验收范围

`cargo test` 验证独立安装、心跳路径、账号恢复、退出、分词批量请求、插件管理和流式转发。`rust/tests/parity.py` 在临时 checkout 中运行参考版，对比现行 HTTP 接口、静态资源、存储、账户、供应商请求和流式输出。供应商协议测试使用本地上游和测试模型。历史路由清单保留基准来源，供人工追溯。

[构建与运行](README.md) · [插件协议](PLUGINS.md) · [历史路由清单](route-inventory.md)
